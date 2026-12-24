
use fleetd_infra::crypto::{ed25519_verify, hex_decode_lower};
use fleetd_seats::identity::store::{bootstrap, shared, shared::Shared, write, StoreError};
use fleetd_seats::identity::{self as seats, Deny};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RACY_WINDOW_NS: i128 = 2_000_000_000;

#[cfg(test)]
thread_local! {
    static TEST_NOW_OFFSET_NS: std::cell::Cell<i128> = const { std::cell::Cell::new(0) };
    static TEST_DENY_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn unix_now_ns() -> Option<i128> {
    let base = fleetd_infra::time::unix_now_ns()?;
    #[cfg(test)]
    {
        Some(base.saturating_add(TEST_NOW_OFFSET_NS.with(std::cell::Cell::get)))
    }
    #[cfg(not(test))]
    {
        Some(base)
    }
}

pub const PROOF_PREFIX: &[u8] = b"fleetd-seat-auth/1\0";

pub const ERR_AUTHORITY_UNCONFIRMED: &str = "authority_unconfirmed";
pub const ERR_IDENTITY_SNAPSHOT_STALE: &str = "identity_snapshot_stale";
pub const ERR_IDENTITY_SNAPSHOT_UNCONFIRMED: &str = "identity_snapshot_unconfirmed";

pub const PARKED_AUTHORITY_UNCONFIRMED: &str =
    "this front's identity snapshot stopped being confirmed while the wait was parked; nothing was delivered, so ask again";

/// Human detail for each native front identity refusal code (`ERR_*`).
pub fn native_refusal_detail(code: &str) -> &'static str {
    match code {
        ERR_AUTHORITY_UNCONFIRMED => PARKED_AUTHORITY_UNCONFIRMED,
        ERR_IDENTITY_SNAPSHOT_STALE => "this front's identity snapshot has fallen behind; nothing was decided, so ask again",
        ERR_IDENTITY_SNAPSHOT_UNCONFIRMED => "this front has not yet confirmed its identity snapshot; nothing was decided, so ask again",
        _ => PARKED_AUTHORITY_UNCONFIRMED,
    }
}

/// Outcome of re-checking a parked wait's caller against the current identity store snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkedAuth {
    Confirmed,
    Unconfirmed,
    Revoked,
}

pub fn proof_message(domain_id: &str, challenge: &str, key_hex: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(PROOF_PREFIX.len() + domain_id.len() + challenge.len() + key_hex.len() + 2);
    for (i, part) in [PROOF_PREFIX, domain_id.as_bytes(), challenge.as_bytes(), key_hex.as_bytes()].into_iter().enumerate() {
        if i > 1 { out.push(0); }
        out.extend_from_slice(part);
    }
    out
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Identity {
    pub public_key_hex: String,
    pub principal_id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub repo_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub seat_id: Option<String>,
    #[serde(default)]
    pub incarnation_id: Option<String>,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub native_joined: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl Stamp {
    fn of(path: &Path) -> Option<Stamp> {
        std::fs::metadata(path).ok().map(|m| Stamp {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: i128::from(m.mtime())
                .saturating_mul(1_000_000_000)
                .saturating_add(i128::from(m.mtime_nsec())),
            ctime_ns: i128::from(m.ctime())
                .saturating_mul(1_000_000_000)
                .saturating_add(i128::from(m.ctime_nsec())),
        })
    }

    fn settled(self, now_ns: i128) -> bool {
        let latest = self.mtime_ns.max(self.ctime_ns);
        latest <= now_ns && now_ns.saturating_sub(latest) >= RACY_WINDOW_NS
    }
}

/// What one read of the store holds.
struct Snapshot {
    /// The store's change count and the deny policy's monotonic generation this copy was read under;
    /// None for one never read.
    under: Option<(u64, u64)>,
    by_key: HashMap<String, Arc<Identity>>,
    /// Every identity's display name (`Roster::known` in O(1)).
    known_names: HashSet<String>,
    /// Seated identities by exact name: `Some(id)` when unique, `None` when ambiguous (`Identities::by_name` in O(1)).
    by_name_seat: HashMap<String, Option<Arc<Identity>>>,
    /// Seated identities' stored display spelling keyed by lowercased name (`Roster::seat_label` in O(1)).
    seat_label_lower: HashMap<String, String>,
    /// Whether the store read; one that did not holds no one and knows no name (UNKNOWN).
    read: bool,
    /// When this copy was read: one that did not read is read again [`UNREAD_RETRY`] after it.
    at: Instant,
}

impl Snapshot {
    fn empty(under: Option<(u64, u64)>) -> Self {
        Self {
            under,
            by_key: HashMap::new(),
            known_names: HashSet::new(),
            by_name_seat: HashMap::new(),
            seat_label_lower: HashMap::new(),
            read: false,
            at: Instant::now(),
        }
    }

    fn from_by_key(under: Option<(u64, u64)>, by_key: HashMap<String, Arc<Identity>>) -> Self {
        let mut known_names = HashSet::with_capacity(by_key.len());
        let mut by_name_seat: HashMap<String, Option<Arc<Identity>>> = HashMap::with_capacity(by_key.len());
        let mut seat_label_lower: HashMap<String, String> = HashMap::with_capacity(by_key.len());
        for id in by_key.values() {
            if let Some(name) = id.name.as_ref() {
                known_names.insert(name.clone());
                if id.seat_id.as_deref().is_some_and(|s| !s.is_empty()) {
                    by_name_seat
                        .entry(name.clone())
                        .and_modify(|slot| *slot = None)
                        .or_insert_with(|| Some(Arc::clone(id)));
                    if !name.is_empty() {
                        seat_label_lower
                            .entry(name.to_lowercase())
                            .or_insert_with(|| name.clone());
                    }
                }
            }
        }
        Self {
            under,
            by_key,
            known_names,
            by_name_seat,
            seat_label_lower,
            read: true,
            at: Instant::now(),
        }
    }
}

pub const UNREAD_RETRY: Duration = Duration::from_secs(3);

pub struct Identities {
    store: Option<Arc<Shared>>,
    seed: PathBuf,
    global: PathBuf,
    settings_path: PathBuf,
    domain_id: Mutex<Option<String>>,
    seeded: Mutex<Option<Stamp>>,
    policy: Mutex<(Option<Stamp>, u64, Arc<Deny>)>,
    held: Mutex<Arc<Snapshot>>,
}

impl Identities {
    pub fn open(store: Arc<Shared>, seed: PathBuf, global: &Path) -> Identities {
        Identities::over(Some(store), seed, global)
    }

    /// The identities of the front at `state_root` (its settings in `global`): its store as this process holds it. A
    /// store that will not open is said once and holds no one.
    pub fn at(state_root: &Path, global: &Path) -> Identities {
        let settings = crate::settings::Settings::load(global).unwrap_or_else(|_| crate::settings::Settings::defaults());
        let store = shared::at(state_root)
            .map_err(|e| eprintln!("fleetd: identity store {}: {}; no caller is proved", state_root.display(), e.text()))
            .ok();
        Identities::over(store, state_root.join(&settings.identities_file), global)
    }

    fn over(store: Option<Arc<Shared>>, seed: PathBuf, global: &Path) -> Identities {
        Identities {
            store,
            seed,
            global: global.to_path_buf(),
            settings_path: global.join(crate::settings::SETTINGS_FILE),
            domain_id: Mutex::new(None),
            seeded: Mutex::new(None),
            policy: Mutex::new((None, 0, Arc::new(Deny::All))),
            held: Mutex::new(Arc::new(Snapshot::empty(None))),
        }
    }

    /// The copy for this call: the held one while the store, the seed and the deny policy are where they were.
    fn current(&self) -> Arc<Snapshot> {
        let Some(store) = &self.store else {
            return Arc::clone(&self.held.lock().unwrap_or_else(|e| e.into_inner()));
        };
        self.import(store);
        let (policy_gen, deny) = self.deny_with_gen();
        let under = Some((store.changes(), policy_gen));
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        // A copy is reread when what it is keyed on moved, or when it did not read and its retry is due (fail closed
        // until then: an unread copy proves no one). `read_unless_handing` checks handover atomically under the store
        // gate so a refresh racing `hand_over_within` never parks while holding `self.held`.
        if held.under != under || (!held.read && held.at.elapsed() >= UNREAD_RETRY) {
            if let Some(fresh) = read_unless_handing(store, under, &deny) {
                *held = Arc::new(fresh);
            }
        }
        Arc::clone(&held)
    }

    fn deny_with_gen(&self) -> (u64, Arc<Deny>) {
        let stamp = Stamp::of(&self.settings_path);
        let settled = stamp
            .zip(unix_now_ns())
            .is_some_and(|(s, now)| s.settled(now));
        let mut policy = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        if settled && policy.0 == stamp {
            return (policy.1, Arc::clone(&policy.2));
        }
        #[cfg(test)]
        TEST_DENY_READS.with(|c| c.set(c.get() + 1));
        let next = seats::deny_policy(seats::flat_deny_read(&self.global));
        if *policy.2 != next {
            policy.1 = policy.1.wrapping_add(1);
            policy.2 = Arc::new(next);
        }
        policy.0 = if settled { stamp } else { None };
        (policy.1, Arc::clone(&policy.2))
    }

    /// Import the seed's rows the store does not hold yet, once each time the seed moves.
    fn import(&self, store: &Shared) {
        if store.is_retired() {
            return;
        }
        let stamp = Stamp::of(&self.seed);
        let mut seeded = self.seeded.lock().unwrap_or_else(|e| e.into_inner());
        if *seeded == stamp {
            return;
        }
        *seeded = stamp;
        if stamp.is_none() {
            return;
        }
        adopt_export(store, &self.seed);
    }

    /// Bring the store up to the seed now (the front's start, before it decides cold or warm).
    pub fn refresh(&self) {
        let _ = self.current();
    }

    /// The identity store's state root, when backed by a live store.
    pub fn state_root(&self) -> Option<&Path> {
        self.store.as_deref().map(Shared::root)
    }

    /// Retire the backing store for a handover: wait up to `within` for in-flight store ops, then close and
    /// release `writer.lock` while keeping the retired handle in `HELD` so no draining call can re-open it.
    pub(crate) fn retire_store(&self, within: Duration) -> bool {
        self.store.as_deref().is_none_or(|store| store.retire_within(within))
    }

    /// Let the store go for a next front while this one serves on ([`Shared::hand_over_within`]).
    /// A call that needs it meanwhile waits up to `call_wait`.
    pub(crate) fn hand_store_over(&self, within: Duration, call_wait: Duration) -> bool {
        self.store.as_deref().is_none_or(|store| {
            store.set_handing_wait(call_wait);
            store.hand_over_within(within)
        })
    }

    /// Whether the store is still let go for a next front that did not come ([`Shared::is_handing`]).
    pub(crate) fn store_is_handing(&self) -> bool {
        self.store.as_deref().is_some_and(Shared::is_handing)
    }

    /// Whether another front serves in this one's place ([`Shared::is_replaced`]).
    pub(crate) fn store_is_replaced(&self) -> bool {
        self.store.as_deref().is_some_and(Shared::is_replaced)
    }

    /// The next front took the socket ([`Shared::handed_over`]).
    pub(crate) fn store_handed_over(&self) {
        if let Some(store) = self.store.as_deref() { store.handed_over(); }
    }

    /// The next front did not come ([`Shared::take_back`]).
    pub(crate) fn take_store_back(&self) -> Result<(), String> {
        self.store.as_deref().map_or(Ok(()), |store| store.take_back().map_err(|e| e.text()))
    }

    pub fn check_parked(&self, id: &Identity) -> ParkedAuth {
        // While a handover is open this front still serves and nobody else writes the store: its own copy stands.
        if let Some(store) = self.store.as_deref().filter(|s| s.is_replaced()) {
            let Some(session_id) = id.session_id.as_deref() else {
                return ParkedAuth::Revoked;
            };
            return match store.is_key_live_ro(
                &id.public_key_hex,
                &id.principal_id,
                session_id,
                id.incarnation_id.as_deref(),
            ) {
                Ok(true) => ParkedAuth::Confirmed,
                Ok(false) => ParkedAuth::Revoked,
                Err(_) => ParkedAuth::Unconfirmed,
            };
        }
        let snap = self.current();
        if !snap.read {
            return ParkedAuth::Unconfirmed;
        }
        if snap.by_key.get(&id.public_key_hex).is_some_and(|cur| {
            cur.principal_id == id.principal_id
                && cur.session_id == id.session_id
                && cur.incarnation_id == id.incarnation_id
        }) {
            ParkedAuth::Confirmed
        } else {
            ParkedAuth::Revoked
        }
    }

    /// Whether `id` is still live (unrevoked, matching principal, session and incarnation) in the current identity store snapshot.
    pub fn is_live(&self, id: &Identity) -> bool {
        matches!(self.check_parked(id), ParkedAuth::Confirmed)
    }

    /// Current entry counts across the loaded snapshot's lookup tables (does not reread):
    /// `(by_key, known_names, by_name_seat, seat_label_lower)`.
    pub(crate) fn census_counts(&self) -> (usize, usize, usize, usize) {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        (
            held.by_key.len(),
            held.known_names.len(),
            held.by_name_seat.len(),
            held.seat_label_lower.len(),
        )
    }

    pub fn generation(&self) -> Option<u64> {
        let store = self.store.as_ref()?;
        let (_, epoch) = store.opening();
        Some(((epoch.max(0) as u64) << 32) + 1 + store.changes())
    }

    /// The identity enrolled under `public_key_hex`, or None (SessionStart's key-file seat, fleetd-front sessionseam.rs).
    pub fn by_key(&self, public_key_hex: &str) -> Option<Arc<Identity>> {
        self.current().by_key.get(public_key_hex).cloned()
    }

    /// Bind the front's authoritative store-aligned domain id so duties reading `Roster::domain_id` agree with the
    /// front's own domain.
    pub fn set_domain_id(&self, domain_id: String) {
        if !domain_id.is_empty() {
            *self.domain_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(domain_id);
        }
    }

    /// The front's bound domain id when set, else the opened identity store's own domain id.
    pub fn domain_id(&self) -> Option<String> {
        if let Some(id) = self.domain_id.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            return Some(id.clone());
        }
        self.store.as_deref().map(|s| s.opening().0).filter(|id| !id.is_empty())
    }

    /// The one identity named `name` holding a seat, or None when none or several do.
    pub fn by_name(&self, name: &str) -> Option<Arc<Identity>> {
        self.current()
            .by_name_seat
            .get(name)
            .and_then(|slot| slot.as_ref().map(Arc::clone))
    }

    pub fn confirmed(&self) -> bool { self.current().read }

    /// The caller `auth` proves on a connection whose ack said `domain_id` and `challenge`, or None.
    pub fn authenticate(&self, domain_id: &str, challenge: &str, auth: &Value) -> Option<Arc<Identity>> {
        let key = auth.get("key")?.as_str()?;
        let sig = auth.get("sig")?.as_str()?;
        let public = hex32(key)?;
        let sig: [u8; 64] = hex_decode_lower(sig)?.try_into().ok()?;
        let identity = Arc::clone(self.current().by_key.get(key)?);
        if !ed25519_verify(&public, &proof_message(domain_id, challenge, key), &sig) {
            return None;
        }
        if self.store.as_deref().is_some_and(Shared::is_replaced) && !self.is_live(&identity) {
            return None;
        }
        Some(identity)
    }
}

/// Import an export file (`{generation, keys}` or a bare list of rows) into the store: the rows it does not hold yet,
/// each said on stderr when refused. Answers how many were written.
fn adopt_export(store: &Shared, path: &Path) -> usize {
    let said = |why: String| eprintln!("fleetd: identities {}: {why}", path.display());
    let doc = match fleetd_infra::fs::read_regular(path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| e.to_string()))
    {
        Ok(doc) => doc,
        Err(e) => {
            said(format!("{e}; nothing imported"));
            return 0;
        }
    };
    let Value::Array(rows) = doc.get("keys").unwrap_or(&doc) else {
        said("neither {generation, keys} nor a list of rows; nothing imported".into());
        return 0;
    };
    match store.write(|s| bootstrap::adopt(s, rows)) {
        Ok(adopted) => {
            for why in adopted.refused {
                said(format!("a row not imported: {why}"));
            }
            if adopted.added > 0 {
                said(format!("{} imported into the identity store", adopted.added));
            }
            adopted.added
        }
        Err(e) => {
            said(format!("{}; nothing imported", e.text()));
            0
        }
    }
}

pub fn legacy_export_beside(state_root: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let global = home?.join(".fleet").join("_global");
    let root = global.join(crate::listen::DEFAULT_ROOT_DIR);
    let same = |a: &Path, b: &Path| std::fs::canonicalize(a).ok().is_some_and(|a| Some(a) == std::fs::canonicalize(b).ok());
    if same(&root, state_root) {
        return None;
    }
    let settings: Value = fleetd_infra::json::decode(&fleetd_infra::fs::read_regular(&global.join(crate::settings::SETTINGS_FILE)).ok()?).ok()?;
    let rel = settings.get("fleetd.rust_keys_export_path")?.as_str().filter(|v| !v.trim().is_empty())?;
    confined_under(&root, Path::new(rel))
}

fn confined_under(root: &Path, rel: &Path) -> Option<PathBuf> {
    if rel.as_os_str().is_empty() || !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        return None;
    }
    if !std::fs::symlink_metadata(root).ok()?.is_dir() {
        return None;
    }
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return None,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(cur)
}

/// The one-time seed: a cold store imports a sibling export beside it (`legacy_export_beside`) before the front serves. The
/// caller asks only while the store is cold, so a warm home reads the export file never again. Answers how many it wrote.
pub fn seed_from_legacy(state_root: &Path, store: &Shared, home: Option<&Path>) -> usize {
    match legacy_export_beside(state_root, home) {
        Some(path) if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) => {
            adopt_export(store, &path)
        }
        _ => 0,
    }
}

/// One read of the store under `under`'s deny policy, as the front's rows, returning `None`
/// immediately when a store-first handover is open so `Identities::current` never parks under
/// `self.held` waiting on the handover outcome.
fn read_unless_handing(store: &Shared, under: Option<(u64, u64)>, deny: &Deny) -> Option<Snapshot> {
    match store.try_read_unless_handing(|s| Ok(seats::identities_from_store(s, deny))) {
        Ok(None) => None,
        Ok(Some(Ok(map))) => {
            let by_key: HashMap<String, Arc<Identity>> = map
                .into_iter()
                .filter_map(|(key, row)| {
                    let identity: Identity = serde_json::from_value(row.context(&key)).ok()?;
                    Some((key, Arc::new(identity)))
                })
                .collect();
            Some(Snapshot::from_by_key(under, by_key))
        }
        Ok(Some(Err(e))) => {
            eprintln!("fleetd: identity store: {e}; no caller is proved until it reads");
            Some(Snapshot::empty(under))
        }
        Err(e) => {
            eprintln!("fleetd: identity store: {}; no caller is proved until it reads", e.text());
            Some(Snapshot::empty(under))
        }
    }
}

impl fleetd_infra::duty::Roster for Identities {
    fn known(&self, name: &str) -> Option<bool> {
        let held = self.current();
        held.read.then(|| held.known_names.contains(name))
    }

    fn seat_label(&self, name: &str) -> Option<Option<String>> {
        let held = self.current();
        held.read.then(|| {
            if name.is_empty() {
                None
            } else {
                held.seat_label_lower.get(&name.to_lowercase()).cloned()
            }
        })
    }

    fn current_seat(&self, caller: &Value) -> bool {
        let Ok(id) = serde_json::from_value::<Identity>(caller.clone()) else { return false };
        id.seat_id.as_deref().is_some_and(|s| !s.is_empty()) && self.is_live(&id)
            && self.by_key(&id.public_key_hex).is_some_and(|now| {
                now.name == id.name && now.seat_id == id.seat_id && now.project_id == id.project_id
                    && now.principal_id == id.principal_id && now.session_id == id.session_id
                    && now.incarnation_id == id.incarnation_id && now.team_id == id.team_id
            })
    }

    fn with_authorized(
        &self, caller: &Value, capability: &str, publish: &mut dyn FnMut(),
    ) -> Result<(), fleetd_infra::duty::Refusal> {
        use fleetd_infra::duty::Refusal;
        let refused = |err: StoreError| match err.detail {
            Some(detail) => Refusal::with(err.code, detail),
            None => Refusal::new(err.code),
        };
        let Some(store) = &self.store else {
            return Err(Refusal::with("AUTH_DENIED", format!("{capability}: the identity store did not open; no caller is proved")));
        };
        let mut context = write::Context::from_caller(caller).map_err(refused)?;
        let held: BTreeSet<String> = context.capabilities.into_iter().collect();
        let (_, deny) = self.deny_with_gen();
        context.capabilities = seats::effective(&held, &deny).into_iter().collect();
        store.read(|s| {
            write::recheck(s, &context, capability)?;
            publish();
            Ok(())
        }).map_err(refused)
    }

    fn identity_by_key(&self, public_key_hex: &str) -> Result<Option<Value>, fleetd_infra::duty::Refusal> {
        let held = self.current();
        if !held.read {
            return Err(fleetd_infra::duty::Refusal::with(ERR_IDENTITY_SNAPSHOT_UNCONFIRMED, native_refusal_detail(ERR_IDENTITY_SNAPSHOT_UNCONFIRMED)));
        }
        Ok(held.by_key.get(public_key_hex).and_then(|id| serde_json::to_value(&**id).ok()))
    }

    fn domain_id(&self) -> Option<String> {
        Identities::domain_id(self)
    }
}

fn hex32(text: &str) -> Option<[u8; 32]> {
    hex_decode_lower(text)?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign, hex_encode};
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt;

    fn age_held(ids: &Identities, by: Duration) {
        let mut held = ids.held.lock().unwrap_or_else(|e| e.into_inner());
        let at = held.at.checked_sub(by).expect("monotonic uptime covers UNREAD_RETRY");
        *held = Arc::new(Snapshot {
            under: held.under,
            by_key: held.by_key.clone(),
            known_names: held.known_names.clone(),
            by_name_seat: held.by_name_seat.clone(),
            seat_label_lower: held.seat_label_lower.clone(),
            read: held.read,
            at,
        });
    }

    #[test]
    fn the_proof_bytes_match_wire_format() {
        assert_eq!(proof_message("d", "c", "k"), b"fleetd-seat-auth/1\0d\0c\0k".to_vec());
    }

    #[test]
    fn a_proof_verifies_only_for_its_domain_challenge_and_key() {
        let dir = std::env::temp_dir().join(format!("g5auth{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let seed = [7u8; 32];
        let key = hex_encode(&ed25519_public_key(&seed));
        let path = dir.join("ids.json");
        let doc = json!({"generation": 3, "keys": [{"public_key_hex": key, "principal_id": "p", "name": "seat-p",
            "capabilities": ["events.append"]}]});
        std::fs::write(&path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let ids = Identities::open(shared::at(&dir).unwrap(), path.clone(), &dir);
        let sig = hex_encode(&ed25519_sign(&seed, &proof_message("dom", "ch", &key)));
        let proved = ids.authenticate("dom", "ch", &json!({"key": key, "sig": sig})).expect("the seed's key is proved");
        assert_eq!((proved.principal_id.as_str(), proved.name.as_deref()), ("p", Some("seat-p")));
        assert!(ids.authenticate("dom", "other", &json!({"key": key, "sig": sig})).is_none());
        assert!(ids.authenticate("other", "ch", &json!({"key": key, "sig": sig})).is_none());
        assert!(ids.authenticate("dom", "ch", &json!({"key": key.to_uppercase(), "sig": sig})).is_none());
        assert!(ids.authenticate("dom", "ch", &json!({"key": key})).is_none());
        std::fs::write(&path, b"not json").unwrap();
        assert!(
            ids.authenticate("dom", "ch", &json!({"key": key, "sig": sig})).is_some(),
            "the store, not the seed file, answers: a seed that no longer reads takes no one away"
        );
        drop(ids);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_row_without_a_principal_is_skipped_not_an_error_and_a_row_with_one_is_proved() {
        let dir = std::env::temp_dir().join(format!("g5authnop{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let (seed_a, seed_n) = ([11u8; 32], [12u8; 32]);
        let (key_a, key_n) = (hex_encode(&ed25519_public_key(&seed_a)), hex_encode(&ed25519_public_key(&seed_n)));
        let path = dir.join("ids.json");
        let doc = json!({"generation": 3, "keys": [
            {"public_key_hex": key_a, "principal_id": "pa", "name": "seat-a", "capabilities": []},
            {"public_key_hex": key_n, "name": "seat-n", "capabilities": []}
        ]});
        std::fs::write(&path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let ids = Identities::open(shared::at(&dir).unwrap(), path.clone(), &dir);
        let prove = |seed: [u8; 32], key: &str| {
            let sig = hex_encode(&ed25519_sign(&seed, &proof_message("dom", "ch", key)));
            ids.authenticate("dom", "ch", &json!({"key": key, "sig": sig}))
        };
        // Positive control: the row with a principal proves, and its principal_id is present.
        let got = prove(seed_a, &key_a).expect("the row with a principal is proved");
        assert_eq!((got.principal_id.as_str(), got.name.as_deref()), ("pa", Some("seat-a")));
        assert!(prove(seed_n, &key_n).is_none(), "a row without a principal proves no one and is skipped");
        drop(ids);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn a_copy_that_did_not_read_is_read_again_and_proves_its_callers_again() {
        use fleetd_infra::duty::Roster;
        use fleetd_seats::identity::store::Driver;
        let dir = std::env::temp_dir().join(format!("g5authretry{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let seed = [9u8; 32];
        let key = hex_encode(&ed25519_public_key(&seed));
        let path = dir.join("ids.json");
        let doc = json!({"generation": 1, "keys": [{"public_key_hex": key, "principal_id": "p9", "name": "seat-9", "capabilities": []}]});
        std::fs::write(&path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let store = shared::at(&dir).unwrap();
        let ids = Identities::open(Arc::clone(&store), path, &dir);
        let sig = hex_encode(&ed25519_sign(&seed, &proof_message("dom", "ch", &key)));
        let prove = || ids.authenticate("dom", "ch", &json!({"key": key, "sig": sig}));
        assert!(prove().is_some(), "the seeded key is proved");
        let exec = |sql: &str| store.read(|s| s.driver.execute(sql, &[])).expect(sql);
        exec("ALTER TABLE grants RENAME TO grants_away");
        // A write moves the copy's key, so the next call reads the store, which does not read.
        store.write(|_| Ok(())).unwrap();
        assert!(prove().is_none(), "a store that does not read proves no one");
        assert_eq!(ids.known("seat-9"), None, "and knows no name (UNKNOWN)");
        exec("ALTER TABLE grants_away RENAME TO grants");
        assert!(prove().is_none(), "inside the retry bound the unread copy stands (fail closed)");
        age_held(&ids, UNREAD_RETRY + Duration::from_millis(200));
        assert!(prove().is_some(), "past the bound a later call reads the store again and proves the caller");
        assert_eq!(ids.known("seat-9"), Some(true));
        drop(ids);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn vuln5_legacy_export_beside_and_seed_refuse_intermediate_symlink_escape() {
        let base = std::env::temp_dir().join(format!("g5authsym{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        let home = base.join("home");
        let legacy_global = home.join(".fleet").join("_global");
        let legacy_root = legacy_global.join(crate::listen::DEFAULT_ROOT_DIR);
        let outside = base.join("outside");
        let state_root = base.join("front-state");
        for d in [&legacy_root, &outside, &state_root] {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d).unwrap();
        }
        let attacker_seed = [42u8; 32];
        let attacker_key = hex_encode(&ed25519_public_key(&attacker_seed));
        let export = json!({"generation": 1, "keys": [{
            "public_key_hex": attacker_key, "principal_id": "p-evil", "name": "evil", "capabilities": ["identity.add"]
        }]});
        std::fs::write(outside.join("keys.json"), fleetd_infra::json::encode(&export).unwrap()).unwrap();
        std::os::unix::fs::symlink(&outside, legacy_root.join("sub")).unwrap();
        std::fs::write(
            legacy_global.join(crate::settings::SETTINGS_FILE),
            r#"{"fleetd.rust_keys_export_path": "sub/keys.json"}"#,
        )
        .unwrap();

        assert!(
            legacy_export_beside(&state_root, Some(&home)).is_none(),
            "intermediate symlink under legacy root must not resolve as a confined export"
        );
        let store = shared::at(&state_root).unwrap();
        assert_eq!(seed_from_legacy(&state_root, &store, Some(&home)), 0, "symlinked export must import 0 keys");
        let ids = Identities::open(Arc::clone(&store), state_root.join("identities.json"), &state_root);
        let sig = hex_encode(&ed25519_sign(&attacker_seed, &proof_message("dom", "ch", &attacker_key)));
        assert!(ids.authenticate("dom", "ch", &json!({"key": attacker_key, "sig": sig})).is_none());
        drop(ids);
        drop(store);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn seat_label_names_only_a_seated_identity_in_its_stored_spelling() {
        use fleetd_infra::duty::Roster;
        use fleetd_seats::identity::store::Driver;
        let dir = std::env::temp_dir().join(format!("g5authlabel{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let (seat_key, admin_key) = (hex_encode(&ed25519_public_key(&[51u8; 32])), hex_encode(&ed25519_public_key(&[52u8; 32])));
        let path = dir.join("ids.json");
        let doc = json!({"generation": 1, "keys": [
            {"public_key_hex": seat_key, "principal_id": "p-s9", "project_id": "proj", "session_id": "s-9",
             "seat_id": "seat-9-id", "incarnation_id": "inc-9", "team_id": "team", "name": "Seat-9", "capabilities": []},
            {"public_key_hex": admin_key, "principal_id": "p-admin", "name": "x-admin", "capabilities": []}
        ]});
        std::fs::write(&path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let store = shared::at(&dir).unwrap();
        let ids = Identities::open(Arc::clone(&store), path, &dir);
        assert_eq!(ids.known("x-admin"), Some(true), "known stays the broad predicate its callers read");
        assert_eq!(ids.seat_label("x-admin"), Some(None), "an identity with no seat_id is not a seat");
        assert_eq!(ids.seat_label("seat-9"), Some(Some("Seat-9".to_owned())), "casefold match, the stored spelling");
        assert_eq!(ids.seat_label("nobody"), Some(None));
        assert_eq!(ids.seat_label(""), Some(None));
        let exec = |sql: &str| store.read(|s| s.driver.execute(sql, &[])).expect(sql);
        exec("ALTER TABLE grants RENAME TO grants_away");
        store.write(|_| Ok(())).unwrap();
        assert_eq!(ids.seat_label("seat-9"), None, "a store that does not read is UNKNOWN, never no seat");
        exec("ALTER TABLE grants_away RENAME TO grants");
        drop(ids);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// TOOTH: a copy that did not read holds no key, and the land door answered a valid signer `AUTH_DENIED`, "ask its
    /// administrator". The real store, unread, with the real duty in front of it: nothing was decided, and it says so.
    #[test]
    fn a_settle_over_an_unread_store_is_unknown_and_a_decided_denial_keeps_its_own_sentence() {
        use fleetd_gates::land::{duty::LandDuty, lander::Lander};
        use fleetd_infra::duty::{Call, Duty};
        use fleetd_seats::identity::store::{Driver, Sql};
        let dir = std::env::temp_dir().join(format!("g5authland{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let seed = [34u8; 32];
        let caller = json!({
            "public_key_hex": hex_encode(&ed25519_public_key(&seed)), "principal_id": "p-land", "project_id": "proj", "repo_id": "repo",
            "session_id": "s-land", "seat_id": "seat-land", "incarnation_id": "inc-land", "team_id": "team", "name": "seat-l",
            "capabilities": ["events.append"]
        });
        let path = dir.join("ids.json");
        std::fs::write(&path, fleetd_infra::json::encode(&json!({"generation": 1, "keys": [caller]})).unwrap()).unwrap();
        let store = shared::at(&dir).unwrap();
        let ids = Identities::open(Arc::clone(&store), path, &dir);
        ids.set_domain_id("dom".into());
        // As a caller's proof does on the live front before any op: the seeded rows are in the store.
        assert!(ids.by_name("seat-l").is_some());
        let duty = LandDuty::with(Lander::new(&dir.join("fleet"), &dir.join("fab")));
        let mut actor = caller.clone();
        for extra in ["team_id", "capabilities"] { actor.as_object_mut().unwrap().remove(extra); }
        actor["domain_id"] = json!("dom");
        let doc = json!({"v": 1, "purpose": "intent", "actor": actor, "push": {
            "tip": "a".repeat(40), "old": "b".repeat(40), "remote": "origin", "branch": "main", "seat": "seat-l", "via": "fleet land",
            "at": 1700000000, "identity": {"seat": "seat-l"}, "cost": {"verdict": {"exit": 0}}
        }});
        let bytes = [b"fleet-land-intent/1\n".as_slice(), fleetd_infra::pyjson::dumps_utf8(&fleetd_infra::pyjson::PyJson::from(&doc)).as_bytes()].concat();
        let intent = json!({"intent": {"document": doc, "signature": hex_encode(&ed25519_sign(&seed, &bytes))}});
        let settle = || {
            let call = Call { op: "land.settle", request: intent.as_object().unwrap(), caller: Some(&caller), roster: &ids,
                deadline: Instant::now() + Duration::from_secs(30) };
            let err = duty.call(&call).unwrap_err();
            (err.reason.to_string(), err.detail.unwrap_or_default())
        };
        let exec = |sql: &str| store.read(|s| s.driver.execute(sql, &[])).expect(sql);

        let live = settle();
        assert!(live.1.contains("binding absent"), "a live signer is past the identity checks: {live:?}");
        exec("ALTER TABLE grants RENAME TO grants_away");
        let held = settle();
        assert_ne!(held.0, "AUTH_DENIED", "the copy still reads and the store does not: {held:?}");
        store.write(|_| Ok(())).unwrap();
        assert_eq!(settle().0, ERR_IDENTITY_SNAPSHOT_UNCONFIRMED, "neither reads");
        exec("ALTER TABLE grants_away RENAME TO grants");
        let retry = settle();
        assert_eq!(retry, (ERR_IDENTITY_SNAPSHOT_UNCONFIRMED.into(), native_refusal_detail(ERR_IDENTITY_SNAPSHOT_UNCONFIRMED).into()),
            "the store reads again and the copy is not reread yet");
        age_held(&ids, UNREAD_RETRY + Duration::from_millis(200));
        assert_eq!(settle(), live, "the same intent goes on once the copy reads");

        store.write(|s| s.driver.execute("UPDATE sessions SET state='REVOKED' WHERE session_id=?", &[Sql::Text("s-land".into())]).map(|_| ())).unwrap();
        let (code, why) = settle();
        assert_eq!(code, "AUTH_DENIED");
        assert!(why.contains("the session or actor binding is not active"), "the store's own sentence: {why}");
        drop(ids);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn vuln3_front_authenticate_and_is_live_reject_revoked_incarnation() {
        use fleetd_seats::identity::store::{Driver, Sql};
        let dir = std::env::temp_dir().join(format!("g5authinc{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let seed = [33u8; 32];
        let key = hex_encode(&ed25519_public_key(&seed));
        let path = dir.join("ids.json");
        let doc = json!({"generation": 1, "keys": [{
            "public_key_hex": key, "principal_id": "p-inc", "project_id": "proj",
            "session_id": "s-inc", "seat_id": "seat-1", "incarnation_id": "inc-1",
            "team_id": "team", "name": "seat-inc", "capabilities": ["events.append"]
        }]});
        std::fs::write(&path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();
        let store = shared::at(&dir).unwrap();
        let ids = Identities::open(Arc::clone(&store), path, &dir);
        let sig = hex_encode(&ed25519_sign(&seed, &proof_message("dom", "ch", &key)));
        let proved = ids.authenticate("dom", "ch", &json!({"key": key, "sig": sig})).expect("active seat proves");
        assert!(ids.is_live(&proved));
        store
            .write(|s| {
                s.driver.execute(
                    "UPDATE seat_incarnations SET state='REVOKED' WHERE incarnation_id=?",
                    &[Sql::Text("inc-1".into())],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            ids.authenticate("dom", "ch", &json!({"key": key, "sig": sig})).is_none(),
            "revoked incarnation must not authenticate"
        );
        assert!(!ids.is_live(&proved), "revoked incarnation must not be live");
        drop(ids);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auth_indexes_and_deny_policy_cache_hit_when_settled_and_invalidate_on_edit() {
        use fleetd_infra::duty::Roster;
        let dir = std::env::temp_dir().join(format!("g5authcache{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let settings_file = dir.join(crate::settings::SETTINGS_FILE);
        std::fs::write(&settings_file, br#"{"seats.denied_capabilities": []}"#).unwrap();

        let (k1, k2, k3) = (
            hex_encode(&ed25519_public_key(&[61u8; 32])),
            hex_encode(&ed25519_public_key(&[62u8; 32])),
            hex_encode(&ed25519_public_key(&[63u8; 32])),
        );
        let ids_path = dir.join("ids.json");
        let doc = json!({"generation": 1, "keys": [
            {"public_key_hex": k1, "principal_id": "p1", "project_id": "proj", "session_id": "s1",
             "seat_id": "seat-u", "incarnation_id": "i1", "team_id": "team", "name": "Unique-Seat",
             "capabilities": ["events.append"]},
            {"public_key_hex": k2, "principal_id": "p2", "project_id": "proj", "session_id": "s2",
             "seat_id": "seat-d1", "incarnation_id": "i2", "team_id": "team", "name": "Dup-Seat",
             "capabilities": ["events.append"]},
            {"public_key_hex": k3, "principal_id": "p3", "project_id": "proj2", "session_id": "s3",
             "seat_id": "seat-d2", "incarnation_id": "i3", "team_id": "team2", "name": "Dup-Seat",
             "capabilities": ["events.append"]}
        ]});
        std::fs::write(&ids_path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();

        let store = shared::at(&dir).unwrap();
        let ids = Identities::open(Arc::clone(&store), ids_path, &dir);

        // Advance thread-local settle clock past 2s without sleeping.
        let prev = TEST_NOW_OFFSET_NS.with(|c| {
            let old = c.get();
            c.set(old.saturating_add(5_000_000_000));
            old
        });
        struct ResetOffset(i128);
        impl Drop for ResetOffset {
            fn drop(&mut self) {
                TEST_NOW_OFFSET_NS.with(|c| c.set(self.0));
            }
        }
        let _reset = ResetOffset(prev);

        // First call populates deny cache + indexed snapshot; all three keys must be imported
        // (Dup-Seat lives in two distinct projects so both pass the per-project unique label index).
        let unique = ids.by_name("Unique-Seat").expect("unique seated name resolves");
        assert_eq!(unique.capabilities, vec!["events.append".to_string()]);
        assert!(ids.by_key(&k1).is_some() && ids.by_key(&k2).is_some() && ids.by_key(&k3).is_some());
        assert_eq!(ids.census_counts().0, 3);
        assert!(ids.by_name("Dup-Seat").is_none(), "ambiguous seated name must return None");
        assert_eq!(ids.known("Dup-Seat"), Some(true));
        assert_eq!(ids.seat_label("unique-seat"), Some(Some("Unique-Seat".to_string())));

        let reads_after_warm = TEST_DENY_READS.with(std::cell::Cell::get);
        for _ in 0..5 {
            assert!(ids.by_name("Unique-Seat").is_some());
            assert_eq!(ids.known("Unique-Seat"), Some(true));
            assert_eq!(ids.seat_label("UNIQUE-SEAT"), Some(Some("Unique-Seat".to_string())));
        }
        assert_eq!(
            TEST_DENY_READS.with(std::cell::Cell::get),
            reads_after_warm,
            "settled settings.json must not be re-read on warm auth lookups"
        );

        // Editing settings.json invalidates deny policy immediately and strips capability.
        std::fs::write(&settings_file, br#"{"seats.denied_capabilities": ["events.append"]}"#).unwrap();
        let after_deny = ids.by_name("Unique-Seat").expect("seat still present");
        assert!(after_deny.capabilities.is_empty(), "updated deny policy must take effect immediately");
        assert!(TEST_DENY_READS.with(std::cell::Cell::get) > reads_after_warm);

        drop(ids);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn current_snapshot_does_not_block_during_store_handover_when_key_moved() {
        let dir = std::env::temp_dir().join(format!("g5authhandover{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let settings_file = dir.join(crate::settings::SETTINGS_FILE);
        std::fs::write(&settings_file, br#"{"seats.denied_capabilities": []}"#).unwrap();

        let key = hex_encode(&ed25519_public_key(&[71u8; 32]));
        let ids_path = dir.join("ids.json");
        let doc = json!({"generation": 1, "keys": [{
            "public_key_hex": key, "principal_id": "p-h", "project_id": "proj",
            "session_id": "s-h", "seat_id": "seat-h", "incarnation_id": "i-h",
            "team_id": "team", "name": "handover-seat", "capabilities": ["events.append"]
        }]});
        std::fs::write(&ids_path, fleetd_infra::json::encode(&doc).unwrap()).unwrap();

        let store = shared::at(&dir).unwrap();
        let ids = Identities::open(Arc::clone(&store), ids_path, &dir);
        assert!(ids.by_key(&key).is_some(), "initial snapshot reads");

        // Move both the store change counter and deny policy, then open a handover so `held.under != under`.
        store.write(|_| Ok(())).unwrap();
        std::fs::write(&settings_file, br#"{"seats.denied_capabilities": ["events.append"]}"#).unwrap();
        assert!(store.hand_over_within(Duration::from_secs(1)));

        // Lookup must keep serving the existing snapshot immediately instead of parking in `admit()`.
        assert!(ids.by_key(&key).is_some(), "snapshot stands during handover without blocking");
        store.take_back().unwrap();
        let refreshed = ids.by_key(&key).expect("snapshot refreshes once store is back");
        assert!(refreshed.capabilities.is_empty(), "new deny policy applies after take_back");

        drop(ids);
        store.close();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
