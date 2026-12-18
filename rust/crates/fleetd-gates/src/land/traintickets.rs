//! WHY. One slow node's timing result (a p99 budget measured at one core on a loaded node) once decided a train: a
//! FLEET_TEST_QUIET module that an earlier proof ran green was left out of the next rung on that one reading. So a proof
//! carries a TICKET whose conditions are signed, and the rung leaves a timing module out on an earlier proof only when
//! the ticket says the timing tier was co-signed by `land.ticket.timing_cosigners` distinct trusted nodes, each of which
//! signed the same passing result for the same tree. Anything less and the module runs again in its quiet part, with why.
//!
//! THE TICKET is a JSON body signed with this host's ticket authority key (ed25519, `fleetd_infra::crypto`). Its fields are
//! its caveats: the ref it is for, the exact tree the proof judged and the base it merged onto, the most commits that base
//! may stand behind the trunk, the tiers it grants (`TIER_RUNG`, `TIER_TIMING`), its expiry, and for the timing tier the
//! node votes and modules it was granted on. The signature covers every field, so an edited field (a wider behind bound,
//! a timing tier added with votes gathered after issue) is refused by the signature, never trusted. The rung builds the
//! request from what it reads itself (the proof's tree, its base, the count behind the trunk it judges on, the clock);
//! the ticket's fields only name which caveat failed before the signature is read (`why`).
//!
//! THE TIMING TIER, CO-SIGNED. Each node signs `{tree, modules, passed}` with its own ed25519 key (`node_keygen`,
//! `cosign`); the hub keeps a vote only once it verifies under a key in `land.ticket.cosign_keyring` (`collect`). These
//! are t attributable signatures, not one threshold signature: what the rung needs to know is which nodes measured it.
//! The rung re-verifies the votes at every use (`why`), so removing a node's key from the keyring revokes its votes at once.
//!
//! Switch: `land.ticket.enabled` (default off): off, a proof carries no ticket, no keyring is read, the rung says nothing
//! new, and an earlier proof's green timing module is reused exactly as before.

use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign, ed25519_verify, hex_decode_lower, hex_encode, random_bytes, sha256_hex};
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FORMAT: &str = "fleet-train-ticket/1";
pub const COSIGN_FORMAT: &str = "fleet-train-timing/1";
pub const NODE_KEY_FORMAT: &str = "fleet-train-node-key/1";
pub const NODE_PUBLIC_FORMAT: &str = "fleet-train-node-public/1";
const AUTHORITY_FORMAT: &str = "fleet-train-authority/1";
pub const SCHEME: &str = "ed25519";
const TICKET_CONTEXT: &[u8] = b"fleet-train-ticket/1\n";
const COSIGN_CONTEXT: &[u8] = b"fleet-train-timing/1\n";

pub const TIER_RUNG: u64 = 1;
pub const TIER_TIMING: u64 = 2;

pub const ENABLED_KEY: &str = "land.ticket.enabled";
pub const COSIGNERS_KEY: &str = "land.ticket.timing_cosigners";
pub const TTL_KEY: &str = "land.ticket.ttl_s";
pub const KEY_DIR_KEY: &str = "land.ticket.key_dir";
pub const KEYRING_KEY: &str = "land.ticket.cosign_keyring";
pub const NODE_KEY_KEY: &str = "land.ticket.node_key";

const COSIGNERS_DEFAULT: usize = 2;
const TTL_DEFAULT: u64 = 86_400;
const KEY_DIR_DEFAULT: &str = "{fab_home}/_global/.state/train-tickets";
const KEYRING_DEFAULT: &str = "{fab_home}/_global/train-tickets/nodes";
const NODE_KEY_DEFAULT: &str = "{fab_home}/_global/train-tickets/node-key.json";
const PRIVATE: ReplaceOptions = ReplaceOptions { mode: 0o600 };
const MAX_DOC: usize = 1 << 20;

/// The land.ticket.* settings, as the fab home's override names them.
#[derive(Clone, Debug, Default)]
pub struct TicketSettings {
    /// land.ticket.enabled (false).
    pub enabled: bool,
    /// land.ticket.timing_cosigners (2, 1..=16): distinct trusted nodes a timing skip needs.
    pub timing_cosigners: usize,
    /// land.ticket.ttl_s (86400, 60..=604800): seconds from issue to a ticket's expiry.
    pub ttl_s: u64,
    /// land.ticket.key_dir: the authority key, its public keys, kept tickets and collected votes.
    pub key_dir: PathBuf,
    /// land.ticket.cosign_keyring: one node public record a file; whose timing votes count.
    pub keyring: PathBuf,
    /// land.ticket.node_key: on a node, its own co-signing key.
    pub node_key: PathBuf,
}

fn expand(text: &str, fab_home: &Path) -> PathBuf {
    let text = text.replace("{fab_home}", &fab_home.to_string_lossy());
    match text.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(text),
    }
}

impl TicketSettings {
    /// The settings the fab home's override names at `at` (each within its law, else its default).
    pub fn read(fab_home: &Path, at: f64) -> TicketSettings {
        Self::from_doc(fab_home, &super::lander::override_doc(fab_home), at)
    }

    pub(crate) fn from_doc(fab_home: &Path, doc: &Map<String, Value>, at: f64) -> TicketSettings {
        let over = |key: &str| super::lander::over(doc, key, at);
        let path = |key: &str, default: &str| {
            let text = over(key).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).unwrap_or(default);
            expand(text, fab_home)
        };
        TicketSettings {
            enabled: over(ENABLED_KEY).and_then(Value::as_bool).unwrap_or(false),
            // An out-of-range count reads as the default, never as fewer votes.
            timing_cosigners: over(COSIGNERS_KEY).and_then(Value::as_u64).filter(|n| (1..=16).contains(n))
                .map_or(COSIGNERS_DEFAULT, |n| n as usize),
            ttl_s: over(TTL_KEY).and_then(Value::as_u64).filter(|n| (60..=604_800).contains(n)).unwrap_or(TTL_DEFAULT),
            key_dir: path(KEY_DIR_KEY, KEY_DIR_DEFAULT),
            keyring: path(KEYRING_KEY, KEYRING_DEFAULT),
            node_key: path(NODE_KEY_KEY, NODE_KEY_DEFAULT),
        }
    }

    fn cosigners_needed(&self) -> usize {
        if (1..=16).contains(&self.timing_cosigners) { self.timing_cosigners } else { COSIGNERS_DEFAULT }
    }
}

/// Canonical bytes of a JSON value: object keys sorted, no whitespace. What every signature here covers.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let body: Vec<String> = keys.iter().map(|k| format!("{}:{}", Value::String((*k).clone()), canonical(&map[k.as_str()]))).collect();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

fn hex_id(text: &str) -> bool {
    !text.is_empty() && text.len() <= 128 && text.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn key32(text: &str) -> Option<[u8; 32]> {
    hex_decode_lower(text)?.try_into().ok()
}

fn sig64(text: &str) -> Option<[u8; 64]> {
    hex_decode_lower(text)?.try_into().ok()
}

fn load(path: &Path) -> Option<Value> {
    let raw = read_regular(path).ok().filter(|r| r.len() <= MAX_DOC)?;
    fleetd_infra::json::decode::<Value>(&raw).ok()
}

fn write(path: &Path, doc: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        create_private_dirs(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    replace_atomic(path, canonical(doc).as_bytes(), PRIVATE).map_err(|e| format!("{}: {e}", path.display()))
}

/// A node key's fingerprint: the first 32 hex of sha256 over its public key.
pub fn fingerprint(public: &[u8; 32]) -> String {
    sha256_hex(public)[..32].to_owned()
}

// ---------------------------------------------------------------------------------------------------------- the authority

fn authority_dir(s: &TicketSettings) -> PathBuf {
    s.key_dir.join("authority")
}

/// This host's ticket authority: (id, seed), made once under land.ticket.key_dir/authority. Its public key is kept beside
/// it as <id>.pub.json, the only file `why` reads.
fn authority(s: &TicketSettings) -> Result<(String, [u8; 32]), String> {
    let dir = authority_dir(s);
    let current = dir.join("current.json");
    if let Some(doc) = load(&current) {
        let id = doc.get("id").and_then(Value::as_str).unwrap_or("");
        let seed = doc.get("seed").and_then(Value::as_str).and_then(key32);
        if let (true, Some(seed)) = (hex_id(id), seed) {
            if authority_public(s, id) == Some(ed25519_public_key(&seed)) {
                return Ok((id.to_owned(), seed));
            }
        }
        return Err(format!("the ticket authority at {} does not read whole", current.display()));
    }
    let seed = random_bytes::<32>().map_err(|e| format!("no randomness for the ticket authority: {e}"))?;
    let public = ed25519_public_key(&seed);
    let id = fingerprint(&public);
    write(&dir.join(format!("{id}.pub.json")), &json!({"format": AUTHORITY_FORMAT, "scheme": SCHEME, "public_key": hex_encode(&public)}))?;
    write(&current, &json!({"format": AUTHORITY_FORMAT, "scheme": SCHEME, "id": id, "seed": hex_encode(&seed)}))?;
    Ok((id, seed))
}

fn authority_public(s: &TicketSettings, id: &str) -> Option<[u8; 32]> {
    if !hex_id(id) {
        return None;
    }
    let doc = load(&authority_dir(s).join(format!("{id}.pub.json")))?;
    let public = key32(doc.get("public_key")?.as_str()?)?;
    (fingerprint(&public) == id).then_some(public)
}

fn body(ticket: &Value) -> Value {
    let mut out = ticket.as_object().cloned().unwrap_or_default();
    out.remove("signature");
    Value::Object(out)
}

fn signed_message(ticket: &Value) -> Vec<u8> {
    [TICKET_CONTEXT, canonical(&body(ticket)).as_bytes()].concat()
}

// ------------------------------------------------------------------------------------------------------------- issue

/// The facts a reader reads itself about the proof a ticket stands for.
#[derive(Clone, Debug)]
pub struct Facts<'a> {
    pub ref_: &'a str,
    pub tree: &'a str,
    pub base: &'a str,
    pub trunk: &'a str,
    pub behind: u64,
    pub now: u64,
}

/// A signed ticket for the proof that judged `tree` on `base`. `tiers` is a TIER_* mask; TIER_TIMING is dropped unless
/// `cosigns` carry land.ticket.timing_cosigners distinct trusted nodes' passing votes over this tree and `modules`.
#[allow(clippy::too_many_arguments)]
pub fn issue(s: &TicketSettings, ref_: &str, tree: &str, base: &str, behind_max: u64, mut tiers: u64, cosigns: &[Value], modules: &BTreeSet<String>, now: u64) -> Result<Value, String> {
    if tiers & TIER_TIMING != 0 && !cosigned(s, cosigns, tree, modules) {
        tiers &= !TIER_TIMING;
    }
    let timing = tiers & TIER_TIMING != 0;
    let (id, seed) = authority(s)?;
    let mut ticket = json!({
        "format": FORMAT, "authority": id, "ref": ref_, "tree": tree, "base": base, "behind_max": behind_max,
        "tiers": tiers, "issued": now, "expires": now.saturating_add(s.ttl_s),
        "cosigns": if timing { cosigns.to_vec() } else { Vec::new() },
        "timing_modules": if timing { modules.iter().cloned().collect::<Vec<_>>() } else { Vec::new() },
    });
    let sig = ed25519_sign(&seed, &signed_message(&ticket));
    ticket["signature"] = json!(hex_encode(&sig));
    Ok(ticket)
}

// ------------------------------------------------------------------------------------------------------------ verify

fn tier_names(mask: u64) -> String {
    let mut out = Vec::new();
    if mask & TIER_RUNG != 0 {
        out.push("the rung's selection");
    }
    if mask & TIER_TIMING != 0 {
        out.push("the co-signed timing tier");
    }
    out.join(" or ")
}

fn short(text: &str) -> &str {
    &text[..text.char_indices().nth(12).map_or(text.len(), |(i, _)| i)]
}

/// None when `ticket` stands for the proof the facts describe and grants every tier in `want`; else which caveat refused
/// it. The request is the caller's own reading; the ticket's fields only name a failed caveat before the signature decides.
pub fn why(s: &TicketSettings, ticket: Option<&Value>, f: &Facts<'_>, want: u64) -> Option<String> {
    let Some(t) = ticket.filter(|t| t.get("format").and_then(Value::as_str) == Some(FORMAT)) else {
        return Some(format!("its proof carries no ticket ({ENABLED_KEY} is on)"));
    };
    let text = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("");
    let num = |k: &str| t.get(k).and_then(Value::as_u64);
    if text("ref") != f.ref_ {
        return Some(format!("its ticket is for {}, not {}", text("ref"), f.ref_));
    }
    if text("tree") != f.tree {
        return Some(format!("its ticket's tree caveat names {}, not the tested tree {}", short(text("tree")), short(f.tree)));
    }
    if text("base") != f.base {
        return Some(format!("its ticket's base caveat names {}, not {}", short(text("base")), short(f.base)));
    }
    match num("behind_max") {
        Some(n) if f.behind <= n => {}
        n => {
            let n = n.map_or("no".to_owned(), |n| n.to_string());
            return Some(format!("its ticket allows {n} commits behind the trunk, and it is {} behind {}", f.behind, short(f.trunk)));
        }
    }
    let expires = num("expires").unwrap_or(0);
    if f.now >= expires {
        return Some(format!("its ticket expired {} s ago", f.now - expires));
    }
    let missing = want & !num("tiers").unwrap_or(0);
    if missing != 0 {
        return Some(format!("its ticket does not grant {}", tier_names(missing)));
    }
    let Some(public) = authority_public(s, text("authority")) else {
        return Some(format!("its ticket names authority {}, which this host never made", short(text("authority"))));
    };
    let signed = sig64(text("signature")).is_some_and(|sig| ed25519_verify(&public, &signed_message(t), &sig));
    if !signed {
        return Some("its ticket's signature does not hold over its caveats (a field edited after issue)".to_owned());
    }
    if want & TIER_TIMING != 0 {
        let votes: Vec<Value> = t.get("cosigns").and_then(Value::as_array).cloned().unwrap_or_default();
        let modules: BTreeSet<String> = t.get("timing_modules").and_then(Value::as_array).into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        if !cosigned(s, &votes, f.tree, &modules) {
            return Some(format!("its timing tier is not co-signed by {} distinct trusted nodes now ({COSIGNERS_KEY})", s.cosigners_needed()));
        }
    }
    None
}

/// The `modules` (timing modules) a rung may leave out on this ticket: all of them when the ticket verifies for the
/// co-signed timing tier and its co-signed module set covers them, else none, with why.
pub fn timing_skip(s: &TicketSettings, ticket: Option<&Value>, f: &Facts<'_>, modules: &BTreeSet<String>) -> (BTreeSet<String>, Option<String>) {
    if modules.is_empty() {
        return (BTreeSet::new(), None);
    }
    if let Some(refused) = why(s, ticket, f, TIER_RUNG | TIER_TIMING) {
        return (BTreeSet::new(), Some(refused));
    }
    let covered: BTreeSet<&str> = ticket.and_then(|t| t.get("timing_modules")).and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).collect();
    let uncovered: Vec<&str> = modules.iter().map(String::as_str).filter(|m| !covered.contains(m)).collect();
    if !uncovered.is_empty() {
        return (BTreeSet::new(), Some(format!("its co-signed timing tier does not cover {}", uncovered.join(" "))));
    }
    (modules.clone(), None)
}

// -------------------------------------------------------------------------------------------------------- co-signing

/// The record a node signs: these timing `modules` passed on `tree`, on the node whose key `signer` fingerprints.
pub fn timing_record(tree: &str, modules: &BTreeSet<String>, signer: &str) -> Value {
    json!({"format": COSIGN_FORMAT, "tree": tree, "modules": modules.iter().collect::<Vec<_>>(), "result": "passed", "signer": signer})
}

/// A node's co-signing key, written owner-only to `path` (never over an existing one); -> its public record for the
/// hub's keyring.
pub fn node_keygen(path: &Path) -> Result<Value, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let seed = random_bytes::<32>().map_err(|e| format!("no randomness for a node key: {e}"))?;
    let public = ed25519_public_key(&seed);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dirs(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut fh = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600), false)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let doc = json!({"format": NODE_KEY_FORMAT, "scheme": SCHEME, "seed": hex_encode(&seed), "public_key": hex_encode(&public)});
    fh.write_all(canonical(&doc).as_bytes()).and_then(|()| fh.sync_all()).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(json!({"format": NODE_PUBLIC_FORMAT, "scheme": SCHEME, "public_key": hex_encode(&public)}))
}

/// One node's signed vote: these timing `modules` passed on `tree`, on this node.
pub fn cosign(key_doc: &Value, tree: &str, modules: &BTreeSet<String>) -> Result<Value, String> {
    if key_doc.get("format").and_then(Value::as_str) != Some(NODE_KEY_FORMAT) {
        return Err(format!("not a node co-signing key ({NODE_KEY_FORMAT})"));
    }
    let seed = key_doc.get("seed").and_then(Value::as_str).and_then(key32).ok_or("the node key holds no seed")?;
    let record = timing_record(tree, modules, &fingerprint(&ed25519_public_key(&seed)));
    let sig = ed25519_sign(&seed, &[COSIGN_CONTEXT, canonical(&record).as_bytes()].concat());
    Ok(json!({"record": record, "signature": hex_encode(&sig)}))
}

/// {fingerprint: public key} of the nodes whose timing votes count (land.ticket.cosign_keyring, one JSON a node).
pub fn keyring(s: &TicketSettings) -> BTreeMap<String, [u8; 32]> {
    let mut out = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(&s.keyring) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(doc) = load(&path) else { continue };
        if doc.get("format").and_then(Value::as_str) != Some(NODE_PUBLIC_FORMAT) || doc.get("scheme").and_then(Value::as_str) != Some(SCHEME) {
            continue;
        }
        if let Some(public) = doc.get("public_key").and_then(Value::as_str).and_then(key32) {
            out.insert(fingerprint(&public), public);
        }
    }
    out
}

/// The distinct trusted nodes whose signature over a passing timing result for exactly `tree` and `modules` verifies.
pub fn cosigners(s: &TicketSettings, votes: &[Value], tree: &str, modules: &BTreeSet<String>) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    if modules.is_empty() {
        return seen;
    }
    let trusted = keyring(s);
    for vote in votes {
        let Some(record) = vote.get("record") else { continue };
        let signer = record.get("signer").and_then(Value::as_str).unwrap_or("");
        if *record != timing_record(tree, modules, signer) || seen.contains(signer) {
            continue;
        }
        let Some(public) = trusted.get(signer) else { continue };
        let ok = vote.get("signature").and_then(Value::as_str).and_then(sig64)
            .is_some_and(|sig| ed25519_verify(public, &[COSIGN_CONTEXT, canonical(record).as_bytes()].concat(), &sig));
        if ok {
            seen.insert(signer.to_owned());
        }
    }
    seen
}

/// True when land.ticket.timing_cosigners distinct trusted nodes signed the same passing timing result for `tree`.
pub fn cosigned(s: &TicketSettings, votes: &[Value], tree: &str, modules: &BTreeSet<String>) -> bool {
    cosigners(s, votes, tree, modules).len() >= s.cosigners_needed()
}

// ------------------------------------------------------------------------------------------------------- the hub's store

fn cosign_dir(s: &TicketSettings, tree: &str) -> PathBuf {
    s.key_dir.join("cosign").join(tree)
}

/// The timing votes collected for `tree` (land.ticket.key_dir/cosign/<tree>/*.json), unchecked.
pub fn votes(s: &TicketSettings, tree: &str) -> Vec<Value> {
    if !hex_id(tree) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(cosign_dir(s, tree)) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect();
    paths.sort();
    paths.iter().filter_map(|p| load(p)).filter(Value::is_object).collect()
}

/// Keep one node's timing vote under land.ticket.key_dir/cosign/<tree>/<signer>.json once it verifies under a trusted
/// node key; -> the path kept. A vote that does not verify is refused, never kept.
pub fn collect(s: &TicketSettings, vote: &Value) -> Result<PathBuf, String> {
    let record = vote.get("record").ok_or("not a timing vote")?;
    let tree = record.get("tree").and_then(Value::as_str).filter(|t| hex_id(t)).ok_or("not a timing vote")?;
    let modules: BTreeSet<String> = record.get("modules").and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).map(str::to_owned).collect();
    let signer = record.get("signer").and_then(Value::as_str).filter(|t| hex_id(t)).ok_or("not a timing vote")?;
    if cosigners(s, std::slice::from_ref(vote), tree, &modules).is_empty() {
        return Err(format!("the vote's signature does not verify under a trusted node key ({KEYRING_KEY})"));
    }
    let path = cosign_dir(s, tree).join(format!("{signer}.json"));
    write(&path, vote)?;
    Ok(path)
}

fn ticket_path(s: &TicketSettings, head: &str) -> Option<PathBuf> {
    hex_id(head).then(|| s.key_dir.join("tickets").join(format!("{head}.json")))
}

/// The ticket kept for the proof whose tested commit is `head`.
pub fn kept(s: &TicketSettings, head: &str) -> Option<Value> {
    load(&ticket_path(s, head)?)
}

/// Give the proof that tested `head` (tree `tree`, on `base`) its ticket and keep it by `head`. The timing tier is granted
/// when the votes collected for the tree co-sign one module set; the largest such set is the one granted.
pub fn attach(s: &TicketSettings, ref_: &str, head: &str, tree: &str, base: &str, behind_max: u64, now: u64) -> Result<Value, String> {
    let path = ticket_path(s, head).ok_or("the tested commit is not a commit id")?;
    let collected = votes(s, tree);
    let mut named: Vec<BTreeSet<String>> = collected.iter()
        .map(|v| v.pointer("/record/modules").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())
        .filter(|m: &BTreeSet<String>| !m.is_empty())
        .collect();
    named.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    named.dedup();
    let mut tiers = TIER_RUNG;
    let (mut cosigns, mut modules) = (Vec::new(), BTreeSet::new());
    for mods in named {
        let same: Vec<Value> = collected.iter()
            .filter(|v| v.pointer("/record/modules").and_then(Value::as_array).is_some_and(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<BTreeSet<_>>() == mods))
            .cloned().collect();
        if cosigned(s, &same, tree, &mods) {
            (tiers, cosigns, modules) = (TIER_RUNG | TIER_TIMING, same, mods);
            break;
        }
    }
    let ticket = issue(s, ref_, tree, base, behind_max, tiers, &cosigns, &modules, now)?;
    write(&path, &ticket)?;
    Ok(ticket)
}

/// One earlier proof the rung may stand on: the base it merged onto, its tested commit, the modules it ran green.
#[derive(Clone, Debug)]
pub struct Proof {
    pub base: String,
    pub head: String,
    pub modules: BTreeSet<String>,
}

/// The `quiet` (timing) modules a rung may leave out on its earlier proofs: each only when a proof ran it green AND that
/// proof's kept ticket verifies for the co-signed timing tier on `trunk` and covers it. `git(args)` reads the rung's
/// repository (None when git refuses). -> (left out, {module: why it runs again}).
pub fn timing_left(s: &TicketSettings, git: &dyn Fn(&[&str]) -> Option<String>, ref_: &str, trunk: &str, proofs: &[Proof], quiet: &BTreeSet<String>, now: u64) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let mut left = BTreeSet::new();
    let mut runs: BTreeMap<String, String> = quiet.iter().map(|m| (m.clone(), "no earlier proof ran it green".to_owned())).collect();
    for proof in proofs {
        let ran: BTreeSet<String> = proof.modules.intersection(quiet).cloned().collect();
        if ran.is_empty() {
            continue;
        }
        let tree = git(&["rev-parse", &format!("{}^{{tree}}", proof.head)]);
        let behind = git(&["rev-list", "--count", &format!("{}..{trunk}", proof.base)]).and_then(|c| c.trim().parse::<u64>().ok());
        let why_not = match (tree, behind) {
            (Some(tree), Some(behind)) => {
                let facts = Facts { ref_, tree: tree.trim(), base: &proof.base, trunk, behind, now };
                let (allowed, why_not) = timing_skip(s, kept(s, &proof.head).as_ref(), &facts, &ran);
                left.extend(allowed);
                why_not
            }
            _ => Some("its proof's commits did not read".to_owned()),
        };
        for module in ran.difference(&left) {
            runs.insert(module.clone(), why_not.clone().unwrap_or_else(|| "not co-signed".to_owned()));
        }
    }
    runs.retain(|m, _| !left.contains(m));
    (left, runs)
}

// --------------------------------------------------------------------------------------------------------------- the CLI

/// Seconds since the epoch, this host's clock.
pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub const USAGE: &str = "usage: fleetd commit-guard train-ticket node-keygen [--key PATH] | cosign --tree TREE [--key PATH] --out PATH MODULE... | collect VOTE";

/// `fleetd commit-guard train-ticket`: a node makes its co-signing key and signs its timing results; the hub collects them.
pub fn cli(args: &[String], fab_home: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let s = TicketSettings::read(fab_home, now() as f64);
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let positional: Vec<&String> = {
        let mut rest = Vec::new();
        let mut i = 1;
        while i < args.len() {
            if args[i].starts_with("--") { i += 2; } else { rest.push(&args[i]); i += 1; }
        }
        rest
    };
    let result: Result<String, String> = match args.first().map(String::as_str) {
        Some("node-keygen") => {
            let key = flag("--key").map_or_else(|| s.node_key.clone(), PathBuf::from);
            node_keygen(&key).map(|public| canonical(&public))
        }
        Some("cosign") => (|| {
            let tree = flag("--tree").filter(|t| hex_id(t)).ok_or("cosign needs --tree TREE (a tree id)")?;
            let dest = flag("--out").ok_or("cosign needs --out PATH")?;
            let key = flag("--key").map_or_else(|| s.node_key.clone(), PathBuf::from);
            let key_doc = load(&key).ok_or_else(|| format!("no node co-signing key at {} ({NODE_KEY_KEY}); make one with node-keygen", key.display()))?;
            let modules: BTreeSet<String> = positional.iter().map(|m| m.to_string()).collect();
            if modules.is_empty() {
                return Err("cosign needs the timing MODULE(s) that passed".to_owned());
            }
            let vote = cosign(&key_doc, &tree, &modules)?;
            write(Path::new(&dest), &vote)?;
            Ok(dest)
        })(),
        Some("collect") => (|| {
            let path = positional.first().ok_or("collect needs the VOTE file")?;
            let vote = load(Path::new(path.as_str())).ok_or_else(|| format!("{path}: not a vote"))?;
            collect(&s, &vote).map(|p| p.display().to_string())
        })(),
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(line) => {
            let _ = writeln!(out, "{line}");
            0
        }
        Err(why) => {
            let _ = writeln!(err, "train ticket: {why}");
            if why == USAGE { 2 } else { 1 }
        }
    }
}
