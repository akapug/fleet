//! What a boot brought the seats back with: the boot, the machine, the release, and the settings its boot pass read.
//!
//! The boot pass keeps it in `.state/seat-wake.json` (`booted`), scripts/reboot-acceptance copies it into its receipt, and
//! release gate 10 holds the receipt against the machine as it is now ([`unproven`]): seats that came back on another
//! machine, or under another boot setup of this one, prove nothing of what boots here. The boot setup is each setting as this
//! machine reads it, its own value or the release's shipped default, and the unit its server runs in with what brings that
//! up. The release itself is left out: each one is booted in a virtual machine (scripts/release-vm-boot). A setting is kept
//! as its key and a digest of its value, never the value: a start's words can hold what belongs in no second file.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The settings the seat waker takes from its own mount (crate::waketick::Settings) and hands to the boot pass, which
/// reads every other one through [`crate::duty`]'s one reader, where [`note`] sees it.
const PASS_SETTINGS: [&str; 5] =
    ["seats.seat_wake", "seats.reattach_orphans", "fleet_wake.boot_settle_s", "fleet_wake.proxy_wait_s", "fleet_wake.resume_tries_per_boot"];

/// The `booted` part of the seat-wake record and of a reboot receipt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Booted {
    pub boot_id: String,
    pub machine: Option<String>,
    /// None as well when the release changed before the boot pass ended: no one release brought the seats back.
    pub release: Option<String>,
    /// Each setting the boot pass read, by a digest of the value it was first read with.
    pub settings: BTreeMap<String, String>,
    /// The unit the server runs in, its drop-ins and what brings it up at a boot, by a digest: None when it runs in none, so
    /// nothing starts it at a boot.
    #[serde(default)]
    pub unit: Option<String>,
}

impl Booted {
    /// The machine under `proc_root` as it is now, run by `release`, with the pass's own settings as `global` holds them.
    pub fn here(global: &Path, proc_root: &Path, release: Option<String>) -> Self {
        let settings = crate::duty::read_settings_cached(global)
            .map(|file| PASS_SETTINGS.iter().map(|key| ((*key).to_owned(), digest(key, value(&file, crate::duty::shipped_defaults(), key)))).collect())
            .unwrap_or_default();
        Self { boot_id: line(&proc_root.join("sys/kernel/random/boot_id")).unwrap_or_default(), machine: machine(proc_root), release, settings, unit: unit(proc_root) }
    }

    /// Adds what the pass read since; the value a setting was first read with stands.
    pub(crate) fn add(&mut self, read: BTreeMap<String, String>) {
        for (key, value) in read {
            self.settings.entry(key).or_insert(value);
        }
    }

    /// The pass ended under `release`.
    pub(crate) fn end(&mut self, release: Option<&str>) {
        self.release = self.release.take().filter(|began| Some(began.as_str()) == release);
    }
}

fn line(path: &Path) -> Option<String> {
    let bytes = crate::wake::read::read_regular(path).ok()??;
    Some(String::from_utf8(bytes).ok()?.trim().to_owned()).filter(|s| !s.is_empty())
}

/// This machine, by a digest of its machine-id: systemd asks that the id itself be shown to nobody.
fn machine(proc_root: &Path) -> Option<String> {
    line(&proc_root.with_file_name("etc").join("machine-id")).map(|id| short(&["reboot receipt", &id]))
}

/// The systemd user unit this process runs in, read from its cgroup: the unit's file and drop-ins where a machine keeps its
/// own (systemd.unit(5)), and what brings it up at a boot, the targets it is enabled in and the users who linger. A release
/// id in them is blanked: a flip writes it, not whoever runs the machine.
fn unit(proc_root: &Path) -> Option<String> {
    let cgroup = line(&proc_root.join("self/cgroup"))?;
    let name = cgroup.rsplit('/').find(|part| part.ends_with(".service"))?;
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")));
    let dirs = [config, Some(proc_root.with_file_name("etc"))].into_iter().flatten().map(|d| d.join("systemd/user"));
    let (mut found, mut parts) = (false, vec!["boot unit".to_owned(), name.to_owned()]);
    for dir in dirs {
        let dropins = dir.join(format!("{name}.d"));
        let more: Vec<PathBuf> = names(&dropins)?.into_iter().filter(|n| n.ends_with(".conf")).map(|n| dropins.join(n)).collect();
        for path in std::iter::once(dir.join(name)).chain(more) {
            let Some(bytes) = crate::wake::read::read_regular(&path).ok()? else { continue };
            found |= path.ends_with(name);
            parts.extend([path.file_name()?.to_string_lossy().into_owned(), without_release_ids(&String::from_utf8_lossy(&bytes))]);
        }
        for target in names(&dir)?.into_iter().filter(|n| n.ends_with(".wants") || n.ends_with(".requires")) {
            if names(&dir.join(&target))?.iter().any(|n| n == name) {
                parts.push(format!("enabled in {target}"));
            }
        }
    }
    let lingers = names(&proc_root.with_file_name("var").join("lib/systemd/linger"))?;
    parts.push(format!("lingers: {}", lingers.join(" ")));
    found.then(|| short(&parts.iter().map(String::as_str).collect::<Vec<_>>()))
}

/// What stands in `dir`, by name and in order; nothing when there is no such folder.
fn names(dir: &Path) -> Option<Vec<String>> {
    let mut names = match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned())).collect::<Result<Vec<_>, _>>().ok()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        // fail-open-allow: None is a reason in `unproven`, so what does not read makes the receipt stale
        Err(_) => return None,
    };
    names.sort();
    Some(names)
}

fn without_release_ids(text: &str) -> String {
    let id = |word: &str| word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit());
    text.split('/').map(|part| if id(part) { "" } else { part }).collect::<Vec<_>>().join("/")
}

fn short(parts: &[&str]) -> String {
    fleetd_infra::crypto::sha256_hex(parts.join("\0").as_bytes())[..16].to_owned()
}

/// A setting as the machine reads it: its own value, else the shipped default.
fn value<'a>(file: &'a Map<String, Value>, shipped: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    crate::duty::own_setting(file, key).or_else(|| shipped.get(key))
}

fn digest(key: &str, value: Option<&Value>) -> String {
    short(&[key, &value.map(Value::to_string).unwrap_or_default()])
}

thread_local! {
    static READ: RefCell<Option<BTreeMap<String, String>>> = const { RefCell::new(None) };
}

/// Duty 2's settings reader says each setting it answers; kept while a [`Watch`] is open on this thread.
pub(crate) fn note(key: &str, value: Option<&Value>) {
    READ.with_borrow_mut(|read| {
        if let Some(read) = read {
            if !read.contains_key(key) {
                read.insert(key.to_owned(), digest(key, value));
            }
        }
    });
}

/// Keeps the settings this thread reads until it is dropped.
pub(crate) struct Watch;

impl Watch {
    pub(crate) fn open() -> Self {
        READ.set(Some(BTreeMap::new()));
        Self
    }

    pub(crate) fn read(&self) -> BTreeMap<String, String> {
        READ.with_borrow(|read| read.clone().unwrap_or_default())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        READ.set(None);
    }
}

/// Why a receipt's `booted` does not stand for this machine as it runs now: none when it does. What the receipt does not
/// record, or what does not read here, is a reason too.
pub fn unproven(booted: Option<&Value>, global: &Path, proc_root: &Path) -> Vec<String> {
    unproven_by(booted, global, proc_root, crate::duty::shipped_defaults())
}

/// [`unproven`] under a release that ships `shipped`.
fn unproven_by(booted: Option<&Value>, global: &Path, proc_root: &Path, shipped: &Map<String, Value>) -> Vec<String> {
    let Some(was) = booted.filter(|v| v.is_object()).and_then(|v| Booted::deserialize(v).ok()) else {
        return vec!["the receipt does not record what the machine booted with".into()];
    };
    let now = Booted::here(global, proc_root, None);
    let mut why = Vec::new();
    if was.machine.is_none() || was.machine != now.machine {
        why.push("the receipt is not shown to be this machine's".into());
    }
    if was.boot_id.is_empty() || was.boot_id != now.boot_id {
        why.push("the receipt is not shown to be of this boot".into());
    }
    if was.release.is_none() {
        why.push("the receipt names no one release that brought the seats back".into());
    }
    if was.unit.is_none() || was.unit != now.unit {
        why.push("the unit that starts the server at boot stands otherwise now, or did not read".into());
    }
    match crate::duty::read_settings_cached(global) {
        Err(unread) => why.push(format!("the settings do not read now: {unread}")),
        Ok(file) => {
            let moved = moved(&was, &file, shipped);
            if !moved.is_empty() {
                let shown: Vec<&str> = moved.iter().take(3).copied().collect();
                why.push(format!("{} setting(s) the boot pass read stand otherwise now: {}", moved.len(), shown.join(", ")));
            }
        }
    }
    why
}

fn moved<'a>(was: &'a Booted, file: &Map<String, Value>, shipped: &Map<String, Value>) -> BTreeSet<&'a str> {
    let read = was.settings.keys().map(String::as_str).chain(PASS_SETTINGS);
    read.filter(|key| was.settings.get(*key) != Some(&digest(key, value(file, shipped, key)))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_record_stands_only_for_the_boot_machine_and_the_boot_setup_and_defaults_it_was_made_with() {
        let root = std::env::temp_dir().join(format!("g5-bootproof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let put = |path: &str, text: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), text).unwrap();
        };
        put("proc/sys/kernel/random/boot_id", "boot-1\n");
        put("etc/machine-id", "0123\n");
        put("proc/self/cgroup", "0::/user.slice/user@1000.service/fleet.slice/a-server.service\n");
        put("etc/systemd/user/a-server.service", "[Service]\nRestart=on-failure\n");
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let front = "etc/systemd/user/a-server.service.d/30-front.conf";
        let start = |release: &str| format!("[Service]\nExecStart=/x/releases/{release}/bin/fleetd\n");
        put(front, &start(&a));
        let (wanted, lingers) = ("etc/systemd/user/default.target.wants/a-server.service", "var/lib/systemd/linger/op");
        put(wanted, "");
        put(lingers, "");
        let (global, proc) = (root.join("global"), root.join("proc"));
        put("global/settings.json", &json!({"seats.start.argv": ["--key", "hush"], "seats.beaconless_grace_s": 7}).to_string());
        let mut booted = Booted::here(&global, &proc, Some(a.clone()));
        {
            let watch = Watch::open();
            let file = crate::duty::read_settings_cached(&global).unwrap();
            for key in ["seats.start.argv", "seats.beaconless_grace_s", "seats.no_such_key"] {
                note(key, value(&file, crate::duty::shipped_defaults(), key));
            }
            booted.add(watch.read());
        }
        assert!(Watch::open().read().is_empty(), "a watch starts empty");
        let kept = json!(booted);
        assert_eq!(kept["settings"].as_object().unwrap().len(), PASS_SETTINGS.len() + 3, "{kept}");
        assert!(!kept.to_string().contains("hush") && !kept.to_string().contains("0123"), "keys and digests only: {kept}");
        let judge = |kept: &Value| unproven(Some(kept), &global, &proc).join("; ");
        assert_eq!(judge(&kept), "");
        // The next release is fleet's change, not this machine's; another start line, or a server in no unit, is.
        put(front, &start(&b));
        assert_eq!(judge(&kept), "");
        put(front, "[Service]\nExecStart=/nowhere\n");
        assert!(judge(&kept).contains("the unit that starts the server"));
        put(front, &start(&a));
        // The unit's own text stands, but no boot starts it: it is disabled, or its user no longer lingers.
        for gone in [wanted, lingers] {
            std::fs::remove_file(root.join(gone)).unwrap();
            assert!(judge(&kept).contains("the unit that starts the server"), "{gone}");
            put(gone, "");
            assert_eq!(judge(&kept), "", "{gone}");
        }
        put("proc/self/cgroup", "0::/user.slice/a-shell.scope\n");
        assert!(judge(&kept).contains("the unit that starts the server"));
        put("proc/self/cgroup", "0::/user.slice/user@1000.service/fleet.slice/a-server.service\n");
        assert_eq!(unproven(None, &global, &proc).len(), 1);
        for (field, says) in [("machine", "this machine's"), ("boot_id", "this boot"), ("release", "names no one release"), ("unit", "the unit that starts the server")] {
            let mut short = kept.clone();
            short[field] = if field == "boot_id" { json!("") } else { Value::Null };
            assert!(judge(&short).contains(says), "{field}: {}", judge(&short));
        }
        let mut short = kept.clone();
        short["settings"].as_object_mut().unwrap().remove("seats.seat_wake");
        assert!(judge(&short).contains("seats.seat_wake"));

        // A later release ships another default: the machine reads it at its next boot unless its own file sets the key.
        let mut shipped = crate::duty::shipped_defaults().clone();
        for (key, says) in [("seats.no_such_key", "seats.no_such_key"), ("seats.seat_wake", "seats.seat_wake"), ("seats.beaconless_grace_s", "")] {
            let was = shipped.insert(key.to_owned(), json!("another default"));
            let why = unproven_by(Some(&kept), &global, &proc, &shipped).join("; ");
            assert!(if says.is_empty() { why.is_empty() } else { why.ends_with(says) }, "a changed default of {key}: {why}");
            match was { Some(v) => shipped.insert(key.to_owned(), v), None => shipped.remove(key) };
        }

        // The release changed while the seats came back.
        let mut flipped = booted.clone();
        flipped.end(Some(&a));
        assert_eq!(flipped, booted);
        flipped.end(Some(&b));
        assert_eq!(flipped.release, None);

        // Another machine, the next boot, and a setting set otherwise.
        put("etc/machine-id", "4567\n");
        assert!(judge(&kept).contains("this machine's"));
        put("etc/machine-id", "0123\n");
        put("proc/sys/kernel/random/boot_id", "boot-2\n");
        assert!(judge(&kept).contains("this boot"));
        put("proc/sys/kernel/random/boot_id", "boot-1\n");
        put("global/settings.json", &json!({"seats.start.argv": ["--key", "other"], "seats.beaconless_grace_s": 7, "not.read": 1}).to_string());
        assert!(judge(&kept).ends_with("1 setting(s) the boot pass read stand otherwise now: seats.start.argv"), "{}", judge(&kept));
        put("global/settings.json", "{broken");
        assert!(judge(&kept).contains("do not read now"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
