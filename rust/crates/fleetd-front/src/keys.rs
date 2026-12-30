
use fleetd_infra::crypto::{dregg_seed_key, ed25519_public_key, hex_encode, random_bytes, SDK_KEY_PATH};
use fleetd_infra::fs::{replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::identity::store::{bootstrap, shared::Shared};
use serde_json::{json, Value};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

pub const ADMIN_KEY_FILE: &str = "admin-key.json";

pub use fleetd_infra::outside::ADMIN_NAME;

const MASTER_BYTES: usize = 64;

/// The mode the key file is written with: the front's uid alone reads it.
const KEY_MODE: u32 = 0o600;

/// What the start did with the administrator's key.
#[derive(Debug, PartialEq, Eq)]
pub enum AdminKey {
    /// A cold root: a new key was written and enrolled; its public half.
    Minted(String),
    /// A key was already there, private and enrolled: kept as it is.
    Kept,
}

/// The administrator's key at `<state_root>/admin-key.json`, over `store`, which was `warm` (bootstrapped) before this
/// start imported anything: checked when warm, kept when the import enrolled it, else minted and enrolled.
pub fn ensure_admin(state_root: &Path, store: &Shared, warm: bool) -> Result<AdminKey, String> {
    let path = state_root.join(ADMIN_KEY_FILE);
    if warm {
        return check_private(&path).map(|()| AdminKey::Kept);
    }
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            check_private(&path)?;
            if enrolled(&path, store) {
                return Ok(AdminKey::Kept);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("admin key missing or unreadable: {ADMIN_KEY_FILE}: {e}")),
    }
    let public = mint(&path)?;
    let caps = fleetd_seats::identity::CAPABILITIES;
    store
        .write(|s| bootstrap::bootstrap(s, caps, &public, ADMIN_NAME))
        .map_err(|e| format!("the administrator's key is not enrolled: {}", e.text()))?;
    Ok(AdminKey::Minted(public))
}

/// The public half from the administrator file, bounded and validated through the opened descriptor.
/// The caller owns the private state directory; a substituted symlink or non-regular leaf is refused.
pub(crate) fn public_key(path: &Path) -> Option<String> {
    use std::io::Read;
    const MAX_BYTES: u64 = 64 * 1024;
    let mut options = std::fs::OpenOptions::new();
    // fail-open-allow: FAIL-CLOSED: an unreadable, non-private or oversized admin key file answers None, which the seats duty refuses as AUTH_DENIED; the privacy check needs the opened descriptor's metadata, which fleetd_infra::fs::read_no_follow does not return
    let file = fleetd_infra::fs::open_no_follow(path, options.read(true), true).ok()?;
    let meta = file.metadata().ok()?;
    if !is_private(&meta) || meta.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let public = doc.get("public_key_hex")?.as_str()?;
    (public.len() == 64 && fleetd_infra::crypto::hex_decode_lower(public).is_some()).then(|| public.to_owned())
}

/// Whether the key file's public half is a live key in the store.
fn enrolled(path: &Path, store: &Shared) -> bool {
    let Some(public) = public_key(path) else { return false };
    store.read(|s| bootstrap::holds_key(s, &public)).unwrap_or(false)
}

/// A key in fleet's `<seat>.json` shape, mode 0600, written whole (a reader sees no file or all of it). Its public half.
fn mint(path: &Path) -> Result<String, String> {
    let master = random_bytes::<MASTER_BYTES>().map_err(|e| format!("admin key: urandom: {e}"))?;
    let public = hex_encode(&ed25519_public_key(&dregg_seed_key(&master, SDK_KEY_PATH)));
    let created_at = UtcTimestamp::now()
        .map(UtcTimestamp::as_unix_f64)
        .ok_or_else(|| "admin key: the clock did not read".to_string())?;
    let doc = json!({"seed_hex": hex_encode(&master), "public_key_hex": public, "created_at": created_at});
    let body = fleetd_infra::json::encode(&doc).map_err(|e| format!("admin key: {e}"))?;
    match replace_atomic(path, &body, ReplaceOptions { mode: KEY_MODE }) {
        Ok(()) => Ok(public),
        Err(ReplaceError::PublishedButNotSynced(e)) => {
            eprintln!("fleetd: {ADMIN_KEY_FILE}: written, but its directory did not sync: {e}");
            Ok(public)
        }
        Err(ReplaceError::NotPublished(e)) => Err(format!("admin key not written: {ADMIN_KEY_FILE}: {e}")),
    }
}

fn check_private(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("admin key missing or unreadable: {ADMIN_KEY_FILE}: {e}"))?;
    if !is_private(&meta) {
        return Err(format!("admin key is not a private regular file: {ADMIN_KEY_FILE}"));
    }
    Ok(())
}

fn is_private(meta: &std::fs::Metadata) -> bool {
    let kind = meta.file_type();
    kind.is_file() && !kind.is_symlink() && !kind.is_socket()
        && meta.uid() == fleetd_infra::peer::effective_uid()
        && meta.mode() & 0o077 == 0 && meta.len() != 0
}
