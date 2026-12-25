//! The pool-seat rehome law: a pool seat lives on the fleet home, and `fleet seat rehome` moves it anywhere else only under a pin with an end and a reason.
//!
//! WHO IS A POOL SEAT: every seat that is not project-homed. A seat is project-homed when its record's `project` is a
//! `project=` word of `capacity.homed_pools`, or when the account its current home is on is one of the owner's
//! `switchrule.excluded_homes`. Those are the settings autoswitch's own project-homed exclusion reads, so this law
//! declares no second list. The second clause covers a project whose seats' project name is not the pool's (seats
//! on `d@` under a project name that pool does not carry).
//!
//! THE PIN: `rehome_pin` on the seat record, `{until, because, home, at, by}` with `until` in epoch seconds. Autoswitch
//! (fleetd-planner `autoswitch::off_home`) does not count a seat as off-home while its pin holds, and moves it back onto
//! the fleet home at its turn end once the pin has expired. Any move onto the fleet home ends the pin.

use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const META_CACHE_MAX: usize = 512;

#[derive(Default)]
struct RehomeMetaCache {
    tick: u64,
    entries: HashMap<(PathBuf, bool), (FileStamp, Option<String>, u64)>,
}

static REHOME_META_CACHE: OnceLock<Mutex<RehomeMetaCache>> = OnceLock::new();

fn meta_cache() -> &'static Mutex<RehomeMetaCache> {
    REHOME_META_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new("seats.rehome.meta_cache", "rehome.rs:REHOME_META_CACHE", "stamp-keyed Claude home account/plan cache")
                .bound(META_CACHE_MAX);
            let Some(held) = REHOME_META_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(RehomeMetaCache::default())
    })
}

fn cached_meta(path: PathBuf, is_plan: bool, parse: impl FnOnce(&[u8]) -> Option<String>) -> Option<String> {
    let key = (path, is_plan);
    let Some(stamp) = FileStamp::of_file(&key.0) else {
        if let Ok(mut guard) = meta_cache().lock() {
            guard.entries.remove(&key);
        }
        return None;
    };
    let settled = stamp.settled();
    if settled {
        if let Ok(mut guard) = meta_cache().lock() {
            if guard.entries.get(&key).is_some_and(|(s, _, _)| *s == stamp) {
                guard.tick = guard.tick.wrapping_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.entries.get_mut(&key) {
                    entry.2 = tick;
                    return entry.1.clone();
                }
            }
        }
    }
    let val = crate::wake::read::read_regular(&key.0).ok().flatten().and_then(|bytes| parse(&bytes));
    if settled && FileStamp::of_file(&key.0) == Some(stamp) {
        if let Ok(mut guard) = meta_cache().lock() {
            if !guard.entries.contains_key(&key) && guard.entries.len() >= META_CACHE_MAX {
                if let Some(oldest) = guard.entries.iter().min_by_key(|(_, (_, _, t))| *t).map(|(k, _)| k.clone()) {
                    guard.entries.remove(&oldest);
                }
            }
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            guard.entries.insert(key, (stamp, val.clone(), tick));
        }
    }
    val
}

/// The seat record field a pinned rehome writes and autoswitch reads.
pub const PIN_FIELD: &str = "rehome_pin";

/// The projects homed to their own team accounts: each `project=` word of `capacity.homed_pools`
/// (`POOL=FAMILY:ACCOUNT[+ACCOUNT]:project=NAME`, the shape fleetd-planner's publisher reads).
pub fn homed_projects(pools: Option<&Value>) -> Vec<String> {
    words(pools).iter().filter_map(|w| w.split_once('=').map(|(_, spec)| spec))
        .filter_map(|spec| spec.split(':').skip(2).find_map(|p| p.trim().strip_prefix("project=")).map(str::to_owned))
        .filter(|p| !p.is_empty()).collect()
}

pub fn measured_key(name: &str) -> String {
    let canon = name.split('#').next().unwrap_or_default().trim().to_lowercase();
    format!("m-{}", &fleetd_infra::crypto::sha256_hex(canon.as_bytes())[..16])
}

/// Each account `capacity.homed_pools` homes to a project (`POOL=FAMILY:ACCOUNT[+ACCOUNT]:project=NAME`), as
/// (family, account, project): the family and account lowercased, the account as written (an address or its `m-` measured
/// key), the project trimmed and possibly blank. A word with no family, no account or no `project=` homes nothing. Whose
/// account it is, by the owner's own word; a reader that acts on it judges blank or conflicting projects itself.
pub fn homed_owners(pools: Option<&Value>) -> Vec<(String, String, String)> {
    words(pools).iter().filter_map(|w| w.split_once('=')).filter_map(|(_, spec)| {
        let mut parts = spec.split(':');
        let family = parts.next()?.trim().to_lowercase();
        let accounts = parts.next()?;
        let project = parts.find_map(|p| p.trim().strip_prefix("project="))?.trim().to_owned();
        (!family.is_empty()).then(|| accounts.split('+').map(|x| x.trim().to_lowercase()).filter(|a| !a.is_empty())
            .map(|a| (family.clone(), a, project.clone())).collect::<Vec<_>>())
    }).flatten().collect()
}

/// A words setting's entries, trimmed, empties dropped.
pub fn words(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned).collect()
}

/// The account a Claude config dir's own `.claude.json` names (`oauthAccount.emailAddress`), lowercased; None when it
/// does not read or names none. Metadata only: no credential file is opened.
pub fn account_of(home: &Path) -> Option<String> {
    cached_meta(home.join(".claude.json"), false, |bytes| {
        let doc: Value = fleetd_infra::json::decode(bytes).ok()?;
        doc.get("oauthAccount")?.get("emailAddress")?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase)
    })
}

/// The plan a Claude config dir's login is on (`.credentials.json` `subscriptionType`), lowercased; None when it does not read.
pub fn plan_of(home: &Path) -> Option<String> {
    cached_meta(home.join(".credentials.json"), true, |bytes| {
        let doc: Value = fleetd_infra::json::decode(bytes).ok()?;
        doc.get("claudeAiOauth")?.get("subscriptionType")?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_lowercase)
    })
}

/// Why `record` is a project-homed seat, or None for a pool seat.
pub fn project_homed(record: &Map<String, Value>, homed_projects: &[String], excluded_accounts: &[String]) -> Option<String> {
    if let Some(p) = record.get("project").and_then(Value::as_str).filter(|p| homed_projects.iter().any(|h| h == p)) {
        return Some(format!("its project {p} is homed (capacity.homed_pools)"));
    }
    let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    let account = account_of(Path::new(home))?;
    excluded_accounts.iter().any(|e| e.eq_ignore_ascii_case(&account))
        .then(|| format!("its home {home} is on {account}, a project-homed account (switchrule.excluded_homes)"))
}

/// The fleet home `accounts.fleet_home_path` names, `{fleet}` expanded to the fleet home (the global dir's parent) and a
/// leading `~` to the user's home; None when unset.
pub fn fleet_home(raw: Option<&Value>, global: &Path) -> Option<PathBuf> {
    let raw = raw.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let fleet = global.parent().unwrap_or(global).to_string_lossy().into_owned();
    let raw = raw.replace("{fleet}", &fleet);
    Some(match raw.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(rest),
        None => PathBuf::from(raw),
    })
}

/// Whether two paths name the same directory: by real path when both resolve, else as written.
pub fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// THE OWNER DOOR'S MARK: the seat record field every `fleet seat rehome` off the fleet home writes, `{home, at,
/// by}`. Autoswitch (fleetd-planner `autoswitch::off_home`) reads it through [`rehomed_onto`]: while the record
/// still starts the seat on the home the mark names, no reset-order or wall move takes it off. Any move onto the
/// fleet home drops it.
pub const HOMED_FIELD: &str = "rehomed_by";

/// The mark a rehome onto `home` writes ([`HOMED_FIELD`]).
pub fn homed_mark(home: &str, at: f64, by: &str) -> Value {
    json!({"home": home, "at": at, "by": by})
}

/// WHERE THE SEAT REALLY RAN: the seat record field `{home, account, process, at}` written once a process of the seat is proven
/// alive on `home`, the account as its [`measured_key`] (null: not known). A start that was only let through, and then failed,
/// leaves none. A restore goes by it ([`ran_on`]). TWO WRITERS, one order: what a start confirmed ([`Started`], marked
/// `confirmed`) wins for its process whichever writes first; a live-set pass ([`note_ran`]) infers home and account only for a
/// process no start confirmed (one fleet handed to a shell, or a restored pane).
pub const RAN_FIELD: &str = "ran_on";

fn native_claude(record: &Map<String, Value>) -> bool {
    matches!(record.get("harness").and_then(Value::as_str), None | Some("claude" | crate::recipe::CLAUDE_NATIVE))
}

/// Stamp [`RAN_FIELD`] on a native Claude seat's `record` from a live look: its process `identity` (`proc:STARTTIME`) `pid` runs on
/// `home`. -> whether it wrote: once a process, and again when the seat was rehomed since and that process still runs there. Of a
/// process a start confirmed only that time moves, never the home or the account.
pub fn note_ran(record: &mut Map<String, Value>, home: &str, pid: i32, identity: &str, at: f64) -> bool {
    if home.trim().is_empty() || !native_claude(record) { return false; }
    let process = format!("{pid} {identity}");
    let rehomed = rehomed_at(record);
    if let Some(ran) = record.get_mut(RAN_FIELD).filter(|ran| ran.get("process").and_then(Value::as_str) == Some(process.as_str())) {
        let here = ran.get("home").and_then(Value::as_str) == Some(home);
        if here && ran.get("at").and_then(Value::as_f64) >= rehomed { return false; }
        if ran.get("confirmed") == Some(&Value::Bool(true)) {
            if here { ran["at"] = json!(at); }
            return here;
        }
    }
    let Some(account) = account_of(Path::new(home)) else { return false };
    record.insert(RAN_FIELD.into(), json!({"home": home, "account": measured_key(&account), "process": process, "at": at}));
    true
}

/// The home a start runs on and its account's [`measured_key`] (None: it did not read), read as the pane opens. A rehome or a
/// sign-in while the start finishes changes the record and the home, never what this process was started on.
pub struct Started { home: String, account: Option<String> }

impl Started {
    pub fn on(record: &Map<String, Value>) -> Option<Started> {
        let home = record.get("config_home").and_then(Value::as_str).filter(|h| !h.trim().is_empty())?;
        Some(Started { home: home.to_owned(), account: account_of(Path::new(home)).as_deref().map(measured_key) })
    }

    /// Stamp the process this start proved, over whatever a live look inferred for it meanwhile. An account that did not read is
    /// written as not known, never filled from a later look.
    pub fn note(&self, record: &mut Map<String, Value>, pid: i32, identity: &str, at: f64) {
        if !native_claude(record) { return; }
        record.insert(RAN_FIELD.into(), json!({"home": self.home, "account": self.account, "process": format!("{pid} {identity}"), "at": at, "confirmed": true}));
    }
}

fn rehomed_at(record: &Map<String, Value>) -> Option<f64> { record.get(HOMED_FIELD).and_then(|mark| mark.get("at")).and_then(Value::as_f64) }

/// What the seat's last run says of `home` and `account` (a [`measured_key`]): it ran there on that account, on another, or on one that
/// did not read as it started. None when it last ran elsewhere, never, or before its last rehome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ran { Here, OtherAccount, AccountNotKnown }

pub fn ran_on(record: &Map<String, Value>, home: &Path, account: &str) -> Option<Ran> {
    let ran = record.get(RAN_FIELD)?;
    if !ran.get("home").and_then(Value::as_str).is_some_and(|on| same_dir(Path::new(on), home)) { return None; }
    if ran.get("account").and_then(Value::as_str).is_some_and(|on| on != account) { return Some(Ran::OtherAccount); }
    ran.get("at").and_then(Value::as_f64).filter(|at| rehomed_at(record).is_none_or(|moved| *at > moved))?;
    Some(if ran.get("account").is_some_and(Value::is_string) { Ran::Here } else { Ran::AccountNotKnown })
}

/// Why the owner door put `record` on `home` and it still starts there, or None: its [`HOMED_FIELD`] names `home` and
/// so does its `config_home` (a later writer that moved the record elsewhere leaves a mark that holds nothing).
pub fn rehomed_onto(record: &Map<String, Value>, home: &Path) -> Option<String> {
    let mark = record.get(HOMED_FIELD)?;
    let marked = mark.get("home").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    let current = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty())?;
    if !same_dir(Path::new(marked), home) || !same_dir(Path::new(current), home) {
        return None;
    }
    let by = mark.get("by").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("an unnamed caller");
    let at = mark.get("at").and_then(Value::as_f64).and_then(crate::record::epoch_ts).unwrap_or_else(|| "an unrecorded time".into());
    Some(format!("homed by rehome (owner door): {by} put it on {marked} at {at}"))
}

/// The pin record a pinned rehome writes.
pub fn pin(until: f64, because: &str, home: &str, at: f64, by: &str) -> Value {
    json!({"until": until, "because": because, "home": home, "at": at, "by": by})
}

#[cfg(all(test, target_os = "linux"))]
mod account_cache_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    /// danger: stuck: `rehome::account_of` and `rehome::plan_of` previously called uncached `read_regular` on
    /// ~400 KiB `.claude.json` files per seat on every `capacity-board` and `seat-facts` run (~9-16 MiB/run);
    /// settled files must serve from a stamp-keyed cache (0 B read) while immediately following fleet-home
    /// directory symlink swaps and failing closed on symlinked `.claude.json`.
    #[test]
    fn account_of_and_plan_of_cache_settled_files_and_invalidate_on_symlink_swap() {
        let base = std::env::temp_dir().join(format!("fleet-rehome-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let acct_a = base.join("acct-a");
        let acct_b = base.join("acct-b");
        let fleet_home = base.join("fleet-home");
        std::fs::create_dir_all(&acct_a).unwrap();
        std::fs::create_dir_all(&acct_b).unwrap();

        let pad = "x".repeat(380 * 1024);
        std::fs::write(
            acct_a.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "Alpha@Example.com"}, "pad": &pad}).to_string(),
        )
        .unwrap();
        std::fs::write(
            acct_a.join(".credentials.json"),
            json!({"claudeAiOauth": {"subscriptionType": "Max"}, "pad": "y".repeat(32 * 1024)}).to_string(),
        )
        .unwrap();
        std::fs::write(
            acct_b.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": "Beta@Example.com"}, "pad": &pad}).to_string(),
        )
        .unwrap();
        std::fs::write(
            acct_b.join(".credentials.json"),
            json!({"claudeAiOauth": {"subscriptionType": "Pro"}, "pad": "z".repeat(32 * 1024)}).to_string(),
        )
        .unwrap();
        symlink(&acct_a, &fleet_home).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        assert_eq!(account_of(&fleet_home).as_deref(), Some("alpha@example.com"));
        assert_eq!(plan_of(&fleet_home).as_deref(), Some("max"));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..20 {
            assert_eq!(account_of(&fleet_home).as_deref(), Some("alpha@example.com"));
            assert_eq!(plan_of(&fleet_home).as_deref(), Some("max"));
        }
        let warm_20x = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!("[METRIC rehome_account_cache_20x] warm_20x={warm_20x}");
        assert!(
            warm_20x < 16 * 1024,
            "20x warm account_of+plan_of over settled ~412 KiB files must read < 16 KiB, read {warm_20x} B"
        );

        // Atomic symlink swap of fleet_home -> acct_b must immediately return beta/pro.
        let tmp_link = base.join("fleet-home.next");
        symlink(&acct_b, &tmp_link).unwrap();
        std::fs::rename(&tmp_link, &fleet_home).unwrap();
        assert_eq!(account_of(&fleet_home).as_deref(), Some("beta@example.com"));
        assert_eq!(plan_of(&fleet_home).as_deref(), Some("pro"));

        // Fail-closed: replacing .claude.json itself with a symlink must return None.
        let decoy = base.join("decoy.json");
        std::fs::write(&decoy, json!({"oauthAccount": {"emailAddress": "decoy@example.com"}}).to_string()).unwrap();
        std::fs::remove_file(acct_b.join(".claude.json")).unwrap();
        symlink(&decoy, acct_b.join(".claude.json")).unwrap();
        assert_eq!(account_of(&fleet_home), None, "symlinked .claude.json must fail closed");

        let _ = std::fs::remove_dir_all(&base);
    }
}
