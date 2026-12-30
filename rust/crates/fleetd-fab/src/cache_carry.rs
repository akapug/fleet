//! One compile cache for a project on every node: what a node compiled into its repo's cache (REMOTE_RUN_SH, sccache) goes to the
//! others that keep a cache of the same repo and hold it in memory, twice a minute, over the ssh fabd already has. No job waits for it, and one that
//! starts before an entry came compiles, as it does when a node sleeps or the wire is cut.
//!
//! An entry never leaves its project: each end runs in a sandbox that holds the one repo's cache folder and /usr, so a link a job
//! left there leads to no other project's. A stream that ends early is dropped whole, and each entry is renamed into place.

use crate::node_gc::NodeGcBook;
use crate::node_power::NodePower;
use crate::node_runner::{NodeRunner, SshCallOpts};
use crate::store::FabStore;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// The most MiB of entries one pass reads from the nodes: what a gigabit link moves in five seconds.
const PASS_MB: u64 = 512;
const EVERY_S: u64 = 30;
const LOAD_BYTES: u64 = 64 << 20;
/// An entry is sent to a node once in this time: one it evicted is not sent again and again.
const SENT_FOR: Duration = Duration::from_secs(3 * 3600);

const LIST_SH: &str = r#"
for D in "${FAB_HOT_BASE:-$R/hot}"/cache/*/sccache; do
  [ -d "$D" ] && [ ! -L "$D" ] || continue
  K=${D%/sccache}; echo "K ${K##*/}"
  find "$D" -mindepth 3 -maxdepth 3 -type f -size +0 -mmin -90 -printf '%T@ %s %f\n'
done
"#;
const BOX_SH: &str = r#"
D="${FAB_HOT_BASE:-$R/hot}/cache/$1"; [ -d "$D" ] && [ ! -L "$D" ] || exit 3
box() { exec bwrap --unshare-all --die-with-parent --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib --symlink usr/lib64 /lib64 --dev /dev --setenv PATH /usr/bin "$@"; }
"#;
const GIVE_SH: &str = r#"box --ro-bind "$D" /c -- bash -c 'cd /c/sccache || exit 3
while read -r f; do [ ! -f "$f" ] || [ -L "$f" ] || printf "%s\n" "$f"; done | tar --no-recursion -cf - -T -'"#;
const TAKE_SH: &str = r#"box --bind "$D" /c -- bash -c 'cd /c/sccache || exit 3
rm -rf /c/.carry.*; t=$(mktemp -d /c/.carry.XXXXXX) || exit 4; trap "rm -rf $t" EXIT
tar --no-same-owner -xf - -C "$t" && cd "$t" || exit 4
find . -mindepth 3 -maxdepth 3 -type f | while read -r f; do [ -e "/c/sccache/$f" ] || { mkdir -p "/c/sccache/${f%/*}" && mv -- "$f" "/c/sccache/$f"; } || exit 4; done'"#;

/// A node's entries: repo key, then name, when it was last used and its bytes.
type Held = BTreeMap<String, BTreeMap<String, (u64, u64)>>;

fn read_list(text: &str) -> Held {
    let mut held = Held::new();
    let mut at: Option<&mut BTreeMap<String, (u64, u64)>> = None;
    for line in text.lines() {
        let mut w = line.split(' ');
        match (w.next(), w.next(), w.next()) {
            (Some("K"), Some(key), None) => {
                let plain = !key.starts_with('.') && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
                at = plain.then(|| held.entry(key.to_owned()).or_default());
            }
            (Some(used), Some(size), Some(name)) if name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => {
                let used = used.split('.').next().and_then(|s| s.parse().ok());
                if let (Some(at), Some(used), Ok(size)) = (at.as_mut(), used, size.parse()) { at.insert(name.to_owned(), (used, size)); }
            }
            _ => {}
        }
    }
    held
}

/// Entries of one repo that go from one node to the same others in one stream.
#[derive(Debug, PartialEq, Eq)]
struct Load { key: String, from: String, to: Vec<String>, names: Vec<String>, bytes: u64 }

type Sent = HashMap<(String, String, String), Instant>;

/// What this pass carries, the latest used first, up to `most` bytes: to each node of `takes` that keeps a cache of the same
/// repo and lacks it.
fn plan(nodes: &BTreeMap<String, Held>, takes: &BTreeSet<String>, sent: &Sent, most: u64) -> Vec<Load> {
    let mut all: BTreeMap<(&str, &str), (u64, u64, &str)> = BTreeMap::new();
    for (host, held) in nodes {
        for (key, names) in held {
            for (name, (used, size)) in names { all.entry((key, name)).or_insert((*used, *size, host)); }
        }
    }
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_by_key(|(_, (used, ..))| std::cmp::Reverse(*used));
    let (mut loads, mut open, mut left) = (Vec::<Load>::new(), HashMap::<_, usize>::new(), most);
    for ((key, name), (_, size, from)) in all {
        let to: Vec<String> = nodes.iter()
            .filter(|(host, held)| takes.contains(*host) && held.get(key).is_some_and(|n| !n.contains_key(name)) && !sent.contains_key(&((*host).clone(), key.to_owned(), name.to_owned())))
            .map(|(host, _)| host.clone()).collect();
        if to.is_empty() || size > left { continue; }
        left -= size;
        let i = *open.entry((key, from, to.clone())).and_modify(|i| if loads[*i].bytes + size > LOAD_BYTES { *i = loads.len(); }).or_insert(loads.len());
        if i == loads.len() { loads.push(Load { key: key.to_owned(), from: from.to_owned(), to, names: Vec::new(), bytes: 0 }); }
        loads[i].names.push(name.to_owned());
        loads[i].bytes += size;
    }
    loads
}

/// What the pass did, if anything, and whether more waits than it may carry.
fn pass(runner: &NodeRunner, hosts: &[String], takes: &BTreeSet<String>, sent: &mut Sent, most: u64, stopped: &dyn Fn() -> bool) -> (Option<String>, bool) {
    // Every entry of plan() goes to a node of `takes`: with none, the listing below is read by nothing.
    if takes.is_empty() { return (None, false); }
    let began = Instant::now();
    sent.retain(|_, at| at.elapsed() < SENT_FOR);
    let nodes: BTreeMap<String, Held> = std::thread::scope(|s| {
        let asked: Vec<_> = hosts.iter().map(|h| (h, s.spawn(move || runner.ssh_read(h, LIST_SH, &[], Some(Duration::from_secs(20)))))).collect();
        asked.into_iter().filter_map(|(h, t)| t.join().ok()?.ok().filter(|o| o.rc == 0).map(|o| (h.clone(), read_list(&o.stdout)))).collect()
    });
    let (mut entries, mut bytes, mut failed) = (0, 0, BTreeMap::<String, String>::new());
    let loads = plan(&nodes, takes, sent, most);
    let more = loads.iter().map(|l| l.bytes).sum::<u64>() > most / 2;
    for load in loads {
        if stopped() { break; }
        if failed.contains_key(&load.from) { continue; }
        let names: String = load.names.iter().map(|n| format!("{}/{}/{n}\n", &n[..1], &n[1..2])).collect();
        let run = |host: &str, script: &str, input: &[u8]| {
            let opts = SshCallOpts { timeout: Some(Duration::from_secs(120)), stdin_bytes: Some(input), ..SshCallOpts::default() };
            match runner.ssh_bytes(host, &format!("{BOX_SH}{script}"), &[&load.key], opts) {
                Ok((0, out, _)) => Ok(out),
                Ok((rc, _, err)) => Err(format!("exit {rc}: {}", err.lines().last().unwrap_or_default())),
                Err(e) => Err(e.message),
            }
        };
        let tar = match run(&load.from, GIVE_SH, names.as_bytes()) { Ok(tar) => tar, Err(why) => { failed.insert(load.from, why); continue; } };
        let took: Vec<_> = std::thread::scope(|s| {
            let (run, tar) = (&run, &tar);
            let sends: Vec<_> = load.to.iter().filter(|h| !failed.contains_key(*h)).map(|h| (h, s.spawn(move || run(h, TAKE_SH, tar)))).collect();
            sends.into_iter().map(|(h, t)| (h.clone(), t.join().unwrap_or_else(|_| Err("panicked".to_owned())))).collect()
        });
        for (host, did) in took {
            match did {
                Ok(_) => {
                    entries += load.names.len();
                    bytes += load.bytes;
                    for n in &load.names { sent.insert((host.clone(), load.key.clone(), n.clone()), Instant::now()); }
                }
                Err(why) => { failed.insert(host, why); }
            }
        }
    }
    let more = more && failed.is_empty();
    let failed: Vec<String> = failed.into_iter().map(|(h, why)| format!("; {h}: {why}")).collect();
    let said = (entries > 0 || !failed.is_empty())
        .then(|| format!("compile cache: {entries} entries, {} MB, to other nodes in {:.1} s{}", bytes >> 20, began.elapsed().as_secs_f64(), failed.concat()));
    (said, more)
}

/// The thread that makes a pass each EVERY_S, or at once while one leaves work behind, until `book` stops.
pub(crate) fn spawn(book: &Arc<NodeGcBook>, store: Arc<Mutex<Box<dyn FabStore>>>, runner: Arc<NodeRunner>, power: Option<Weak<NodePower>>) -> std::io::Result<std::thread::JoinHandle<()>> {
    let weak = Arc::downgrade(book);
    std::thread::Builder::new().name("fabd-cache-carry".to_owned()).spawn(move || {
        let (mut sent, mut wait_s) = (Sent::new(), EVERY_S);
        loop {
            for _ in 0..wait_s {
                std::thread::sleep(Duration::from_secs(1));
                if weak.upgrade().is_none_or(|b| b.is_stopped()) { return; }
            }
            wait_s = EVERY_S;
            let Some(book) = weak.upgrade() else { return };
            let asleep = power.as_ref().and_then(Weak::upgrade).map(|p| p.asleep_nodes()).unwrap_or_default();
            let Ok((hosts, takes)) = store.lock().map(|g| {
                let snap = g.snapshot();
                let hosts: Vec<String> = book.collect_candidates(snap, &asleep, crate::now_ms()).into_iter()
                    .filter(|(_, host, skip, _)| skip.is_none() && !runner.is_lent(host)).map(|(_, host, ..)| host).collect();
                // A copy onto a drive wears it and most are never read, so only a hot store in memory takes one.
                let takes: BTreeSet<String> = hosts.iter().filter(|h| snap.nodes.get(*h).is_some_and(crate::node_gc::memory_backed)).cloned().collect();
                (hosts, takes)
            }) else { return };
            if hosts.len() < 2 { continue; }
            let (said, more) = pass(&runner, &hosts, &takes, &mut sent, PASS_MB << 20, &|| book.is_stopped());
            if more { wait_s = 2; }
            if let Some(said) = said { eprintln!("fabd: {said}"); }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How many times the pass dials ssh, and what it copies, counted at the node's end.
    // danger: money: 8 boxes over ssh every 30 s is work whose result is thrown away, and no one reads it.
    #[test]
    fn the_pass_dials_only_when_a_box_takes() {
        let dir = std::env::temp_dir().join(format!("cache-carry-dial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("dials");
        std::fs::write(dir.join("ssh"), format!("#!/bin/sh\nprintf 'DIAL %s %s\\n' \"$1\" \"$#\" >> {}\n", log.display())).unwrap();
        std::fs::set_permissions(dir.join("ssh"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let mut cfg = crate::node_runner::NodeRunnerConfig::from_fab_config(&crate::FabConfig::for_dir(dir.join("state")));
        cfg.node_root = dir.to_string_lossy().into_owned();
        cfg.ssh_cmd = vec![dir.join("ssh").to_string_lossy().into_owned()];
        cfg.ssh_timeout = Duration::from_secs(5);
        cfg.node_watch_calls = false;
        let runner = crate::node_runner::NodeRunner::new(cfg);
        let hosts: Vec<String> = ["n1", "n2", "n3"].iter().map(|h| (*h).to_owned()).collect();
        let takes = |hs: &[&str]| hs.iter().map(|h| (*h).to_owned()).collect::<BTreeSet<_>>();
        let pass_with = |takes: &BTreeSet<String>| {
            std::fs::write(&log, "").unwrap();
            let (said, more) = pass(&runner, &hosts, takes, &mut Sent::new(), PASS_MB << 20, &|| false);
            let dials = std::fs::read_to_string(&log).unwrap();
            (dials.lines().count(), said.is_some(), more)
        };
        let (dials, said, more) = pass_with(&takes(&[]));
        assert_eq!((dials, said, more), (0, false, false), "no box takes: {dials} dials, said {said:?}, more {more}");
        let (dials, _, _) = pass_with(&takes(&["n1"]));
        assert_eq!(dials, 3, "a box takes: every box is listed, {} dials", dials);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two projects on two nodes, one entry name in both: what one lacks comes from its own project's folder only, and the
    /// node's end sees that folder alone, whatever a job left in it.
    // danger: login: a project that reads what another planted runs that other's code with its own rights.
    #[test]
    fn an_entry_goes_only_to_the_same_project_on_another_node() {
        let name = |c: char| c.to_string().repeat(64);
        let list = |keys: &[(&str, &[char])]| read_list(&keys.iter().map(|(k, names)| format!("K {k}\n{}", names.iter().map(|c| format!("5.1 9 {}\n", name(*c))).collect::<String>())).collect::<String>());
        let nodes = BTreeMap::from([("n1".to_owned(), list(&[("ours", &['a', 'b']), ("theirs", &['c']), ("../x", &['d'])])), ("n2".to_owned(), list(&[("ours", &['a']), ("theirs", &[])])), ("n3".to_owned(), list(&[("theirs", &['a', 'c'])]))]);
        let takes = |hosts: &[&str]| hosts.iter().map(|h| (*h).to_owned()).collect::<BTreeSet<_>>();
        // n1 and n3 keep their caches on a drive: they are read from and sent nothing.
        let to_memory = plan(&nodes, &takes(&["n2"]), &Sent::new(), 1 << 20);
        assert!(to_memory.iter().all(|l| l.to == ["n2"]) && to_memory.iter().any(|l| l.from == "n3"), "{to_memory:?}");
        assert_eq!(plan(&nodes, &takes(&[]), &Sent::new(), 1 << 20), []);
        let mut loads = plan(&nodes, &takes(&["n1", "n2", "n3"]), &Sent::new(), 1 << 20);
        loads.sort_by(|a, b| (&a.key, &a.names).cmp(&(&b.key, &b.names)));
        let load = |key: &str, from: &str, to: &[&str], c: char| Load { key: key.into(), from: from.into(), to: to.iter().map(|t| (*t).to_owned()).collect(), names: vec![name(c)], bytes: 9 };
        assert_eq!(loads, [load("ours", "n1", &["n2"], 'b'), load("theirs", "n3", &["n1", "n2"], 'a'), load("theirs", "n1", &["n2"], 'c')]);

        const STUB: &str = r#"bwrap() { printf '%s ' "$@"; }; exec() { "$@"; }"#;
        let dir = std::env::temp_dir().join(format!("cache-carry-{}", std::process::id()));
        for d in ["hot/cache/ours/sccache", "hot/cache/theirs/sccache"] { std::fs::create_dir_all(dir.join(d)).unwrap(); }
        std::os::unix::fs::symlink(dir.join("hot/cache/theirs"), dir.join("hot/cache/link")).unwrap();
        for (script, bind) in [(GIVE_SH, "--ro-bind"), (TAKE_SH, "--bind")] {
            let run = |key: &str| std::process::Command::new("bash").env("R", &dir).env_remove("FAB_HOT_BASE")
                .args(["-c", &[STUB, BOX_SH, script].concat(), "sh", key]).output().unwrap();
            let said = String::from_utf8(run("ours").stdout).unwrap();
            let words: Vec<&str> = said.split(" -- ").next().unwrap().split(' ').collect();
            let binds: Vec<_> = words.windows(3).filter(|w| w[0].ends_with("bind")).map(|w| (w[0], w[1].to_owned(), w[2])).collect();
            assert_eq!(binds, [("--ro-bind", "/usr".to_owned(), "/usr"), (bind, dir.join("hot/cache/ours").display().to_string(), "/c")], "{said}");
            assert_eq!(run("link").status.code(), Some(3), "a folder that is a link is no project's own");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
