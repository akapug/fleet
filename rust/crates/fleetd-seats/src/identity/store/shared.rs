//! The identity store a process shares: one opening per root, held for the process's life.
//!
//! An opening takes the root's writer lock (`writer.lock`, `LOCK_EX | LOCK_NB`, [`super::open`]), so a second opening
//! of the same root in the same process is `WRITER_LOCKED`, exactly as a second gen3 `Store` would be. gen3 has one
//! `Store` per resident and hands it to every handler (`fleetd/compose.py` `compose`: `store = Store(root)`, then
//! `seatauth.build(store)`, `seatauth.Identities(store)`, the chat rename's `rename_identity(store, ...)`). This is that
//! one store for gen5's front: the front's proof check, duty 2's `identity.*` handlers and the `seat rename` seam all
//! reach it through [`at`], which answers the opening already held for the root or makes it.
//!
//! Every write through [`Shared::write`] moves [`Shared::changes`], the count a reader of the identity map keys its
//! copy on (gen3: `store.on_identity_change = identities.reload`, `seatauth.py` `Identities.__init__`). Nothing writes
//! the store from outside this process: the writer lock fences every other.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, TryLockError, Weak};
use std::time::{Duration, Instant};

use super::code;
use super::model::Limits;
use super::open::{open_with_prewarm, prewarm as open_prewarm, Opened, Prewarm};
use super::sqlite::Sqlite;
use super::StoreError;

struct Gate {
    active: usize,
    closed: bool,
}

struct ActiveLease<'a>(&'a Shared);

impl Drop for ActiveLease<'_> {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// Admitted RAII lease spanning a multi-step identity mutation (such as `seat.rename` including
/// rollback, or `identity.revoke`'s retry loop). While held, [`Shared::retire_within`] waits for
/// this lease to drop before closing SQLite and releasing `writer.lock`, while all new un-leased
/// reads, writes, and [`Shared::hold`] calls refuse `STORE_CLOSED`. Ordinary reads and parked waits
/// never hold a `StoreLease`.
pub struct StoreLease(Arc<Shared>);

impl std::fmt::Debug for StoreLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("StoreLease").field(&self.0.root).finish()
    }
}

impl Drop for StoreLease {
    fn drop(&mut self) {
        self.0.leave();
    }
}

/// One root's opening, shared.
pub struct Shared {
    store: Mutex<Opened<Sqlite>>,
    gate: (Mutex<Gate>, Condvar),
    opening: (String, i64),
    this: Weak<Self>,
    changes: AtomicU64,
    proved: AtomicU64,
    would_deny: Mutex<BTreeMap<String, u64>>,
    refused: Mutex<BTreeMap<String, u64>>,
    limits: Limits,
    root: PathBuf,
}

/// The openings this process holds, by root. Weak: the last holder's drop closes the store and frees its lock.
fn held() -> &'static Mutex<HashMap<PathBuf, Weak<Shared>>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, Weak<Shared>>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The opening this process already holds for `root`, if it holds one. Never opens or creates a store.
pub fn held_at(root: &Path) -> Option<Arc<Shared>> {
    held().lock().unwrap_or_else(|e| e.into_inner()).get(root).and_then(Weak::upgrade)
}

/// Record one `seatauth.Gate` enforcement check on the store already open at `root` (never opens or creates a store).
/// `"off"` skips counting and returns `None`; `"report"` counts `proved`/`would_deny` and returns `None`;
/// `"on"` counts `proved`/`refused` and returns `why`.
pub fn record_gate_at(root: &Path, mode: &str, why: Option<&'static str>) -> Option<&'static str> {
    if mode == "off" { return None; }
    if let Some(shared) = held_at(root) {
        match why {
            None => { shared.proved.fetch_add(1, Ordering::Relaxed); }
            Some(reason) => { *(if mode == "on" { &shared.refused } else { &shared.would_deny }).lock().unwrap_or_else(|e| e.into_inner()).entry(reason.to_owned()).or_insert(0) += 1; }
        }
    }
    if mode == "on" { why } else { None }
}

/// Each project id with its repository id (`None` for a project with none).
pub type ProjectRepos = Vec<(String, Option<String>)>;

/// The store's projects and their repositories, read without taking `writer.lock`: through the opening this process
/// already holds when it holds one, else a read-only SQLite open (`mode=ro`). A successor front composing while its
/// predecessor still holds the writer reads the same rows instead of failing `WRITER_LOCKED` (12-14: batch 19's
/// estate scope opened the writer in compose and every handover rolled back). `Ok(None)` on a root with no store yet.
pub fn project_repos_ro(root: &Path) -> Result<Option<ProjectRepos>, StoreError> {
    if let Some(live) = held_at(root) {
        use super::Driver as _;
        let rows = live.read(|opened| {
            opened.driver.query_all(
                "SELECT p.project_id,r.repo_id FROM projects p LEFT JOIN repos r ON r.project_id=p.project_id",
                &[],
            )
        })?;
        return Ok(Some(
            rows.iter()
                .filter_map(|row| {
                    let project = row.first().and_then(super::Sql::as_text)?;
                    Some((project.to_owned(), row.get(1).and_then(super::Sql::as_text).map(str::to_owned)))
                })
                .collect(),
        ));
    }
    super::sqlite::project_repos_ro(root, &Limits::default())
}

/// Pre-warm the identity store at `root` via a read-only `validate_schema` before handover's `wait_gate` (never
/// taking `writer.lock`), keeping the idle read-only handle open so the replaced front's close does no checkpoint.
pub fn prewarm(root: &Path) -> Result<Option<Prewarm>, StoreError> {
    open_prewarm(root, &Limits::default())
}

/// The identity store at `root`: the opening this process already holds, or a new one (created on an empty root, as
/// gen3's `Store(root)` creates it).
pub fn at(root: &Path) -> Result<Arc<Shared>, StoreError> {
    let mut none = None;
    at_with_prewarm(root, &mut none)
}

/// As [`at`], holding `prewarm`'s read-only sentinel across `WRITER_LOCKED` retries and dropping it once
/// `writer.lock` is acquired so the full post-gate `validate_schema` runs against the warmed pages.
pub fn at_with_prewarm(root: &Path, prewarm: &mut Option<Prewarm>) -> Result<Arc<Shared>, StoreError> {
    let mut map = held().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(live) = map.get(root).and_then(Weak::upgrade) {
        return Ok(live);
    }
    let limits = Limits::default();
    let store = open_with_prewarm(root, Sqlite::new(limits), &limits, prewarm)?;
    let opening = (store.opening.domain_id.clone(), store.opening.writer_epoch);
    let shared = Arc::new_cyclic(|this| Shared {
        store: Mutex::new(store),
        gate: (Mutex::new(Gate { active: 0, closed: false }), Condvar::new()),
        opening,
        this: this.clone(),
        changes: AtomicU64::new(0),
        proved: AtomicU64::new(0),
        would_deny: Mutex::new(BTreeMap::new()),
        refused: Mutex::new(BTreeMap::new()),
        limits,
        root: root.to_path_buf(),
    });
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(root.to_path_buf(), Arc::downgrade(&shared));
    Ok(shared)
}

impl Shared {
    /// One admitted lease ends: the last one out wakes a waiting retire.
    fn leave(&self) {
        let (lock, cv) = &self.gate;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.active = g.active.saturating_sub(1);
        if g.active == 0 && g.closed {
            cv.notify_all();
        }
    }

    fn enter(&self) -> Result<ActiveLease<'_>, StoreError> {
        let mut g = self.gate.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed {
            return Err(StoreError::bare(code::STORE_CLOSED));
        }
        g.active += 1;
        Ok(ActiveLease(self))
    }

    fn owns(&self, lease: &StoreLease) -> bool {
        self.this.upgrade().is_some_and(|me| Arc::ptr_eq(&me, &lease.0))
    }

    /// Acquire an admitted [`StoreLease`] spanning a multi-step identity mutation. Refuses
    /// `STORE_CLOSED` once [`Self::retire_within`] or [`Self::close`] closes admission; while held,
    /// `retire_within` waits for this lease to drop before closing SQLite, and the holder runs
    /// reads/writes via [`Self::read_under`] and [`Self::write_under`].
    pub fn hold(&self) -> Result<StoreLease, StoreError> {
        let Some(shared) = self.this.upgrade() else {
            return Err(StoreError::bare(code::STORE_CLOSED));
        };
        let mut g = self.gate.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed {
            return Err(StoreError::bare(code::STORE_CLOSED));
        }
        g.active += 1;
        Ok(StoreLease(shared))
    }

    /// A read under an admitted [`StoreLease`]: verifies `lease` belongs to `self` and skips the
    /// `closed` admission check because the lease proves pre-retire admission and holds `active > 0`.
    pub fn read_under<T>(
        &self,
        lease: &StoreLease,
        body: impl FnOnce(&mut Opened<Sqlite>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        if !self.owns(lease) {
            return Err(StoreError::bare(code::STORE_CLOSED));
        }
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        body(&mut store)
    }

    /// A write under an admitted [`StoreLease`]: verifies `lease` belongs to `self` and skips the
    /// `closed` admission check so an admitted multi-step mutation (including rollback/retry writes)
    /// commits cleanly even after [`Self::retire_within`] stops new admissions.
    pub fn write_under<T>(
        &self,
        lease: &StoreLease,
        body: impl FnOnce(&mut Opened<Sqlite>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let owned = self.owns(lease);
        let out = self.read_under(lease, body);
        if owned {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
        out
    }

    /// A read of the store, alone on it for its length.
    pub fn read<T>(&self, body: impl FnOnce(&mut Opened<Sqlite>) -> Result<T, StoreError>) -> Result<T, StoreError> {
        let _lease = self.enter()?;
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        body(&mut store)
    }

    /// A write: as [`Shared::read`], and every reader of the identity map is told the store moved, whatever the body
    /// answered (a refused write wrote nothing, and a reread finds the same map).
    pub fn write<T>(&self, body: impl FnOnce(&mut Opened<Sqlite>) -> Result<T, StoreError>) -> Result<T, StoreError> {
        let _lease = self.enter()?;
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let out = body(&mut store);
        self.changes.fetch_add(1, Ordering::SeqCst);
        out
    }

    /// How many writes this process has made through the store: a reader's copy is current while this has not moved.
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    /// The store's domain id and this opening's writer epoch (`Store.domain_id`, `Store.epoch`).
    pub fn opening(&self) -> (String, i64) {
        self.opening.clone()
    }

    /// The store opening's page counts `(pages, free_pages, max_pages)`.
    pub fn opening_pages(&self) -> (i64, i64, i64) {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        (store.opening.pages, store.opening.free_pages, store.opening.max_pages)
    }

    /// Retire older replay-only receipts per `{namespace: keep}` (`Store.retire`, gen3 hotfix 4f60adbbaa69).
    pub fn retire(&self, keep: &serde_json::Value) -> Result<BTreeMap<String, usize>, StoreError> {
        let _lease = self.enter()?;
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        super::retire::retire(&mut store, keep, &self.limits)
    }

    /// The limits every write through this opening is bounded by.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The root this opening holds.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Close the engine, release the writer lock, and evict this opening from `HELD`, as a stop closes the store after
    /// the server's close (gen3 `Store.close`, storage.py:1195; fleetd/__main__.py "the store's close"). SQLite's last
    /// connection checkpoints its WAL into the database on close, so the next opening reads the database instead of
    /// recovering the WAL. Every later read or write through this opening refuses; a fresh `shared::at` opens cleanly
    /// even if another `Arc` to this closed handle is still held. Idempotent.
    pub fn close(&self) {
        {
            let mut g = self.gate.0.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
        }
        {
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            store.close();
        }
        let mut map = held().lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&self.root).is_some_and(|weak| Weak::ptr_eq(weak, &self.this)) {
            map.remove(&self.root);
        }
    }

    /// Stop admitting new un-leased reads/writes and [`Self::hold`] leases, wait up to `within` for
    /// all active ops and admitted [`StoreLease`] scopes (including rollback/retry writes) to finish,
    /// then close the engine (checkpointing WAL) and release `writer.lock` WITHOUT evicting this
    /// handle from `HELD`. Keeping the retired handle in `HELD` guarantees no draining call or lazy
    /// seam (`shared::at`) in an exiting front can re-acquire `writer.lock` after handover while the
    /// successor front takes ownership. Returns `true` when closed and unlocked (idempotent), or
    /// `false` if an admitted lease or store op stayed busy past `within`.
    pub fn retire_within(&self, within: Duration) -> bool {
        let (lock, cv) = &self.gate;
        let deadline = Instant::now() + within;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.closed = true;
        while g.active > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            g = cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(g);
        match self.store.try_lock() {
            Ok(mut store) => {
                store.close();
                true
            }
            Err(TryLockError::Poisoned(mut err)) => {
                err.get_mut().close();
                true
            }
            Err(TryLockError::WouldBlock) => false,
        }
    }

    /// Whether this opening has been retired or closed (no longer holds `writer.lock` or admits writes).
    pub fn is_retired(&self) -> bool {
        self.gate.0.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Check whether a key/principal/session/incarnation row is currently live via a read-only SQLite open
    /// (`mode=ro`, never acquiring `writer.lock`), used while draining after [`Self::retire_within`].
    pub fn is_key_live_ro(
        &self,
        public_key_hex: &str,
        principal_id: &str,
        session_id: &str,
        incarnation_id: Option<&str>,
    ) -> Result<bool, StoreError> {
        super::sqlite::key_is_live_ro(
            &self.root,
            &self.limits,
            public_key_hex,
            principal_id,
            session_id,
            incarnation_id,
        )
    }

    /// Process-local `seatauth.Gate` counters (`proved`, `would_deny`, `refused`) served by `identity.stats`.
    pub fn gate_stats(&self) -> (u64, BTreeMap<String, u64>, BTreeMap<String, u64>) {
        (self.proved.load(Ordering::Relaxed), self.would_deny.lock().unwrap_or_else(|e| e.into_inner()).clone(), self.refused.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::super::{code, model};
    use super::at;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("ident2-shared-{tag}-{}", model::new_id()));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            TempRoot(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn close_evicts_held_entry_and_releases_writer_lock_while_extra_arc_lives() {
        let root = TempRoot::new("close-reopen");
        let first = at(root.path()).expect("initial shared store opens");
        let extra = Arc::clone(&first);
        let first_epoch = first.opening().1;

        first.close();

        // The closed handle refuses every read with STORE_CLOSED.
        let closed_err = extra
            .read(|store| store.identities())
            .expect_err("a closed handle must refuse reads");
        assert_eq!(closed_err.code, code::STORE_CLOSED, "{closed_err:?}");

        // While `extra` is still alive, `shared::at` must not hand back the closed handle
        // or fail with WRITER_LOCKED; it must open a fresh live handle.
        let reopened = at(root.path()).expect("reopening after close while extra Arc lives must succeed");
        assert!(
            !Arc::ptr_eq(&reopened, &extra),
            "shared::at must not return the closed handle"
        );
        reopened
            .read(|store| store.identities())
            .expect("reopened store must read cleanly");
        assert!(
            reopened.opening().1 > first_epoch,
            "reopened store must bump writer_epoch ({} -> {})",
            first_epoch,
            reopened.opening().1
        );

        // Idempotent close on the stale handle must not evict the newer live handle.
        extra.close();
        let still_live = at(root.path()).expect("live handle remains held after stale close");
        assert!(
            Arc::ptr_eq(&still_live, &reopened),
            "closing a stale handle must not evict the newer opening"
        );
        still_live
            .read(|store| store.identities())
            .expect("live handle still reads after stale close");
    }

    #[test]
    fn retire_within_waits_for_inflight_releases_lock_and_blocks_in_process_reopen() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = TempRoot::new("retire-inflight");
        let first = at(root.path()).expect("initial shared store opens");
        let first_epoch = first.opening().1;
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let reader = Arc::clone(&first);
        let worker = std::thread::spawn(move || {
            reader.read(|store| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
                store.identities()
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).expect("worker entered read");

        // Wedged past `within`: returns false promptly without deadlocking, and new reads refuse STORE_CLOSED.
        assert!(!first.retire_within(Duration::from_millis(25)));
        let refused = first.read(|s| s.identities()).expect_err("retired store must refuse new reads");
        assert_eq!(refused.code, code::STORE_CLOSED);
        assert_eq!(first.changes(), 0, "closed write must not move changes counter");
        let refused_w = first.write(|_| Ok(())).expect_err("retired store must refuse writes");
        assert_eq!(refused_w.code, code::STORE_CLOSED);
        assert_eq!(first.changes(), 0, "refused closed write must not bump changes");

        // Once the in-flight op finishes, retire_within closes and releases writer.lock.
        let _ = release_tx.send(());
        worker.join().unwrap().expect("in-flight read completed cleanly");
        assert!(first.retire_within(Duration::from_secs(1)));

        // Same process calling `shared::at` gets the retired handle (STORE_CLOSED), never re-acquiring writer.lock.
        let same = at(root.path()).expect("retired handle remains in HELD");
        assert!(Arc::ptr_eq(&same, &first));
        assert_eq!(same.read(|s| s.identities()).unwrap_err().code, code::STORE_CLOSED);

        // Another opener (simulating the successor front process) acquires writer.lock immediately.
        let limits = super::Limits::default();
        let mut successor = crate::identity::store::open(root.path(), super::Sqlite::new(limits), &limits)
            .expect("successor opens writer.lock immediately after retire");
        assert!(successor.opening.writer_epoch > first_epoch);
        successor.identities().expect("successor reads cleanly");
        successor.close();
        // Clean up HELD entry so no stale Weak lingers.
        first.close();
    }

    #[test]
    fn retire_within_waits_for_held_lease_blocks_unleased_ops_and_rejects_foreign_lease() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = TempRoot::new("retire-lease-drain");
        let other_root = TempRoot::new("retire-lease-foreign");
        let first = at(root.path()).expect("initial shared store opens");
        let foreign = at(other_root.path()).expect("foreign shared store opens");
        let first_epoch = first.opening().1;

        // Admit a multi-step lease and complete its first write.
        let lease = first.hold().expect("lease admitted before retire");
        let foreign_lease = foreign.hold().expect("foreign lease admitted");
        first.write_under(&lease, |_| Ok(())).expect("step 1 write succeeds");
        assert_eq!(first.changes(), 1);

        // Foreign lease belonging to another Shared is always refused.
        assert_eq!(
            first.read_under(&foreign_lease, |s| s.identities()).unwrap_err().code,
            code::STORE_CLOSED
        );
        assert_eq!(
            first.write_under(&foreign_lease, |_| Ok(())).unwrap_err().code,
            code::STORE_CLOSED
        );

        // If `within` expires while the lease is still held, `retire_within` returns false while
        // closing new un-leased admissions (`read`, `write`, `hold`), yet keeping SQLite open for
        // the admitted lease's `read_under` and `write_under` compensation writes.
        assert!(!first.retire_within(Duration::from_millis(25)));
        assert!(first.is_retired(), "admission closed once retire_within starts");
        assert_eq!(first.hold().expect_err("new lease must be refused").code, code::STORE_CLOSED);
        assert_eq!(first.read(|s| s.identities()).unwrap_err().code, code::STORE_CLOSED);
        assert_eq!(first.write(|_| Ok(())).unwrap_err().code, code::STORE_CLOSED);
        assert_eq!(first.changes(), 1, "refused un-leased write must not bump changes");

        first
            .read_under(&lease, |s| s.identities())
            .expect("admitted lease can still read during retire drain");
        first
            .write_under(&lease, |_| Ok(()))
            .expect("admitted lease can still execute rollback write");
        assert_eq!(first.changes(), 2);

        // Concurrent `retire_within` blocks until `lease` drops, then closes and unlocks SQLite.
        let (started_tx, started_rx) = mpsc::channel();
        let retiring = Arc::clone(&first);
        let waiter = std::thread::spawn(move || {
            let _ = started_tx.send(());
            retiring.retire_within(Duration::from_secs(2))
        });
        started_rx.recv_timeout(Duration::from_secs(2)).expect("retire thread started");
        std::thread::sleep(Duration::from_millis(30));

        first
            .write_under(&lease, |_| Ok(()))
            .expect("final compensation write commits before lease drops");
        assert_eq!(first.changes(), 3);
        drop(lease);

        assert!(waiter.join().unwrap(), "retire_within completes once lease drops");
        assert_eq!(first.hold().unwrap_err().code, code::STORE_CLOSED);
        assert_eq!(first.write(|_| Ok(())).unwrap_err().code, code::STORE_CLOSED);

        // Successor opens SQLite and acquires writer.lock immediately.
        let limits = super::Limits::default();
        let mut successor = crate::identity::store::open(root.path(), super::Sqlite::new(limits), &limits)
            .expect("successor acquires writer.lock immediately after lease-drained retire");
        assert!(successor.opening.writer_epoch > first_epoch);
        successor.close();
        drop(foreign_lease);
        foreign.close();
        first.close();
    }
}
