use super::*;
use crate::facts::{FactCaps, Scalars};
use crate::Event;

#[test]
fn parses_multi_stanza_systemctl_show_and_skips_inactive_units() {
    let raw = "\
Id=legacy-resident.service
MainPID=703546

Id=legacy-worker.service
MainPID=702672

Id=fleet-inactive.service
MainPID=0
";
    let map = parse_systemctl_unit_main_pids(raw);
    assert_eq!(map.get("legacy-resident.service"), Some(&json!(703546)));
    assert_eq!(map.get("legacy-worker.service"), Some(&json!(702672)));
    assert_eq!(map.get("fleet-inactive.service"), None);
    assert_eq!(map.len(), 2);
}

#[test]
fn empty_or_unsafe_unit_list_returns_empty_without_spawning() {
    let payload = Map::new();
    let ctx = LiveFactContext::new(
        PathBuf::new(),
        PathBuf::new(),
        Scalars::from_payload_with_seat(Event::PreToolUse, &payload, None),
        payload,
        BTreeMap::new(),
        BTreeMap::new(),
        FactCaps::default(),
        None,
    );
    assert_eq!(read_hubcost_unit_main_pids(&ctx, &json!([])).unwrap(), json!({}));
    assert_eq!(read_hubcost_unit_main_pids(&ctx, &json!(["--bad", "a b"])).unwrap(), json!({}));
}

fn fake_proc(root: &Path, pid: u64, exe: &Path, cgroup: &str) {
    let dir = root.join(pid.to_string());
    fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(exe, dir.join("exe")).unwrap();
    fs::write(dir.join("cgroup"), cgroup).unwrap();
}

#[test]
fn a_release_daemon_is_found_by_its_exe_and_service_whatever_its_unit_is_named() {
    let tmp = std::env::temp_dir().join(format!("hubcost-release-daemons-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let proc_root = tmp.join("proc");
    let releases = tmp.join("estate/releases");
    let user = "0::/user.slice/user-1000.slice/user@1000.service";
    // A renamed front: no list names it, its exe runs from a release.
    fake_proc(&proc_root, 11, &releases.join("abc/bin/fleetd"), &format!("{user}/fleet.slice/fleet-front-renamed.service\n"));
    // A release GC'd under a running daemon still counts.
    fake_proc(&proc_root, 12, Path::new(&format!("{}/def/bin/fleetd (deleted)", releases.display())), &format!("{user}/fleet.slice/fleet-wallfront.service\n"));
    // fabd from anywhere, in a service.
    fake_proc(&proc_root, 13, Path::new("/work/fabd-rb/tree/bin/fabd"), &format!("{user}/app.slice/fleet-fabd.service\n"));
    // A seat's own `fleet` CLI from the release, in its call scope: not a daemon.
    fake_proc(&proc_root, 14, &releases.join("abc/bin/fleetd"), &format!("{user}/agents.slice/agents-x.slice/fleet-call-1-2.scope\n"));
    // A non-fleet service.
    fake_proc(&proc_root, 15, Path::new("/usr/bin/python3"), &format!("{user}/app.slice/other.service\n"));
    let got = release_daemons_in(&proc_root, std::slice::from_ref(&releases), &[11, 12, 13, 14, 15, 16]);
    assert_eq!(
        Value::Object(got),
        json!({ "11": "fleet-front-renamed.service", "12": "fleet-wallfront.service", "13": "fleet-fabd.service" })
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cgroup_service_takes_the_leaf_unit_and_never_the_user_manager() {
    assert_eq!(cgroup_service("0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/fleet-fleetd.service\n").as_deref(), Some("fleet-fleetd.service"));
    assert_eq!(cgroup_service("0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/fleet-fabd.service/jobs\n").as_deref(), Some("fleet-fabd.service"));
    assert_eq!(cgroup_service("0::/user.slice/user-1000.slice/user@1000.service/agents.slice/fleet-call-1.scope\n"), None);
    assert_eq!(cgroup_service("12:pids:/x.service\n"), None);
}
