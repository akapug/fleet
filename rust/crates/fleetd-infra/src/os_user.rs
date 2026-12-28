//! Shared across `fleetd-seats` (trusted launcher binding), `fleetd-front` and `fleetd-fab`
//! (socket `Peer::Other(uid)` admission on every request and reconnect), and `fleetd-console`
//! (unsupported-host and isolation status on seat cards).
//!
//! Identity comes ONLY from settings (`seats.isolated_seats` + `seats.os_user_map`), never from
//! CLI flags or environment variables. Shipped defaults are empty and carry no literal usernames.
//! Missing mappings, root/shared-login targets, ambiguous UIDs, unreadable settings, or an
//! unsupported host fail closed without shared-login fallback.

use crate::account::{Account, PasswdEntry};
use crate::seat_name::valid_name;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

/// Settings key listing seat names enrolled in per-OS-user isolation (default empty).
pub const ISOLATED_SEATS_KEY: &str = "seats.isolated_seats";
/// Settings key mapping enrolled seats to unprivileged OS usernames as `<seat>=<os_user>` (default empty).
pub const OS_USER_MAP_KEY: &str = "seats.os_user_map";
/// Settings key placing `fleetd.sock` and its seat aliases outside `<state_root>/run` (default empty).
pub const FRONT_SOCKET_DIR_KEY: &str = "front.socket_dir";
/// Trusted launcher binary used to switch to an enrolled pre-provisioned unprivileged OS user.
pub const LAUNCHER_BIN: &str = "sudo";
/// Socket mode when no isolated seats are enrolled: private to the daemon UID.
pub const SOCKET_MODE_PRIVATE: u32 = 0o600;
/// Socket mode when isolated seats are enrolled: daemon + shared isolation group/ACL, gated by `SO_PEERCRED`.
pub const SOCKET_MODE_ISOLATED: u32 = 0o660;

/// Strict POSIX unprivileged username check: `[a-z_][a-z0-9_-]{0,31}`, never `"root"`.
pub fn valid_os_username(user: &str) -> bool {
    if user.is_empty() || user.len() > 32 || user == "root" {
        return false;
    }
    let bytes = user.as_bytes();
    let first_ok = bytes[0].is_ascii_lowercase() || bytes[0] == b'_';
    first_ok
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

/// Whether this host can bind seats to distinct unprivileged OS users.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostSupport {
    Supported { launcher: String },
    Unsupported(String),
}

/// Evaluate host support for per-OS-user isolation from platform and launcher lookup.
pub fn host_support(platform: &str, which: &dyn Fn(&str) -> Option<String>) -> HostSupport {
    if !platform.starts_with("linux") {
        return HostSupport::Unsupported(format!(
            "per-OS-user seat isolation requires Linux (host platform is {platform})"
        ));
    }
    match which(LAUNCHER_BIN) {
        Some(exe) if !exe.trim().is_empty() => HostSupport::Supported { launcher: exe },
        _ => HostSupport::Unsupported(format!(
            "per-OS-user seat isolation requires `{LAUNCHER_BIN}` on PATH as the trusted launcher"
        )),
    }
}

/// Locate an executable by name on the current process's `PATH`.
#[cfg(unix)]
pub fn which_on_path(name: &str) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let path_var = std::env::var_os("PATH")?;
    let cwd = std::env::current_dir().ok()?;
    let executable = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let p = cwd.join(name);
        return executable(&p).then(|| p.to_string_lossy().into_owned());
    }
    std::env::split_paths(&path_var)
        .map(|dir| cwd.join(dir).join(name))
        .find(|p| executable(p))
        .map(|p| p.to_string_lossy().into_owned())
}

/// Live host support check for the running platform and `PATH`.
#[cfg(unix)]
pub fn live_host_support() -> HostSupport {
    host_support(std::env::consts::OS, &which_on_path)
}

/// System passwd lookup for a username (`getpwnam_r`).
#[cfg(unix)]
pub fn lookup_system_user(name: &str) -> io::Result<Option<PasswdEntry>> {
    crate::account::lookup(Account::Name(name))
}

/// Verified pre-provisioned unprivileged OS identity for one enrolled isolated seat.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPrincipal {
    pub seat: String,
    pub user: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

impl ResolvedPrincipal {
    pub fn private_key_path(&self) -> PathBuf {
        self.home
            .join(".fleet")
            .join("keys")
            .join(format!("{}.json", self.seat))
    }
}

/// Parsed settings-backed isolation enrollment and `seat -> os_user` binding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IsolationPolicy {
    isolated: BTreeSet<String>,
    seat_to_user: BTreeMap<String, String>,
    user_to_seat: BTreeMap<String, String>,
}

impl IsolationPolicy {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        !self.isolated.is_empty()
    }

    pub fn is_isolated(&self, seat: &str) -> bool {
        self.isolated.contains(seat)
    }

    /// Parse `seats.isolated_seats` and `seats.os_user_map` words, rejecting malformed entries,
    /// invalid/root OS usernames, duplicate seat mappings, and two seats sharing one OS user.
    pub fn from_words(isolated_words: &[String], map_words: &[String]) -> Result<Self, String> {
        let mut isolated = BTreeSet::new();
        for raw in isolated_words {
            let seat = raw.trim();
            if seat.is_empty() || !valid_name(seat) {
                return Err(format!(
                    "{ISOLATED_SEATS_KEY} holds invalid seat name {raw:?}"
                ));
            }
            isolated.insert(seat.to_owned());
        }
        let mut seat_to_user = BTreeMap::new();
        let mut user_to_seat = BTreeMap::new();
        for raw in map_words {
            let trimmed = raw.trim();
            let Some((seat_raw, user_raw)) = trimmed.split_once('=') else {
                return Err(format!(
                    "{OS_USER_MAP_KEY} entry {raw:?} must be `<seat>=<os_user>`"
                ));
            };
            let (seat, user) = (seat_raw.trim(), user_raw.trim());
            if seat.is_empty() || !valid_name(seat) {
                return Err(format!(
                    "{OS_USER_MAP_KEY} entry {raw:?} holds invalid seat name {seat:?}"
                ));
            }
            if !valid_os_username(user) {
                return Err(format!(
                    "{OS_USER_MAP_KEY} entry {raw:?} holds invalid or privileged OS username {user:?}"
                ));
            }
            if seat_to_user.insert(seat.to_owned(), user.to_owned()).is_some() {
                return Err(format!(
                    "{OS_USER_MAP_KEY} maps seat '{seat}' more than once"
                ));
            }
            if let Some(other) = user_to_seat.insert(user.to_owned(), seat.to_owned()) {
                return Err(format!(
                    "{OS_USER_MAP_KEY} maps OS user '{user}' to both '{other}' and '{seat}' (one OS user per seat)"
                ));
            }
        }
        Ok(Self {
            isolated,
            seat_to_user,
            user_to_seat,
        })
    }

    /// Parse from a settings JSON object (`<global>/settings.json`), accepting plain word arrays and
    /// `{"add": [...], "drop": [...]}` list deltas (`settings_keyed::resolve_delta`). Fails closed on invalid values.
    pub fn from_settings_map(settings: &Map<String, Value>) -> Result<Self, String> {
        let isolated = read_words_field(settings, ISOLATED_SEATS_KEY)?;
        let map = read_words_field(settings, OS_USER_MAP_KEY)?;
        Self::from_words(&isolated, &map)
    }

    /// Load from `<global>/settings.json`. Absent file is empty (off); unreadable or corrupt file fails closed.
    pub fn load_from_settings_file(path: &Path) -> Result<Self, String> {
        match read_settings_object(path)? {
            Some(obj) => Self::from_settings_map(&obj),
            None => Ok(Self::empty()),
        }
    }

    /// Resolve the pre-provisioned unprivileged OS principal for `seat`.
    /// Returns `Ok(None)` if `seat` is not in `seats.isolated_seats`.
    /// Fails closed if enrolled without a mapping, if the OS user does not exist, if uid == 0,
    /// if uid == `served_uid` (shared daemon login), or if `pw_dir` is not absolute.
    pub fn resolve_seat(
        &self,
        seat: &str,
        served_uid: u32,
        lookup_user: &dyn Fn(&str) -> io::Result<Option<PasswdEntry>>,
    ) -> Result<Option<ResolvedPrincipal>, String> {
        if !self.is_isolated(seat) {
            return Ok(None);
        }
        let Some(user) = self.seat_to_user.get(seat) else {
            return Err(format!(
                "{seat}: enrolled in {ISOLATED_SEATS_KEY} but has no mapping in {OS_USER_MAP_KEY}; refusing without shared-login fallback"
            ));
        };
        if !valid_os_username(user) {
            return Err(format!(
                "{seat}: mapped OS user {user:?} is invalid or privileged; refusing without shared-login fallback"
            ));
        }
        let pw = lookup_user(user)
            .map_err(|e| {
                format!(
                    "{seat}: OS user '{user}' lookup failed ({e}); refusing without shared-login fallback"
                )
            })?
            .ok_or_else(|| {
                format!(
                    "{seat}: enrolled OS user '{user}' does not exist on this host; refusing without shared-login fallback"
                )
            })?;
        if pw.uid == 0 {
            return Err(format!(
                "{seat}: enrolled OS user '{user}' resolves to uid 0 (root is forbidden); refusing"
            ));
        }
        if pw.uid == served_uid {
            return Err(format!(
                "{seat}: enrolled OS user '{user}' resolves to shared login uid {served_uid}; refusing without shared-login fallback"
            ));
        }
        if !pw.home.is_absolute() {
            return Err(format!(
                "{seat}: enrolled OS user '{user}' has non-absolute home '{}'; refusing",
                pw.home.display()
            ));
        }
        let unique = self.unique_enrolled_seat_for_uid(pw.uid, served_uid, lookup_user)?;
        if unique.as_deref() != Some(seat) {
            return Err(format!(
                "{seat}: enrolled OS user '{user}' uid {} did not uniquely resolve to '{seat}'; refusing without shared-login fallback",
                pw.uid
            ));
        }
        Ok(Some(ResolvedPrincipal {
            seat: seat.to_owned(),
            user: user.clone(),
            uid: pw.uid,
            gid: pw.gid,
            home: pw.home,
        }))
    }

    /// Single source of truth for the one-UID-per-enrolled-seat uniqueness invariant across launch
    /// (`resolve_seat`), seat cards (`seat_isolation_status`), and socket admission (`seat_for_peer_uid`).
    /// Never admits `uid == 0` or `uid == served_uid`; fails closed on lookup I/O errors or two distinct
    /// enrolled usernames resolving to the same UID.
    fn unique_enrolled_seat_for_uid(
        &self,
        uid: u32,
        served_uid: u32,
        lookup_user: &dyn Fn(&str) -> io::Result<Option<PasswdEntry>>,
    ) -> Result<Option<String>, String> {
        if uid == 0 || uid == served_uid || self.isolated.is_empty() {
            return Ok(None);
        }
        let mut matched: Option<(String, String)> = None;
        for seat in &self.isolated {
            let Some(user) = self.seat_to_user.get(seat) else {
                continue;
            };
            if !valid_os_username(user) {
                continue;
            }
            let Some(pw) = lookup_user(user).map_err(|e| {
                format!(
                    "OS user '{user}' (for seat '{seat}') lookup failed ({e}); refusing without shared-login fallback"
                )
            })? else {
                continue;
            };
            if pw.uid == 0 || pw.uid == served_uid {
                continue;
            }
            if pw.uid == uid {
                if let Some((prev_seat, prev_user)) = &matched {
                    return Err(format!(
                        "ambiguous enrolled OS UID {uid}: '{prev_seat}' ({prev_user}) and '{seat}' ({user}) resolve to the same UID; refusing without shared-login fallback"
                    ));
                }
                matched = Some((seat.clone(), user.clone()));
            }
        }
        Ok(matched.map(|(seat, _)| seat))
    }

    /// Return the unique enrolled isolated seat whose mapped OS user resolves to `uid`, or `Ok(None)`.
    /// Never admits `uid == 0` or `uid == served_uid`; fails closed on duplicate/ambiguous UIDs.
    pub fn seat_for_peer_uid(
        &self,
        uid: u32,
        served_uid: u32,
        lookup_user: &dyn Fn(&str) -> io::Result<Option<PasswdEntry>>,
    ) -> Result<Option<String>, String> {
        self.unique_enrolled_seat_for_uid(uid, served_uid, lookup_user)
    }
}

/// Socket permissions for a daemon serving this host's settings file: `0660` only when isolated seats
/// are actively enrolled, else `0600` (private to the daemon UID).
pub fn socket_mode_for_settings_file(path: &Path) -> u32 {
    match IsolationPolicy::load_from_settings_file(path) {
        Ok(policy) if policy.is_active() => SOCKET_MODE_ISOLATED,
        _ => SOCKET_MODE_PRIVATE,
    }
}

pub fn state_root_forbidden_mode_bits(state_root: &Path) -> u32 {
    let direct = state_root.join("settings.json");
    let settings_path = if std::fs::symlink_metadata(&direct).is_ok_and(|m| m.is_file()) {
        Some(direct)
    } else if state_root.file_name().is_some_and(|n| n == "fleetd-front") {
        state_root.parent().map(|g| g.join("settings.json"))
    } else {
        None
    };
    let isolation_active = settings_path.as_deref().is_some_and(|p| {
        IsolationPolicy::load_from_settings_file(p).is_ok_and(|policy| policy.is_active())
    });
    if isolation_active { 0o067 } else { 0o077 }
}

/// Seat-card isolation status for one seat on this host (`fleetd-console`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeatIsolationStatus {
    /// Seat is not enrolled in `seats.isolated_seats` and the host supports OS-user isolation.
    NotEnrolledSupported,
    /// Seat is not enrolled in `seats.isolated_seats`, and this host does not support OS-user isolation.
    NotEnrolledUnsupportedHost(String),
    /// Settings could not be read or parsed.
    Unreadable(String),
    /// Seat is enrolled in `seats.isolated_seats`, but this host does not support OS-user isolation.
    EnrolledUnsupportedHost(String),
    /// Seat is enrolled, host is supported, but mapping or OS user is invalid/missing.
    Misconfigured(String),
    /// Seat is enrolled, host is supported, and mapped OS user resolves to an unprivileged distinct UID.
    Ready { user: String, uid: u32 },
}

/// Evaluate seat-card isolation status for `seat` against `policy`, read once for all cards, and `support`.
pub fn seat_isolation_status(
    seat: &str,
    policy: &Result<IsolationPolicy, String>,
    support: &HostSupport,
    served_uid: u32,
    lookup_user: &dyn Fn(&str) -> io::Result<Option<PasswdEntry>>,
) -> SeatIsolationStatus {
    let policy = match policy {
        Ok(p) => p,
        Err(why) => return SeatIsolationStatus::Unreadable(why.clone()),
    };
    if !policy.is_isolated(seat) {
        return match support {
            HostSupport::Supported { .. } => SeatIsolationStatus::NotEnrolledSupported,
            HostSupport::Unsupported(why) => SeatIsolationStatus::NotEnrolledUnsupportedHost(why.clone()),
        };
    }
    if let HostSupport::Unsupported(why) = support {
        return SeatIsolationStatus::EnrolledUnsupportedHost(why.clone());
    }
    match policy.resolve_seat(seat, served_uid, lookup_user) {
        Ok(Some(principal)) => SeatIsolationStatus::Ready {
            user: principal.user,
            uid: principal.uid,
        },
        Ok(None) => SeatIsolationStatus::NotEnrolledSupported,
        Err(why) => SeatIsolationStatus::Misconfigured(why),
    }
}

fn read_words_field(settings: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{key} must contain strings only"))
            })
            .collect(),
        Some(other) => crate::settings_keyed::resolve_delta(&[], other)
            .ok_or_else(|| format!("{key} must be a list of words")),
    }
}

pub fn socket_dir_from_settings_map(settings: &Map<String, Value>) -> Result<Option<PathBuf>, String> {
    let Some(val) = settings.get(FRONT_SOCKET_DIR_KEY) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(raw) = val.as_str() else {
        return Err(format!("{FRONT_SOCKET_DIR_KEY} must be a string path"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() || path.components().any(|c| c == std::path::Component::ParentDir) {
        return Err(format!(
            "{FRONT_SOCKET_DIR_KEY} ({trimmed:?}) must be an absolute path with no `..`"
        ));
    }
    Ok(Some(path))
}

fn read_settings_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    match crate::filecache::read_bounded(path, u64::MAX) {
        Ok(bytes) => {
            let doc: Value = crate::json::decode(&bytes)
                .map_err(|e| format!("{}: invalid settings JSON: {e}", path.display()))?;
            let obj = doc
                .as_object()
                .ok_or_else(|| format!("{}: settings root is not a JSON object", path.display()))?;
            Ok(Some(obj.clone()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Resolve `front.socket_dir` from `<global>/settings.json`. Absent file returns `Ok(None)`;
/// unreadable/corrupt file or invalid value fails closed.
pub fn socket_dir_for_settings_file(path: &Path) -> Result<Option<PathBuf>, String> {
    match read_settings_object(path)? {
        Some(obj) => socket_dir_from_settings_map(&obj),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fake_passwd<'a>(
        entries: &'a [(&'a str, u32, u32, &'a str)],
    ) -> impl Fn(&str) -> io::Result<Option<PasswdEntry>> + 'a {
        move |name: &str| {
            Ok(entries.iter().find(|(n, ..)| *n == name).map(|(n, u, g, h)| PasswdEntry {
                name: (*n).to_owned(),
                uid: *u,
                gid: *g,
                home: PathBuf::from(h),
            }))
        }
    }

    #[test]
    fn policy_defaults_empty_and_validates_one_to_one_unprivileged_map() {
        let empty = IsolationPolicy::from_settings_map(&Map::new()).unwrap();
        assert!(!empty.is_active());
        assert!(empty.resolve_seat("seat-a", 1000, &fake_passwd(&[])).unwrap().is_none());

        // Reject root, duplicate seat, duplicate OS user, bad syntax.
        assert!(IsolationPolicy::from_words(&["seat-a".into()], &["seat-a=root".into()]).is_err());
        assert!(IsolationPolicy::from_words(&["seat-a".into()], &["seat-a=bad".into(), "seat-a=other".into()]).is_err());
        assert!(IsolationPolicy::from_words(&["seat-a".into(), "seat-b".into()], &["seat-a=stage_a".into(), "seat-b=stage_a".into()]).is_err());
        assert!(IsolationPolicy::from_words(&["seat-a".into()], &["no_equals".into()]).is_err());
        assert!(IsolationPolicy::from_words(&["../evil".into()], &[]).is_err());
    }

    #[test]
    fn resolve_seat_fails_closed_on_missing_map_root_or_shared_uid() {
        let lookup = fake_passwd(&[
            ("stage_a", 2001, 2001, "/tmp/stage_a"),
            ("stage_b", 2002, 2002, "/tmp/stage_b"),
            ("fake_root", 0, 0, "/root"),
            ("same_login", 1000, 1000, "/tmp/shared"),
        ]);
        let policy = IsolationPolicy::from_words(
            &["seat-a".into(), "seat-unmapped".into(), "seat-missing".into(), "seat-root".into(), "seat-shared".into()],
            &[
                "seat-a=stage_a".into(),
                "seat-missing=no_such_user".into(),
                "seat-root=fake_root".into(),
                "seat-shared=same_login".into(),
            ],
        )
        .unwrap();

        let p = policy.resolve_seat("seat-a", 1000, &lookup).unwrap().unwrap();
        assert_eq!((p.user.as_str(), p.uid, p.home.to_str()), ("stage_a", 2001, Some("/tmp/stage_a")));

        assert!(policy.resolve_seat("seat-unmapped", 1000, &lookup).unwrap_err().contains("refusing without shared-login fallback"));
        assert!(policy.resolve_seat("seat-missing", 1000, &lookup).unwrap_err().contains("does not exist"));
        assert!(policy.resolve_seat("seat-root", 1000, &lookup).unwrap_err().contains("uid 0"));
        assert!(policy.resolve_seat("seat-shared", 1000, &lookup).unwrap_err().contains("shared login uid 1000"));
    }

    #[test]
    fn peer_uid_admission_matches_only_enrolled_distinct_uid() {
        let lookup = fake_passwd(&[
            ("stage_a", 2001, 2001, "/tmp/stage_a"),
            ("stage_b", 2002, 2002, "/tmp/stage_b"),
            ("unlisted", 2003, 2003, "/tmp/unlisted"),
        ]);
        let policy = IsolationPolicy::from_words(
            &["seat-a".into(), "seat-b".into()],
            &["seat-a=stage_a".into(), "seat-b=stage_b".into(), "seat-c=unlisted".into()],
        )
        .unwrap();

        assert_eq!(policy.seat_for_peer_uid(2001, 1000, &lookup).unwrap().as_deref(), Some("seat-a"));
        assert_eq!(policy.seat_for_peer_uid(2002, 1000, &lookup).unwrap().as_deref(), Some("seat-b"));
        // Mapped in os_user_map but NOT enrolled in isolated_seats -> refused.
        assert_eq!(policy.seat_for_peer_uid(2003, 1000, &lookup).unwrap(), None);
        // Root and shared login UID never admitted as Peer::Other.
        assert_eq!(policy.seat_for_peer_uid(0, 1000, &lookup).unwrap(), None);
        assert_eq!(policy.seat_for_peer_uid(1000, 1000, &lookup).unwrap(), None);

        // Two distinct usernames resolving to the same UID -> ambiguous, fails closed.
        let dup_lookup = fake_passwd(&[
            ("stage_a", 2001, 2001, "/tmp/stage_a"),
            ("stage_b", 2001, 2001, "/tmp/stage_b"),
        ]);
        assert!(policy.seat_for_peer_uid(2001, 1000, &dup_lookup).is_err());
    }

    #[test]
    fn host_support_and_seat_card_status_cover_supported_and_unsupported_hosts() {
        let supported = host_support("linux", &|bin| (bin == "sudo").then(|| "/usr/bin/sudo".into()));
        assert_eq!(supported, HostSupport::Supported { launcher: "/usr/bin/sudo".into() });
        let no_linux = host_support("macos", &|_| Some("/usr/bin/sudo".into()));
        assert!(matches!(no_linux, HostSupport::Unsupported(_)));
        let no_sudo = host_support("linux", &|_| None);
        assert!(matches!(no_sudo, HostSupport::Unsupported(_)));

        let dir = std::env::temp_dir().join(format!("g5-os-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("settings.json");
        std::fs::write(
            &settings_path,
            json!({
                ISOLATED_SEATS_KEY: ["seat-a"],
                OS_USER_MAP_KEY: ["seat-a=stage_a"],
            })
            .to_string(),
        )
        .unwrap();
        let lookup = fake_passwd(&[("stage_a", 2001, 2001, "/tmp/stage_a")]);

        assert_eq!(
            seat_isolation_status("seat-a", &IsolationPolicy::load_from_settings_file(&settings_path), &supported, 1000, &lookup),
            SeatIsolationStatus::Ready { user: "stage_a".into(), uid: 2001 }
        );
        assert!(matches!(
            seat_isolation_status("seat-a", &IsolationPolicy::load_from_settings_file(&settings_path), &no_linux, 1000, &lookup),
            SeatIsolationStatus::EnrolledUnsupportedHost(_)
        ));
        assert!(matches!(
            seat_isolation_status("seat-other", &IsolationPolicy::load_from_settings_file(&settings_path), &no_linux, 1000, &lookup),
            SeatIsolationStatus::NotEnrolledUnsupportedHost(_)
        ));
        assert_eq!(
            seat_isolation_status("seat-other", &IsolationPolicy::load_from_settings_file(&settings_path), &supported, 1000, &lookup),
            SeatIsolationStatus::NotEnrolledSupported
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: two distinct OS usernames resolving to the same UID must be refused consistently across launch (`resolve_seat`), seat card (`seat_isolation_status`), and socket admission (`seat_for_peer_uid`) so two isolated seats never launch on a shared UID and then fail on connection.
    #[test]
    fn resolve_seat_and_card_refuse_duplicate_uid_aliases_like_peer_admission() {
        let dir = std::env::temp_dir().join(format!("g5-os-user-dup-uid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("settings.json");
        std::fs::write(
            &settings_path,
            json!({
                ISOLATED_SEATS_KEY: ["seat-a", "seat-b"],
                OS_USER_MAP_KEY: ["seat-a=stage_a", "seat-b=stage_a_alias"],
            })
            .to_string(),
        )
        .unwrap();
        let dup_lookup = fake_passwd(&[
            ("stage_a", 2001, 2001, "/tmp/stage_a"),
            ("stage_a_alias", 2001, 2001, "/tmp/stage_a_alias"),
        ]);
        let policy = IsolationPolicy::load_from_settings_file(&settings_path).unwrap();
        let supported = host_support("linux", &|bin| (bin == "sudo").then(|| "/usr/bin/sudo".into()));

        assert!(
            policy.resolve_seat("seat-a", 1000, &dup_lookup).is_err(),
            "resolve_seat must refuse distinct usernames aliasing the same UID"
        );
        assert!(
            policy.resolve_seat("seat-b", 1000, &dup_lookup).is_err(),
            "resolve_seat must refuse both seats aliasing the same UID"
        );
        assert!(
            matches!(
                seat_isolation_status("seat-a", &IsolationPolicy::load_from_settings_file(&settings_path), &supported, 1000, &dup_lookup),
                SeatIsolationStatus::Misconfigured(_)
            ),
            "seat card must show Misconfigured for aliased UID, not Ready"
        );
        assert!(policy.seat_for_peer_uid(2001, 1000, &dup_lookup).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: `fleet settings set seats.isolated_seats --add <seat>` and `--add` on `seats.os_user_map` write `{"add":[...],"drop":[]}` delta objects into `settings.json`; `os_user` readers (policy, socket mode, peer UID admission, seat card) must accept both plain arrays and valid delta objects while still failing closed on malformed objects or invalid entries.
    #[test]
    fn delta_object_settings_work_for_policy_socket_mode_and_seat_card() {
        let dir = std::env::temp_dir().join(format!("g5-os-user-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings_path = dir.join("settings.json");
        let lookup = fake_passwd(&[
            ("app_qwen", 2001, 2001, "/tmp/app_qwen"),
            ("stage_b", 2002, 2002, "/tmp/stage_b"),
        ]);
        let supported = host_support("linux", &|bin| (bin == "sudo").then(|| "/usr/bin/sudo".into()));

        // Exact shape written by `fleet settings set ... --add ...`: {"add":[...],"drop":[]}
        std::fs::write(
            &settings_path,
            json!({
                ISOLATED_SEATS_KEY: {"add": ["app-qwen", "seat-b"], "drop": ["seat-b"]},
                OS_USER_MAP_KEY: {"add": ["app-qwen=app_qwen"], "drop": []},
            })
            .to_string(),
        )
        .unwrap();

        let policy = IsolationPolicy::load_from_settings_file(&settings_path).expect("delta settings parse");
        assert!(policy.is_active());
        assert!(policy.is_isolated("app-qwen"));
        assert!(!policy.is_isolated("seat-b"));
        let p = policy.resolve_seat("app-qwen", 1000, &lookup).unwrap().unwrap();
        assert_eq!((p.user.as_str(), p.uid), ("app_qwen", 2001));
        assert_eq!(policy.seat_for_peer_uid(2001, 1000, &lookup).unwrap().as_deref(), Some("app-qwen"));
        assert_eq!(socket_mode_for_settings_file(&settings_path), SOCKET_MODE_ISOLATED);
        assert_eq!(
            seat_isolation_status("app-qwen", &IsolationPolicy::load_from_settings_file(&settings_path), &supported, 1000, &lookup),
            SeatIsolationStatus::Ready { user: "app_qwen".into(), uid: 2001 }
        );

        // Empty delta object (`add: [], drop: []`) or drop-only parses as inactive.
        std::fs::write(
            &settings_path,
            json!({
                ISOLATED_SEATS_KEY: {"add": [], "drop": []},
                OS_USER_MAP_KEY: {"drop": ["app-qwen=app_qwen"]},
            })
            .to_string(),
        )
        .unwrap();
        let empty = IsolationPolicy::load_from_settings_file(&settings_path).expect("empty delta parses");
        assert!(!empty.is_active());
        assert_eq!(socket_mode_for_settings_file(&settings_path), SOCKET_MODE_PRIVATE);

        // Strict fail-closed validation on invalid delta shapes and non-list values.
        for bad in [
            json!({}),
            json!({"add": ["app-qwen"], "extra": []}),
            json!({"add": [123], "drop": []}),
            json!({"add": [""], "drop": []}),
            json!({"add": "app-qwen"}),
            json!("app-qwen"),
            json!(42),
        ] {
            let mut m = Map::new();
            m.insert(ISOLATED_SEATS_KEY.into(), bad.clone());
            assert!(
                IsolationPolicy::from_settings_map(&m).is_err(),
                "invalid value {bad} must fail closed"
            );
        }
        // Invalid entry inside a valid delta object still fails closed.
        let mut bad_word = Map::new();
        bad_word.insert(ISOLATED_SEATS_KEY.into(), json!({"add": ["app-qwen"], "drop": []}));
        bad_word.insert(OS_USER_MAP_KEY.into(), json!({"add": ["app-qwen=root"], "drop": []}));
        assert!(IsolationPolicy::from_settings_map(&bad_word).is_err());

        // front.socket_dir parsing: empty/absent -> None, absolute -> Some, relative/parent/non-string -> Err.
        assert_eq!(socket_dir_from_settings_map(&Map::new()).unwrap(), None);
        let mut ok_dir = Map::new();
        ok_dir.insert(FRONT_SOCKET_DIR_KEY.into(), json!("/run/fleet/1000"));
        assert_eq!(
            socket_dir_from_settings_map(&ok_dir).unwrap().as_deref(),
            Some(Path::new("/run/fleet/1000"))
        );
        for bad in [json!("rel/dir"), json!("/run/fleet/../etc"), json!(42)] {
            let mut m = Map::new();
            m.insert(FRONT_SOCKET_DIR_KEY.into(), bad.clone());
            assert!(socket_dir_from_settings_map(&m).is_err(), "{bad} must fail closed");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
