//! The one `seat rename` seam that crosses a crate boundary: duty 9's chat rename (`fleetd_chat::rename_seam`).
//!
//! `fleetd-chat` depends on `fleetd-seats` (`Cargo.toml`), so seats cannot name chat's store, and chat must not own
//! the composing verb's record half. The front depends on both, so the binding lives here: `duties_at` hands it to
//! `SeatsDuty::with_rename_seams` after both duties exist, which is what that docstring asks for. Duty 2's own two
//! seams (the pane retitle and the naming canon) are `fleetd_seats::record::seams`, bound by the front too but
//! defined by the duty that owns the host and the record.
//!
//! ONE LIVE CONSEQUENCE, said rather than silent: the identity store bound here is the one gen3 itself writes, not a
//! fresh one beside the Rust front's routed state root (see [`identity_store_root`]). Binding the routed root instead
//! would make `store::open` CREATE an empty `state.sqlite3` there and relabel nobody, while the record, lineage and
//! key moved — a partial rename that reports success. On today's host the two roots differ: `fleetd-front/rust-front/`
//! holds only the after-spool and custody file, and the enrolled labels are in `<global>/fleetd-front`.
//!
//! THE CHAT STORE'S GLOBALS ARE DUTY 9'S, NOT THE IDENTITY ROOT'S. `ChatStore::new(chat_dir, state_root)` is the same
//! construction `ChatDuty::new(chat_dir, state_root)` uses (`lib.rs`), so the seam reads and moves exactly the roster,
//! `renames.jsonl` and keyed files duty 9 serves. Its `keys_dir()` is `<state root>/keys`, which gen3 never uses for a
//! seat's key (that is `seats.key_dir`, `<global>/keys`, moved by the composing verb's key step). Handing the identity
//! root here instead would alias `<global>/fleetd-front/keys` — on today's host a symlink to `<global>/keys` — and the
//! chat half's key move would then take the seat's own key file before the key step could link it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fleetd_seats::record::seams::ChatIdentityRename;
use fleetd_seats::rename::RenameSeams;

use crate::listen::DEFAULT_ROOT_DIR;

/// Where the identity store a front's `seat rename` must relabel in lives, from the two roots the front has. `None`
/// when neither candidate already holds a store — never a path that would be created by opening it.
///
/// gen3 opens its store AT its state root (`storage.py` `Store.__init__`: `<state root>/state.sqlite3`) and its seat
/// records are `<state root>/seats` (`fleetd/seats/__init__.py` `Home.records`): store and records are one root. A
/// gen5 front's routed root is the same directory (`<global>/fleetd-front`), but the RUST front's `--state-root` is
/// `fleetd-front/rust-front` (its spool and custody file only), while the engine still serving the enrolled labels
/// keeps `fleetd-front` itself.
///
/// ONLY A ROOT THAT ALREADY HOLDS `state.sqlite3` IS RETURNED, and that is load-bearing: `store::open` calls
/// `preflight`, which `create_dir_all`s the root and CREATES an empty `state.sqlite3`, while
/// `identity::store::rename::enrolled` returns `Ok(None)` only when the path does not exist. Returning a root that
/// exists but holds no store (the routed `rust-front/` is exactly that: it holds `.state/`, the after-spool and the
/// custody file) would therefore let a *preview* create an empty store, read "nobody is enrolled", and poison every
/// later call through the first branch below. A front with no store anywhere answers `None`, and the plan refuses a
/// keyed seat exactly as gen3's `chat_join is None` does (`fleetd/seats/rename.py:161-167`).
pub fn identity_store_root(global: &Path, state_root: &Path) -> Option<PathBuf> {
    if state_root.join("state.sqlite3").is_file() {
        return Some(state_root.to_path_buf());
    }
    let engine = global.join(DEFAULT_ROOT_DIR);
    if engine.join("state.sqlite3").is_file() && engine.join("seats").is_dir() {
        return Some(engine);
    }
    None
}

/// Duty 9's chat rename over this front's chat store, relabelling in the store gen3 itself writes.
///
/// The chat store is built EXACTLY as duty 9 builds it — `ChatStore::new(chat_dir, state_root)`
/// (`ChatDuty::new(chat_dir, state_root)`, `lib.rs`) — so the roster, `renames.jsonl` and keyed files this seam reads
/// and moves are the ones duty 9 serves. Its `keys_dir()` is `<state root>/keys`, which is where gen3's own chat home
/// points (`_home.bind(chat_dir, state_root)`; `chatread/sig.py` `_key_dir`), and NOT `seats.key_dir`'s
/// `<global>/keys`: the seat's own key file is the composing verb's key step (`fleetd/seats/rename.py:301-311`), never
/// chat's. The identity store root travels separately, in `store_root`.
///
/// `None` when no identity store exists anywhere: the seam is then left UNBOUND, so a keyed seat's rename refuses at
/// plan time with gen3's own "holds no identity store" wording instead of moving the record, lineage and key while
/// leaving the enrolled label behind.
pub fn chat(global: &Path, state_root: &Path, chat_dir: &Path) -> Option<Arc<dyn ChatIdentityRename + Send + Sync>> {
    let store_root = identity_store_root(global, state_root)?;
    Some(fleetd_chat::rename_seam::seam(
        fleetd_chat::ChatStore::new(chat_dir, state_root).with_settings_root(global),
        Some(store_root),
    ))
}

/// Every seam `seat rename` composes across duties, for `SeatsDuty::with_rename_seams`.
///
/// The pane seam is the duty's own (`record::seams::HostRetitle` over the configured host); the canon is left unbound
/// because gen3's present answer refuses no name (`rename.py` `_canon_refusal` returns None at pin `b32d936506ad`) and
/// the canon is `lane/seat-naming-canon-1203`'s to land — binding it here would make a rename gen3 allows start
/// refusing. A tree that lands that lane binds its impl of `record::seams::CanonCheck` in this slot.
pub fn production(global: &Path, state_root: &Path, chat_dir: &Path) -> RenameSeams {
    RenameSeams {
        chat: chat(global, state_root, chat_dir),
        pane: Some(Arc::new(fleetd_seats::record::seams::HostRetitle {
            global_dir: global.to_path_buf(),
            state_root: state_root.to_path_buf(),
        })),
        canon: None,
    }
}
