//! WHY BOTH HERE AND NOT ONE IN A DUTY THAT DOES NOT OWN BOTH: `roster.json` is duty 9's (this crate), the identity
//! store is duty 2's (`fleetd-seats`). The seam lives in the crate that already depends on `fleetd-seats`
//! (`fleetd-chat` depends on it), so no dependency edge is invented and no second writer grows.

use std::sync::Arc;

use fleetd_seats::identity::store::rename::{enrolled, rename as rename_identity, EnrolledRow, VERB as RELABEL};
use fleetd_seats::identity::store::{self, Context, Limits, Sql};
use fleetd_seats::rename::Held;
use fleetd_seats::record::seams::ChatIdentityRename;
use fleetd_seats::record::RosterView;
use fleetd_seats::Error;

use crate::nativejoin::{roster_write, RosterAuthority};
use crate::roster;
use crate::store::ChatStore;

pub fn store_root(global_dir: &std::path::Path) -> std::path::PathBuf {
    global_dir.join(".state").join("identity")
}

/// Duty 9's chat rename seam over one chat store and one identity-store root.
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

/// Whether an `identities()` row is the one `public_key_hex` proves.
fn proves(row: &[Sql], public_key_hex: &str) -> bool {
    row.first().and_then(Sql::as_text).is_some_and(|k| k.eq_ignore_ascii_case(public_key_hex))
}

/// The enrolled row's own context (`seatauth.rename_identity`'s `context`): its principal, project, session and seat,
/// and the `identity.rename` grant its role carries. The relabel acts as it, and the dry run asks the store as it.
fn own_context(identity: &[Sql]) -> Context {
    let text = |i: usize| identity.get(i).and_then(Sql::as_text).map(str::to_owned);
    // identities() columns (`open.rs` `identities`): key(0), label(1), project(2), repo(3), principal(4),
    // session(5), seat(6).
    Context {
        principal_id: text(4).unwrap_or_default(),
        project_id: text(2).unwrap_or_default(),
        repo_id: text(3),
        session_id: text(5).unwrap_or_default(),
        capabilities: vec![RELABEL.to_owned()],
        seat_id: text(6),
        incarnation_id: None,
        team_id: None,
        name: text(1),
        public_key_hex: text(0),
    }
}

impl ChatRename {
    pub fn new(chat: ChatStore, store_root: Option<std::path::PathBuf>) -> Self {
        Self { chat, store_root, limits: Limits::default() }
    }

    fn enrolled_rows(&self) -> Result<Vec<EnrolledRow>, Error> {
        let Some(root) = self.store_root.as_deref() else { return Ok(Vec::new()) };
        Ok(enrolled(root, &self.limits).map_err(unreadable)?.map(|(_domain, rows)| rows).unwrap_or_default())
    }

    /// Relabel the enrolled identity in the store, as the identity's own context.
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
            .find(|r| proves(r, public_key_hex))
            .ok_or_else(|| Error::refused(format!("no identity is enrolled under the key {public_key_hex} the plan read")))?;
        let context = own_context(&identity);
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
        let old_key = roster::prepare_rename(&self.chat, &write, old, new).map_err(refused)?;
        if self.store_root.is_some() {
            self.relabel_by_key(lease, public_key_hex, new, key)?;
        }
        roster::finish_rename(&self.chat, old, new, write, old_key).map_err(refused)?;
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

    fn undo_rename(&self, lease: Option<&store::shared::StoreLease>, public_key_hex: &str, old: &str, new: &str, key: &str) -> Result<(), Error> {
        self.rename_identity_inner(lease, public_key_hex, new, old, &format!("{key}-back"))?;
        let (from, to) = (crate::store::dm_room(new.trim()), crate::store::dm_room(old.trim()));
        if self.chat.read_dm_redirect(&from).map_err(unreadable)?.as_deref() == Some(crate::store::slug(&to).as_str()) {
            self.chat.remove_dm_redirect(&from).map_err(unreadable)?;
        }
        Ok(())
    }

    fn enrolled(&self, public_key_hex: &str) -> Result<Option<(String, String)>, Error> {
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

    /// The store's own `identity.rename` authorize (`write::recheck`, which writes nothing) for the context the relabel acts
    /// as: AUTH_DENIED is NOT held, any other failure is UNKNOWN.
    fn relabel_authority(&self, public_key_hex: &str) -> Held {
        let Some(root) = self.store_root.as_deref() else {
            return Held::Unknown("this front has no identity store to ask".to_owned());
        };
        let shared = match store::shared::at(root) {
            Ok(shared) => shared,
            Err(err) => return Held::Unknown(format!("the identity store does not open ({err})")),
        };
        let asked = shared.read(|s| {
            let rows = s.identities()?;
            Ok(rows.iter().find(|r| proves(r, public_key_hex)).map(|identity| own_context(identity)).map(|context| store::write::recheck(s, &context, RELABEL)))
        });
        match asked {
            Ok(Some(Ok(()))) => Held::Yes,
            Ok(Some(Err(err))) if err.code == store::code::AUTH_DENIED => Held::No(err.to_string()),
            Ok(Some(Err(err))) | Err(err) => Held::Unknown(format!("the identity store did not answer ({err})")),
            Ok(None) => Held::Unknown(format!("no identity is enrolled under the key {public_key_hex}")),
        }
    }

    fn renew_key(&self, seat: &str, old: &str, new: &str) -> Result<(), Error> {
        fn swap(value: &mut serde_json::Value, old: &str, new: &str) {
            match value {
                serde_json::Value::Object(row) => for (key, value) in row.iter_mut() {
                    if key == "public_key_hex" && value.as_str() == Some(old) { *value = new.into(); } else { swap(value, old, new); }
                },
                serde_json::Value::Array(rows) => rows.iter_mut().for_each(|value| swap(value, old, new)),
                _ => {}
            }
        }
        let mut write = roster_write(&self.chat, seat, RosterAuthority::Local, None).map_err(refused)?;
        let was = write.rows.clone();
        for name in roster::canonical_keys(seat, &was) {
            if let Some(row) = write.rows.get_mut(&name) { swap(row, old, new); }
        }
        if write.rows != was { roster::publish(&self.chat, &write.rows).map_err(refused)?; }
        Ok(())
    }

    fn whoami(&self, socket: &std::path::Path, key: &std::path::Path) -> Result<serde_json::Value, Error> {
        crate::outbox::call(&socket.to_string_lossy(), key, &serde_json::json!({"op": "session.whoami"}), std::time::Duration::from_secs(20)).map_err(unreadable)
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
