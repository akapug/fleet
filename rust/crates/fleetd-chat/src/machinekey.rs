
use crate::agreement::{
    decode_b64_strict, encode_b64, fingerprint_for_pk, openssh_ed25519_blob, openssh_public_key_for_pk, read_ssh_str, signer_name_for_pk,
    ssh_str,
};
use crate::error::{ChatError, Result};
use fleetd_infra::crypto;
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `machinekey.KEY_FILE`: the private half; `<KEY_FILE>.pub` is its public line.
pub const KEY_FILE: &str = "agreement-key";
/// `machinekey.LEDGER_FILE`.
pub const LEDGER_FILE: &str = "machine-keys.json";
const LOCK_FILE: &str = ".machinekey.lock";
pub const CURRENT: &str = "current";
pub const RETIRED: &str = "retired";
pub const REVOKED: &str = "revoked";
const MAGIC: &[u8] = b"openssh-key-v1\0";
const COMMENT: &str = "fleetd-resident";

static MINT: Mutex<()> = Mutex::new(());
static FAILURES: AtomicU64 = AtomicU64::new(0);

pub fn note_failure() {
    FAILURES.fetch_add(1, Ordering::Relaxed);
}

fn bad(text: impl Into<String>) -> ChatError {
    ChatError::BadKey(text.into())
}

fn private_file(seed: &[u8; 32], public: &[u8; 32]) -> Result<String> {
    let check = crypto::random_bytes::<4>().map_err(|e| bad(format!("the machine key was not minted: {e}")))?;
    let mut section = Vec::with_capacity(160);
    section.extend_from_slice(&check);
    section.extend_from_slice(&check);
    for part in [b"ssh-ed25519".as_slice(), public, &[seed.as_slice(), public].concat(), COMMENT.as_bytes()] {
        ssh_str(&mut section, part);
    }
    let mut pad = 1u8;
    while section.len() % 8 != 0 {
        section.push(pad);
        pad += 1;
    }
    let mut body = MAGIC.to_vec();
    for part in [b"none".as_slice(), b"none", b""] {
        ssh_str(&mut body, part);
    }
    body.extend_from_slice(&1u32.to_be_bytes());
    ssh_str(&mut body, &openssh_ed25519_blob(public));
    ssh_str(&mut body, &section);
    let text = encode_b64(&body);
    let mut out = String::from(concat!("-----BEGIN OPENSSH ", "PRIVATE KEY-----\n"));
    for line in text.as_bytes().chunks(70) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str("-----END OPENSSH PRIVATE KEY-----\n");
    Ok(out)
}

pub fn seed(root: &Path) -> Result<Option<[u8; 32]>> {
    seed_from_path(&root.join(KEY_FILE))
}

/// Parse an unencrypted OpenSSH ed25519 private key file into its 32-byte seed; `None` if absent.
pub(crate) fn seed_from_path(path: &Path) -> Result<Option<[u8; 32]>> {
    let label = path.file_name().and_then(|n| n.to_str()).unwrap_or(KEY_FILE);
    let text = match read_regular(path) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| bad(format!("{label} is not an OpenSSH private key")))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let joined: String = text.lines().filter(|l| !l.starts_with("-----")).map(str::trim).collect();
    let body = decode_b64_strict(&joined).ok_or_else(|| bad(format!("{label} is not an OpenSSH private key")))?;
    let rest = body.strip_prefix(MAGIC).ok_or_else(|| bad(format!("{label} is not an OpenSSH private key")))?;
    let one = || bad(format!("{label} is not one ed25519 key"));
    let mut at = 0;
    let cipher = read_ssh_str(rest, &mut at).ok_or_else(one)?;
    for _ in 0..2 {
        read_ssh_str(rest, &mut at).ok_or_else(one)?;
    }
    let count = rest.get(at..at + 4).ok_or_else(one)?;
    if cipher != b"none" || count != 1u32.to_be_bytes() {
        return Err(bad(format!("{label} is encrypted or holds more than one key")));
    }
    at += 4;
    read_ssh_str(rest, &mut at).ok_or_else(one)?;
    let section = read_ssh_str(rest, &mut at).ok_or_else(one)?;
    let mut sat = 8;
    let kind = read_ssh_str(section, &mut sat).ok_or_else(one)?;
    let public = read_ssh_str(section, &mut sat).ok_or_else(one)?;
    let private = read_ssh_str(section, &mut sat).ok_or_else(one)?;
    if kind != b"ssh-ed25519" || private.len() != 64 {
        return Err(one());
    }
    let seed: [u8; 32] = private[..32].try_into().map_err(|_| one())?;
    if crypto::ed25519_public_key(&seed).as_slice() != public {
        return Err(one());
    }
    Ok(Some(seed))
}

pub fn ensure(root: &Path) -> Result<[u8; 32]> {
    let _held = MINT.lock().unwrap_or_else(|e| e.into_inner());
    ensure_held(root)
}

fn ensure_held(root: &Path) -> Result<[u8; 32]> {
    let seed = match seed(root)? {
        Some(seed) => seed,
        None => mint(root)?,
    };
    record(root, &crypto::ed25519_public_key(&seed), CURRENT, true)?;
    Ok(seed)
}

fn mint(root: &Path) -> Result<[u8; 32]> {
    fs::create_dir_all(root)?;
    let seed = crypto::random_bytes::<32>().map_err(|e| bad(format!("the machine key was not minted: {e}")))?;
    let public = crypto::ed25519_public_key(&seed);
    let write = |name: &str, text: &str, mode: u32| {
        replace_atomic(&root.join(name), text.as_bytes(), ReplaceOptions { mode })
            .map_err(|e| bad(format!("{name} was not written: {e:?}")))
    };
    // The public half first: a crash between the two leaves no private half without its line.
    write(&format!("{KEY_FILE}.pub"), &format!("{} {COMMENT}\n", openssh_public_key_for_pk(&public)), 0o644)?;
    write(KEY_FILE, &private_file(&seed, &public)?, 0o600)?;
    Ok(seed)
}

fn lock(root: &Path) -> Result<LockGuard> {
    fs::create_dir_all(root)?;
    LockGuard::exclusive_until(&root.join(LOCK_FILE), Instant::now() + Duration::from_secs(10), Duration::from_millis(5))
        .map_err(ChatError::Io)
}

type LedgerKeys = Arc<Vec<Map<String, Value>>>;

const LEDGER_HOLD_CAP: usize = 256;

static LEDGER_HOLD: OnceLock<crate::statkey::StatCache<LedgerKeys>> = OnceLock::new();

fn ledger_hold() -> &'static crate::statkey::StatCache<LedgerKeys> {
    LEDGER_HOLD.get_or_init(|| crate::statkey::StatCache::with_cap(LEDGER_HOLD_CAP))
}

/// Bounded machine-key ledger stat cache for the front's heap census.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::HeapSize;
    let Some(held) = LEDGER_HOLD.get() else { return Vec::new() };
    vec![held.census_reading(
        "chat.machinekey.ledger",
        "machinekey.rs:LEDGER_HOLD",
        "LEDGER_HOLD_CAP",
        |v| v.heap_bytes(),
    )]
}

pub fn ledger(root: &Path) -> Result<Vec<Map<String, Value>>> {
    let path = root.join(LEDGER_FILE);
    let pre = crate::statkey::settled(&path);
    if let Some(stamp) = pre {
        if let Some(hit) = ledger_hold().get(&path, stamp, true) {
            return Ok((*hit).clone());
        }
    }
    let bytes = match read_regular(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(bad(format!("{LEDGER_FILE} is unreadable: {e}"))),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|_| bad(format!("{LEDGER_FILE} is unreadable: JSONDecodeError")))?;
    let keys = doc.get("keys").and_then(Value::as_array).ok_or_else(|| bad(format!("{LEDGER_FILE} is not a key ledger")))?;
    let keys: Vec<Map<String, Value>> = keys.iter()
        .map(|entry| {
            let entry = entry.as_object().filter(|e| {
                e.get("pk_hex").is_some_and(Value::is_string)
                    && matches!(e.get("state").and_then(Value::as_str), Some(CURRENT | RETIRED | REVOKED))
            });
            entry.cloned().ok_or_else(|| bad(format!("{LEDGER_FILE} is not a key ledger")))
        })
        .collect::<Result<_>>()?;
    if let (Some(one), Some(two)) = (pre, crate::statkey::settled(&path)) {
        if one == two {
            ledger_hold().put_settled(path, two, Arc::new(keys.clone()));
        }
    }
    Ok(keys)
}

pub fn states(root: &Path) -> Result<BTreeMap<String, String>> {
    Ok(ledger(root)?
        .into_iter()
        .filter_map(|e| Some((e.get("pk_hex")?.as_str()?.to_lowercase(), e.get("state")?.as_str()?.to_owned())))
        .collect())
}

pub fn record(root: &Path, public: &[u8; 32], state: &str, only_if_absent: bool) -> Result<()> {
    let _lock = lock(root)?;
    let mut keys = ledger(root)?;
    let line = openssh_public_key_for_pk(public);
    let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64() as i64).unwrap_or(0);
    if let Some(entry) = keys.iter_mut().find(|e| e.get("public_key").and_then(Value::as_str) == Some(line.as_str())) {
        if only_if_absent {
            return Ok(());
        }
        entry.insert("state".into(), json!(state));
        entry.insert("changed_at".into(), json!(now));
    } else {
        let entry = json!({"public_key": line, "pk_hex": crypto::hex_encode(public), "fingerprint": fingerprint_for_pk(public),
                           "name": signer_name_for_pk(public), "state": state, "at": now});
        keys.push(entry.as_object().cloned().unwrap_or_default());
    }
    let mut text = serde_json::to_string_pretty(&json!({"keys": keys})).map_err(ChatError::from)?;
    text.push('\n');
    replace_atomic(&root.join(LEDGER_FILE), text.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| bad(format!("{LEDGER_FILE} was not written: {e:?}")))
}

pub fn describe(root: &Path) -> Result<Value> {
    let public = crypto::ed25519_public_key(&ensure(root)?);
    let keys: Vec<Value> = ledger(root)?
        .into_iter()
        .map(|e| {
            let pick = |k: &str| e.get(k).cloned().unwrap_or(Value::Null);
            json!({"fingerprint": pick("fingerprint"), "name": pick("name"), "state": pick("state"), "public_key": pick("public_key")})
        })
        .collect();
    Ok(json!({"public_key": openssh_public_key_for_pk(&public), "fingerprint": fingerprint_for_pk(&public), "name": signer_name_for_pk(&public),
              "keys": keys, "sign_failures": FAILURES.load(Ordering::Relaxed)}))
}

pub fn rotate(root: &Path, revoke: bool) -> Result<Value> {
    let _held = MINT.lock().unwrap_or_else(|e| e.into_inner());
    let old = crypto::ed25519_public_key(&ensure_held(root)?);
    let state = if revoke { REVOKED } else { RETIRED };
    let name = signer_name_for_pk(&old);
    let aside = root.join(format!("{KEY_FILE}.{}.retired.pub", &name["resident-".len()..]));
    fs::rename(root.join(format!("{KEY_FILE}.pub")), &aside)?;
    fs::remove_file(root.join(KEY_FILE))?;
    record(root, &old, state, false)?;
    let new = crypto::ed25519_public_key(&ensure_held(root)?);
    Ok(json!({
        "old": {"fingerprint": fingerprint_for_pk(&old), "name": name, "state": state},
        "new": {"public_key": openssh_public_key_for_pk(&new), "fingerprint": fingerprint_for_pk(&new), "name": signer_name_for_pk(&new)},
    }))
}
