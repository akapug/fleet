//! Duty 9's half of `fleet seat rename` (`fleetd/chatread/parts/joinrename.py` `rename`, and its call into
//! `fleetd/seatauth.py` `rename_identity`), bound to duty 2's composing verb through
//! `fleetd_seats::record::seams::ChatIdentityRename`.
//!
//! GEN3'S CHAT RENAME IS TWO WRITES UNDER THE SEAT'S OWN IDENTITY: the chat projections (`roster.json`'s row and
//! `renames.jsonl`'s alias, `.dm-redirect`, the keyed files), which are [`roster::rename`] here, and the enrolled
//! label in the identity store (`identity.rename`, [`fleetd_seats::identity::store::rename`]). The composing verb
//! calls this seam once for the whole chat step; the seam sequences them in gen3's order — relabel the store first,
//! so the chat projections are journaled under the NEW label the store already answers (joinrename.py:157-179) —
//! and its reverse undoes both.
//!
//! WHY BOTH HERE AND NOT ONE IN A DUTY THAT DOES NOT OWN BOTH: `roster.json` is duty 9's (this crate), the identity
//! store is duty 2's (`fleetd-seats`). The seam lives in the crate that already depends on `fleetd-seats`
//! (`fleetd-chat` depends on it), so no dependency edge is invented and no second writer grows.
//!
//! THE IDENTITY ROW IS THE CALLER'S OWN. gen3 runs `rename_identity` as the SEAT (the context its key holds in the
//! store), never as the asking seat (`rename.py:160-178`): the relabel is authorized by the identity's own
//! `identity.rename` grant, and the store's authorizer checks the session, incarnation, key binding and grant.
//! [`StoreIdentity`] builds that context from the enrolled row the store reads for the key.

use std::sync::Arc;

use fleetd_seats::identity::store::rename::{enrolled, rename as rename_identity, EnrolledRow};
use fleetd_seats::identity::store::{self, Context, Limits, Sql};
use fleetd_seats::record::seams::ChatIdentityRename;
use fleetd_seats::record::RosterView;
use fleetd_seats::Error;

use crate::nativejoin::{roster_write, RosterAuthority};
use crate::roster;
use crate::store::ChatStore;

/// Where the identity store lives for a chat front: the store's root is the private 0700 dir holding
/// `state.sqlite3`, set by `fleetd.identity_store` under the global dir (`fleetd/defaults.d/identity.json`), else
/// `<global>/.state/identity` — gen3 `Home`'s store dir (`storage.py` `Store.__init__`).
pub fn store_root(global_dir: &std::path::Path) -> std::path::PathBuf {
    global_dir.join(".state").join("identity")
}

/// Duty 9's chat rename seam over one chat store and one identity-store root.
///
/// `label` is the seat's own name as the front proved it for THIS call (`ctx.name`): gen3 renames as the seat whose
/// key the store holds, and the enrolled row's own label is what the context carries (`rename.py:160`).
pub struct ChatRename {
    /// The chat store (`<state>/chat`, where `roster.json`, `renames.jsonl` and `keys/` live).
    pub chat: ChatStore,
    /// The identity store's root (the private dir holding `state.sqlite3`), or `None` when this front has no store.
    pub store_root: Option<std::path::PathBuf>,
    /// The limits the store opens and writes under.
    pub limits: Limits,
}

fn unreadable(err: impl std::fmt::Display) -> Error { Error::unreadable(err.to_string()) }
fn refused(err: impl std::fmt::Display) -> Error { Error::refused(err.to_string()) }

impl ChatRename {
    pub fn new(chat: ChatStore, store_root: Option<std::path::PathBuf>) -> Self {
        Self { chat, store_root, limits: Limits::default() }
    }

    fn enrolled_rows(&self) -> Result<Vec<EnrolledRow>, Error> {
        let Some(root) = self.store_root.as_deref() else { return Ok(Vec::new()) };
        Ok(enrolled(root, &self.limits).map_err(unreadable)?.map(|(_domain, rows)| rows).unwrap_or_default())
    }

    /// Relabel the enrolled identity in the store, as the identity's own context.
    ///
    /// gen3's context is the enrolled row's own (`seatauth.rename_identity`'s `context`): its principal, project,
    /// session and seat, and the `identity.rename` grant its role carries. A store that will not open is `Err`: an
    /// unreadable store is UNKNOWN, never "nothing to rename". When `lease` is provided, both the lookup read and
    /// relabel write run under that admitted [`store::shared::StoreLease`] so rollback still commits during handover.
    fn relabel_by_key(&self, lease: Option<&store::shared::StoreLease>, public_key_hex: &str, new: &str, key: &str) -> Result<(), Error> {
        let Some(root) = self.store_root.as_deref() else {
            return Err(Error::refused("this front has no identity store to relabel the enrolled identity in"));
        };
        // The opening this process holds for the root (the front's), never a second one: that is WRITER_LOCKED.
        let shared = store::shared::at(root).map_err(unreadable)?;
        let rows = match lease {
            Some(lease) => shared.read_under(lease, |s| s.identities()),
            None => shared.read(|s| s.identities()),
        }
        .map_err(unreadable)?;
        let identity = rows
            .into_iter()
            .find(|r| r.first().and_then(Sql::as_text).is_some_and(|k| k.eq_ignore_ascii_case(public_key_hex)))
            .ok_or_else(|| Error::refused(format!("no identity is enrolled under the key {public_key_hex} the plan read")))?;
        let text = |i: usize| identity.get(i).and_then(Sql::as_text).map(str::to_owned);
        // identities() columns (`open.rs` `identities`): key(0), label(1), project(2), repo(3), principal(4),
        // session(5), seat(6).
        let context = Context {
            principal_id: text(4).unwrap_or_default(),
            project_id: text(2).unwrap_or_default(),
            repo_id: text(3),
            session_id: text(5).unwrap_or_default(),
            capabilities: vec!["identity.rename".to_owned()],
            seat_id: text(6),
            incarnation_id: None,
            team_id: None,
            name: text(1),
            public_key_hex: text(0),
        };
        let wrote = match lease {
            Some(lease) => shared.write_under(lease, |s| rename_identity(s, &context, new, key, &self.limits)),
            None => shared.write(|s| rename_identity(s, &context, new, key, &self.limits)),
        };
        wrote.map(|_| ()).map_err(refused)
    }

    fn rename_identity_inner(&self, lease: Option<&store::shared::StoreLease>, public_key_hex: &str, old: &str, new: &str, key: &str) -> Result<(), Error> {
        // Protect both the identity relabel and the chat projection with the same lease. The composed
        // plan already resolved the enrolled key; the lease resolves its session from the locked roster.
        let proof = RosterAuthority::Key { public_key: public_key_hex, session: None };
        let write = roster_write(&self.chat, old.trim(), proof, None).map_err(refused)?;
        roster::rename_key(&self.chat, &write, old, new).map_err(refused)?;
        // 1. The store's label, for the row the PLAN read (`fleetd/seats/rename.py:246-249` hands gen3's
        //    `join.rename` the identity dict the plan already found). The key is never re-resolved from a file here:
        //    gen3's chat rename acts on the row it was given, and a second lookup through this crate's own key
        //    directory would relabel a different identity than the one the plan authorized — or, when that directory
        //    is not `seats.key_dir`, none at all, while still reporting the rename done.
        if self.store_root.is_some() {
            self.relabel_by_key(lease, public_key_hex, new, key)?;
        }
        // 2. The chat projections: roster row, alias, `.dm-redirect` (joinrename.py:157-260). gen3's chat half moves NO
        //    key file: a seat's key lives in `seats.key_dir` and is linked under the new name by the composing verb's
        //    `_key` step (`fleetd/seats/rename.py:301-311`), never by chat.
        roster::rename_held(&self.chat, old, new, write).map_err(refused)?;
        Ok(())
    }
}

impl ChatIdentityRename for ChatRename {
    fn rename_identity(&self, public_key_hex: &str, old: &str, new: &str, key: &str) -> Result<(), Error> {
        self.rename_identity_inner(None, public_key_hex, old, new, key)
    }

    fn rename_identity_under(&self, lease: &store::shared::StoreLease, public_key_hex: &str, old: &str, new: &str, key: &str) -> Result<(), Error> {
        self.rename_identity_inner(Some(lease), public_key_hex, old, new, key)
    }

    fn enrolled(&self, public_key_hex: &str) -> Result<Option<(String, String)>, Error> {
        // A front with no mounted store has no enrolled identity to answer for: `None` (a store-less verb process,
        // not `Err` — the rename's chat half would be a store that is not there, which is gen3's `chat_join is None`).
        Ok(self
            .enrolled_rows()?
            .into_iter()
            .find(|r| r.public_key_hex.eq_ignore_ascii_case(public_key_hex))
            .map(|r| (r.label, r.project_id)))
    }

    fn others(&self) -> Result<Vec<(String, String, String)>, Error> {
        Ok(self.enrolled_rows()?.into_iter().map(|r| (r.public_key_hex, r.project_id, r.label)).collect())
    }

    fn roster(&self) -> Result<RosterView, Error> {
        let rows = roster::load_roster_doc(&self.chat);
        let now = crate::readop::now_epoch();
        let aliases = rows
            .iter()
            .filter_map(|(name, row)| row.as_object().map(|obj| (name, obj)))
            .flat_map(|(name, obj)| {
                roster::rename_aliases(Some(obj), now).into_iter().map(move |(alias, _)| (alias, name.clone()))
            })
            .collect();
        Ok(RosterView { live: rows.into_iter().map(|(k, _)| k).collect(), aliases })
    }

    fn hold_identity_store(&self) -> Result<Option<store::shared::StoreLease>, Error> {
        let Some(root) = self.store_root.as_deref() else { return Ok(None) };
        store::shared::at(root).map_err(unreadable)?.hold().map(Some).map_err(refused)
    }
}

/// An `Arc` of [`ChatRename`] for the front to hand the seats duty (`RenameSeams::chat`).
pub fn seam(chat: ChatStore, store_root: Option<std::path::PathBuf>) -> Arc<dyn ChatIdentityRename + Send + Sync> {
    Arc::new(ChatRename::new(chat, store_root))
}
