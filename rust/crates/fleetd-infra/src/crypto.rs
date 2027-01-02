//! Vetted cryptography wrappers (pinned offline-vendored crates: `ed25519-dalek`, `sha2`, `blake3`):
//! - SHA-512 (`sha2::Sha512`)
//! - BLAKE3 (`blake3::hash`, `blake3::derive_key`, matching `keysig.py` & `dregg/0`)
//! - RFC 8032 Ed25519 (`ed25519_public_key`, `ed25519_sign`, `ed25519_verify`, `valid_public_key`)
//! - Hex encode/decode helpers and `/dev/urandom` CSPRNG bytes.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};
use std::fs::File;
use std::io::Read;

// ---------------------------------------------------------------------------
// Hex + OS CSPRNG
// ---------------------------------------------------------------------------

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode_lower(s: &str) -> Option<Vec<u8>> {
    let (pairs, []) = s.as_bytes().as_chunks::<2>() else {
        return None;
    };
    let mut out = Vec::with_capacity(pairs.len());
    for &[high, low] in pairs {
        let hi = hex_nibble_lower(high)?;
        let lo = hex_nibble_lower(low)?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble_lower(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

/// Whether two tokens, or two hashes of one, are the same: in the same time wherever they differ.
pub fn token_equal(got: &str, expected: &str) -> bool {
    let (a, b) = (got.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

pub fn random_bytes<const N: usize>() -> std::io::Result<[u8; N]> {
    let mut buf = [0u8; N];
    let mut f = File::open("/dev/urandom")?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

// ---------------------------------------------------------------------------
// SHA-256, SHA-512 & BLAKE3
// ---------------------------------------------------------------------------

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// A SHA-256 fed in parts over time: the running digest a reader keeps of the bytes it has read.
#[derive(Clone, Default)]
pub struct Sha256Run(Sha256);

impl Sha256Run {
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    /// The digest of everything fed so far, as lowercase hex; the run goes on.
    pub fn hex(&self) -> String {
        hex_encode(&self.0.clone().finalize())
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256(&[data]))
}

/// One digest of several texts, each with its length before it, so no byte can move from one to the next unseen.
pub fn digest_of_each<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    let mut run = Sha256Running::new();
    for text in texts {
        run.update(&(text.len() as u64).to_le_bytes());
        run.update(text.as_bytes());
    }
    run.hexdigest()
}

/// RFC 2104 HMAC-SHA256 as lowercase hex (Python `hmac.new(key, msg, hashlib.sha256).hexdigest()`): the land gate's
/// receipt MAC, the hooks' loop signature and the notary's push-verdict MAC share this one.
pub fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&sha256(&[key]));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = block.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = block.iter().map(|b| b ^ 0x5c).collect();
    let inner = sha256(&[&ipad, msg]);
    hex_encode(&sha256(&[&opad, &inner]))
}

/// It keeps its own chaining state (FIPS 180-4; the compression is `sha2`'s), because `sha2`'s hasher cannot be written
/// down: a reader that starts again goes on from the state it saved ([`crate::ledger::Stand`]) and hashes only what the
/// file gained.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(into = "Sha256State", try_from = "Sha256State")]
pub struct Sha256Running {
    state: [u32; 8],
    /// The bytes past the last whole block, `len % 64` of them.
    rest: [u8; 64],
    len: u64,
}

/// [`Sha256Running`] as it is written: the chaining state, the unhashed bytes in hex, and how many bytes went in.
#[derive(serde::Serialize, serde::Deserialize)]
struct Sha256State(Vec<u32>, String, u64);

impl From<Sha256Running> for Sha256State {
    fn from(run: Sha256Running) -> Self {
        Self(run.state.to_vec(), hex_encode(&run.rest[..run.held()]), run.len)
    }
}

impl TryFrom<Sha256State> for Sha256Running {
    type Error = &'static str;

    fn try_from(Sha256State(state, held, len): Sha256State) -> Result<Self, Self::Error> {
        let (state, held) = state.try_into().ok().zip(hex_decode_lower(&held)).ok_or("not a sha256 state")?;
        let mut run = Self { state, rest: [0; 64], len };
        if held.len() != run.held() { return Err("not a sha256 state"); }
        run.rest[..held.len()].copy_from_slice(&held);
        Ok(run)
    }
}

type Sha256Block = sha2::digest::generic_array::GenericArray<u8, sha2::digest::typenum::U64>;

impl Sha256Running {
    pub fn new() -> Self {
        let state = [
            0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
        ];
        Self { state, rest: [0; 64], len: 0 }
    }

    fn held(&self) -> usize {
        (self.len % 64) as usize
    }

    /// How many bytes were fed.
    pub(crate) fn fed(&self) -> u64 {
        self.len
    }

    pub fn update(&mut self, mut data: &[u8]) {
        let held = self.held();
        self.len += data.len() as u64;
        if held > 0 {
            let take = data.len().min(64 - held);
            self.rest[held..held + take].copy_from_slice(&data[..take]);
            data = &data[take..];
            if held + take < 64 { return; }
            sha2::compress256(&mut self.state, &[Sha256Block::from(self.rest)]);
        }
        let (blocks, rest) = data.as_chunks::<64>();
        let mut batch = [Sha256Block::default(); 64];
        for some in blocks.chunks(batch.len()) {
            for (to, block) in batch.iter_mut().zip(some) { to.copy_from_slice(block); }
            sha2::compress256(&mut self.state, &batch[..some.len()]);
        }
        self.rest[..rest.len()].copy_from_slice(rest);
    }

    /// Lowercase hex of the digest so far; the hasher keeps its state.
    pub fn hexdigest(&self) -> String {
        hex_encode(&self.clone().finalize_bytes())
    }

    /// Consume this hasher and return the raw 32-byte digest.
    pub(crate) fn finalize_bytes(mut self) -> [u8; 32] {
        let bits = self.len.wrapping_mul(8).to_be_bytes();
        let mut end = [0u8; 72];
        end[0] = 0x80;
        let zeros = 1 + (119 - self.held()) % 64;
        end[zeros..zeros + 8].copy_from_slice(&bits);
        self.update(&end[..zeros + 8]);
        let mut out = [0; 32];
        for (to, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) { *to = word.to_be_bytes(); }
        out
    }
}

/// Lowercase hex sha256 of a whole file read in 1 MiB pieces, following a symlink (a binary's path, `/proc/self/exe`):
/// a reload's next front verifies the release it would fall back to by it (fleetd-front handover.rs).
pub fn sha256_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read;
    #[cfg(target_os = "linux")]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?
    };
    #[cfg(not(target_os = "linux"))]
    let mut file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut digest = Sha256Running::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(digest.hexdigest()),
            Ok(n) => digest.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

impl Default for Sha256Running {
    fn default() -> Self {
        Self::new()
    }
}

/// The tail bytes hashed by [`tail_sha256`]: the last 4 KiB up to the offset.
pub const TAIL_HASH_BYTES: usize = 4096;

/// SHA-256 of the last [`TAIL_HASH_BYTES`] bytes of `file` ending at `end_offset` (the whole file when it is
/// shorter). `end_offset` 0 hashes the empty input. The four caches that verify an append-only file's tail
/// against what they read call this one function.
pub fn tail_sha256(file: &mut std::fs::File, end_offset: u64) -> std::io::Result<[u8; 32]> {
    use std::io::{Read, Seek, SeekFrom};
    if end_offset == 0 {
        return Ok(sha256(&[&[]]));
    }
    let tail_len = usize::try_from(end_offset.min(TAIL_HASH_BYTES as u64)).unwrap_or(TAIL_HASH_BYTES);
    let start = end_offset.saturating_sub(tail_len as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = [0u8; TAIL_HASH_BYTES];
    file.read_exact(&mut buf[..tail_len])?;
    Ok(sha256(&[&buf[..tail_len]]))
}

pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// Whether `s` is `len` lower-case hex digits: a full commit id (40) or a sha256 (64).
pub fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `s` is between `min` and `max` (inclusive) lower-case hex digits.
pub fn is_lower_hex_range(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `s` is a full lowercase git object id: 40 (SHA-1) or 64 (SHA-256) lower-case hex digits.
pub fn is_full_sha(s: &str) -> bool {
    is_lower_hex(s, 40) || is_lower_hex(s, 64)
}

/// Whether `s` is a full git object id that is not the null OID: 40 or 64 lower-case hex digits,
/// not all zeros. Git's null OID (all zeros) is not a real object; it signals deletion in pre-push
/// ref records and is never a valid tree, blob, or commit to pin against.
pub fn is_full_oid(s: &str) -> bool {
    is_full_sha(s) && !s.bytes().all(|b| b == b'0')
}

pub fn base64_encode(bytes: &[u8]) -> String {
    use base64ct::Encoding;
    base64ct::Base64::encode_string(bytes)
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    use base64ct::Encoding;
    base64ct::Base64::decode_vec(text).ok()
}

pub fn blake3_hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// Incremental BLAKE3 hasher for duty crates (checks infra-only keeps `blake3::` inside `fleetd-infra`).
#[derive(Clone, Default)]
pub struct Blake3Running(blake3::Hasher);

impl Blake3Running {
    pub fn new() -> Self {
        Self(blake3::Hasher::new())
    }

    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    #[inline]
    pub fn finalize_u64_le(&self) -> u64 {
        u64::from_le_bytes(self.0.finalize().as_bytes()[..8].try_into().unwrap())
    }
}

pub fn blake3_derive_key(context: &str, material: &[u8]) -> [u8; 32] {
    blake3::derive_key(context, material)
}

/// SHAKE256 of `parts`, writing `out.len()` bytes (used by SLH-DSA in `fleetd-hooks`).
pub fn shake256(parts: &[&[u8]], out: &mut [u8]) {
    use sha3::digest::{ExtendableOutput, Update, XofReader};
    let mut h = sha3::Shake256::default();
    for p in parts {
        h.update(p);
    }
    XofReader::read(&mut h.finalize_xof(), out);
}

/// Reusable sponge buffer for repeated short SHAKE256 calls (keeps `sha3::` inside `fleetd-infra`).
#[derive(Default)]
pub struct Shake256Scratch(sha3::digest::core_api::Buffer<sha3::Shake256Core>);

impl Shake256Scratch {
    /// One-shot SHAKE256 of `input` into `out` (at most one SHAKE256 rate block, 136 bytes).
    #[inline]
    pub fn digest_block(&mut self, input: &[u8], out: &mut [u8]) {
        use sha3::digest::core_api::{ExtendableOutputCore, UpdateCore, XofReaderCore};
        let mut core = sha3::Shake256Core::default();
        self.0.digest_blocks(input, |blocks| core.update_blocks(blocks));
        let mut reader = core.finalize_xof_core(&mut self.0);
        let block = reader.read_block();
        out.copy_from_slice(&block[..out.len()]);
    }

    /// One-shot SHAKE256 of `parts` into `out` (at most one SHAKE256 rate block, 136 bytes).
    #[inline]
    pub fn digest_parts_block(&mut self, parts: &[&[u8]], out: &mut [u8]) {
        use sha3::digest::core_api::{ExtendableOutputCore, UpdateCore, XofReaderCore};
        let mut core = sha3::Shake256Core::default();
        for p in parts {
            self.0.digest_blocks(p, |blocks| core.update_blocks(blocks));
        }
        let mut reader = core.finalize_xof_core(&mut self.0);
        let block = reader.read_block();
        out.copy_from_slice(&block[..out.len()]);
    }
}

const BLAKE2B_IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

#[inline]
fn blake2b_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for (i, slot) in m.iter_mut().enumerate() {
        let off = i * 8;
        *slot = u64::from_le_bytes([
            block[off],
            block[off + 1],
            block[off + 2],
            block[off + 3],
            block[off + 4],
            block[off + 5],
            block[off + 6],
            block[off + 7],
        ]);
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2B_SIGMA {
        blake2b_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2b_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2b_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2b_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2b_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2b_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2b_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2b_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// Unkeyed RFC 7693 BLAKE2b digest (`digest_size` in `1..=64`), matching Python `hashlib.blake2b`.
pub fn blake2b(data: &[u8], digest_size: usize) -> Vec<u8> {
    assert!((1..=64).contains(&digest_size));
    let mut h = BLAKE2B_IV;
    h[0] ^= 0x0101_0000u64 ^ digest_size as u64;
    let mut buf = [0u8; 128];
    let mut buflen = 0usize;
    let mut t: u128 = 0;
    let mut rest = data;
    while !rest.is_empty() {
        let take = (128 - buflen).min(rest.len());
        buf[buflen..buflen + take].copy_from_slice(&rest[..take]);
        buflen += take;
        rest = &rest[take..];
        if buflen == 128 && !rest.is_empty() {
            t += 128;
            blake2b_compress(&mut h, &buf, t, false);
            buflen = 0;
        }
    }
    t += buflen as u128;
    for b in &mut buf[buflen..] {
        *b = 0;
    }
    blake2b_compress(&mut h, &buf, t, true);
    let mut out = Vec::with_capacity(64);
    for word in h {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(digest_size);
    out
}

pub fn blake2b_hex(data: &[u8], digest_size: usize) -> String {
    hex_encode(&blake2b(data, digest_size))
}

pub const SDK_KEY_PATH: &str = "dregg/0";

pub fn dregg_seed_key(master: &[u8; 64], path: &str) -> [u8; 32] {
    blake3_derive_key(path, master)
}

// ---------------------------------------------------------------------------
// RFC 8032 Ed25519 (`ed25519-dalek`)
// ---------------------------------------------------------------------------

/// Canonical on-curve, non-small-order Ed25519 public key (matches `keysig.valid_public_key`).
pub fn valid_public_key(public: &[u8; 32]) -> bool {
    match VerifyingKey::from_bytes(public) {
        Ok(vk) => !vk.is_weak(),
        Err(_) => false,
    }
}

pub fn ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    let sk = SigningKey::from_bytes(seed);
    sk.verifying_key().to_bytes()
}

pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let sk = SigningKey::from_bytes(seed);
    sk.sign(msg).to_bytes()
}

/// Strict RFC 8032 verification: rejects non-canonical, off-curve, and small-order keys/signatures.
pub fn ed25519_verify(public: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(public) else {
        return false;
    };
    if vk.is_weak() {
        return false;
    }
    let signature = Signature::from_bytes(sig);
    vk.verify_strict(msg, &signature).is_ok()
}

fn ssh_wire_string(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

pub fn openssh_ed25519_private(seed: &[u8; 32], public: &[u8; 32], comment: &[u8]) -> String {
    const KIND: &[u8] = b"ssh-ed25519";
    const MAGIC: &[u8] = b"openssh-key-v1\0";
    const LABEL: &str = "OPENSSH PRIVATE KEY";
    let mut public_blob = Vec::new();
    public_blob.extend_from_slice(&ssh_wire_string(KIND));
    public_blob.extend_from_slice(&ssh_wire_string(public));

    let check = u32::from_be_bytes([public[0], public[1], public[2], public[3]]).to_be_bytes();
    let mut keypair = Vec::with_capacity(64);
    keypair.extend_from_slice(seed);
    keypair.extend_from_slice(public);

    let mut section = Vec::new();
    section.extend_from_slice(&check);
    section.extend_from_slice(&check);
    section.extend_from_slice(&ssh_wire_string(KIND));
    section.extend_from_slice(&ssh_wire_string(public));
    section.extend_from_slice(&ssh_wire_string(&keypair));
    section.extend_from_slice(&ssh_wire_string(comment));
    let rem = section.len() % 8;
    if rem != 0 {
        for pad in 1..=(8 - rem) {
            section.push(pad as u8);
        }
    }

    let mut body = Vec::new();
    body.extend_from_slice(MAGIC);
    body.extend_from_slice(&ssh_wire_string(b"none"));
    body.extend_from_slice(&ssh_wire_string(b"none"));
    body.extend_from_slice(&ssh_wire_string(b""));
    body.extend_from_slice(&1u32.to_be_bytes());
    body.extend_from_slice(&ssh_wire_string(&public_blob));
    body.extend_from_slice(&ssh_wire_string(&section));

    let encoded = base64_encode(&body);
    let mut out = format!("-----BEGIN {LABEL}-----\n");
    for chunk in encoded.as_bytes().chunks(70) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {LABEL}-----\n"));
    out
}

pub fn openssh_ed25519_public_line(public: &[u8; 32]) -> String {
    let mut blob = Vec::new();
    blob.extend_from_slice(&ssh_wire_string(b"ssh-ed25519"));
    blob.extend_from_slice(&ssh_wire_string(public));
    format!("ssh-ed25519 {}", base64_encode(&blob))
}

/// Parse a fleet `<seat>.json` key file (`seed_hex` + `public_key_hex`) and derive its verified Ed25519 keypair.
pub fn derive_seat_ed25519(raw: &[u8]) -> Result<([u8; 32], [u8; 32]), String> {
    let doc: serde_json::Value = serde_json::from_slice(raw).map_err(|e| format!("parse seat key: {e}"))?;
    let seed_hex = doc
        .get("seed_hex")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "missing seed_hex".to_owned())?;
    let recorded_pub = doc
        .get("public_key_hex")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let master_vec = hex_decode_lower(&seed_hex.to_ascii_lowercase())
        .ok_or_else(|| "invalid seed_hex".to_owned())?;
    let master: [u8; 64] = master_vec
        .try_into()
        .map_err(|_| "seed_hex must be 64 bytes".to_owned())?;
    let seed = dregg_seed_key(&master, SDK_KEY_PATH);
    let public = ed25519_public_key(&seed);
    if hex_encode(&public) != recorded_pub {
        return Err("the seed does not derive the recorded public key".to_owned());
    }
    Ok((seed, public))
}


/// SHA-1 of `data`, lowercase hex.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let (blocks, _rest) = msg.as_chunks::<64>();
    for block in blocks {
        let mut w = [0u32; 80];
        let (words, _) = block.as_chunks::<4>();
        for (i, word) in words.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// SHA-1 of `data`, lowercase hex.
pub fn sha1_hex(data: &[u8]) -> String {
    hex_encode(&sha1(data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_running_matches_one_shot_over_pieces() {
        let mut running = Sha256Running::new();
        running.update(b"ab");
        running.update(b"c");
        assert_eq!(running.hexdigest(), sha256_hex(b"abc"));
        assert_eq!(
            running.hexdigest(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        running.update(b"!");
        assert_eq!(running.hexdigest(), sha256_hex(b"abc!"));
        assert_eq!(running.finalize_bytes(), sha256(&[b"abc!"]));
    }

    /// Every length around a block's end, cut anywhere and written down at the cut, is the digest `sha2` makes in one go.
    #[test]
    fn sha256_running_goes_on_from_a_written_state() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 31 % 251) as u8).collect();
        for len in (0..200).chain([4_095, 4_096, 4_097, 10_000]) {
            for cut in [0, 1, 55, 56, 63, 64, 65, len / 2, len] {
                let cut = cut.min(len);
                let mut run = Sha256Running::new();
                run.update(&data[..cut]);
                let mut run: Sha256Running = serde_json::from_str(&serde_json::to_string(&run).unwrap()).unwrap();
                run.update(&data[cut..len]);
                assert_eq!(run.hexdigest(), sha256_hex(&data[..len]), "{len} bytes cut at {cut}");
            }
        }
        for bad in ["[[1,2],\"\",0]", "[[1,2,3,4,5,6,7,8],\"\",1]", "[[1,2,3,4,5,6,7,8],\"0g\",1]"] {
            assert!(serde_json::from_str::<Sha256Running>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sha1_matches_standard_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    fn assert_rfc8032_vector(seed_hex: &str, pk_hex: &str, msg_hex: &str, sig_hex: &str) {
        let seed: [u8; 32] = hex_decode_lower(seed_hex).unwrap().try_into().unwrap();
        let msg = hex_decode_lower(msg_hex).unwrap();
        let pk = ed25519_public_key(&seed);
        assert_eq!(hex_encode(&pk), pk_hex);
        assert!(valid_public_key(&pk));
        let sig = ed25519_sign(&seed, &msg);
        assert_eq!(hex_encode(&sig), sig_hex);
        assert!(ed25519_verify(&pk, &msg, &sig));
        let mut flipped = msg.clone();
        flipped.push(0x01);
        assert!(!ed25519_verify(&pk, &flipped, &sig));
    }

    #[test]
    fn rfc8032_test_vectors_1_2_3() {
        // RFC 8032 Section 7.1 TEST 1 (empty message)
        assert_rfc8032_vector(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        // RFC 8032 Section 7.1 TEST 2 (1-byte message 0x72)
        assert_rfc8032_vector(
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        );
        // RFC 8032 Section 7.1 TEST 3 (2-byte message 0xaf82)
        assert_rfc8032_vector(
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac\
18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        );
    }

    #[test]
    fn rejects_small_order_public_key() {
        let mut id = [0u8; 32];
        id[0] = 1;
        assert!(!valid_public_key(&id));
    }

    #[test]
    fn blake3_empty_and_sha512_vectors() {
        assert_eq!(
            hex_encode(&blake3_hash(b"")),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha512(&[b"abc"])),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        assert_eq!(
            blake2b_hex(b"", 32),
            "0e5751c026e543b2e8ab2eb06099daa1d1e5df47778f7787faab45cdf12fe3a8"
        );
        assert_eq!(
            blake2b_hex(b"abc", 32),
            "bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319"
        );
    }

    #[test]
    fn blake2b_matches_an_independent_implementation_at_every_fleet_digest_size() {
        let corpus: [(usize, &str, &str, &str, &str); 11] = [
        (0, "1271cf25", "e4a6a0577479b2b4", "0e5751c026e543b2e8ab2eb06099daa1d1e5df47778f7787faab45cdf12fe3a8", "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce"),
        (1, "0ad83173", "94f6d9cdd1ea8248", "03170a2e7597b7b7e3d84c05391d139a62b157e78786d8c082f29dcf4c111314", "2fa3f686df876995167e7c2e5d74c4c7b6e48f8068fe0e44208344d480f7904c36963e44115fe3eb2a3ac8694c28bcb4f5a0f3276f2e79487d8219057a506e4b"),
        (3, "579c4f35", "e879c20168a0a436", "3d8c3d594928271f44aad7a04b177154806867bcf918e1549c0bc16f9da2b09b", "40a374727302d9a4769c17b5f409ff32f58aa24ff122d7603e4fda1509e919d4107a52c57570a6d94e50967aea573b11f86f473f537565c66f7039830a85d186"),
        (64, "8afdf7ad", "e4af9932b61a9077", "10d8e6d534b00939843fe9dcc4dae48cdf008f6b8b2b82b156f5404d874887f5", "2fc6e69fa26a89a5ed269092cb9b2a449a4409a7a44011eecad13d7c4b0456602d402fa5844f1a7a758136ce3d5d8d0e8b86921ffff4f692dd95bdc8e5ff0052"),
        (127, "fb77425d", "68005651c301c41e", "f2fe67ff342e21b8f45e8f2e0bcd1d9243245d50ee6c78042e9c491388791c72", "b6292669ccd38d5f01caae96ba272c76a879a45743afa0725d83b9ebb26665b731f1848c52f11972b6644f554c064fa90780dbbbf3a89d4fc31f67df3e5857ef"),
        (128, "b36f9364", "c2d13df1b6617e82", "c3582f71ebb2be66fa5dd750f80baae97554f3b015663c8be377cfcb2488c1d1", "2319e3789c47e2daa5fe807f61bec2a1a6537fa03f19ff32e87eecbfd64b7e0e8ccff439ac333b040f19b0c4ddd11a61e24ac1fe0f10a039806c5dcc0da3d115"),
        (129, "b382d211", "f667e47a6d5350a6", "f7f3c46ba2564ff4c4c162da1f5b605f9f1c4aa6a20652a9f9a337c1a2f5b9c9", "f59711d44a031d5f97a9413c065d1e614c417ede998590325f49bad2fd444d3e4418be19aec4e11449ac1a57207898bc57d76a1bcf3566292c20c683a5c4648f"),
        (255, "6e8193d3", "94beba09a14b35a2", "d9ef0fc521b4266d16df662bec231bc2ec3989e7adeaf63169c295dc239dbbea", "fe2c02da499516b0e9fb2dd70c49eb3629039f632e20a880946fb7bc97a7ab09deb7d48774d7f0648141c9d9ede19ae6e0dbf07863a128cf4b00195f0f179f74"),
        (256, "1b87e177", "511a778d539d7a3c", "582f782226018ec33076bd8d1c42413530ac7e1126260ffc0f306ba3befc3f24", "93463ac058b6163eb43be3f5bb32b28541498f4e3366f1effe253ad44e1e076e41c3616046027c82a7124f8f4746668ad10b12e8e25a95ac8f3151df01cd5a93"),
        (257, "9c4dbe34", "87bc532d670693b6", "227e15ed64ee8e93eb7bc53828f76eed974f2c4ab1408c3d08f212b7f8d69904", "9ca40e2ddee9436dbbd08efc65dbaf4870059f5eb3d76efd20241ae5bf13c60f250b882ea5c564838257a3fc95c496819ace2c6490b55b268535208dfc31822c"),
        (1000, "1c9d5d67", "669ca836a838577f", "b372d0608f720c8c3dd41e9c8eecb10143b41abe520b616607e754bf79c08331", "c11e1c0340bd7e5a1b275f1230c962fad215ecb1391486e74e31b960a2f2996381a5fad092da06841d5f26e38f6ecfeaf441acbcd1c2de61aef121e7927175f5"),
        ];
        for (n, d4, d8, d32, d64) in corpus {
            let data: Vec<u8> = (0..n).map(|i| (i % 251) as u8).collect();
            assert_eq!(blake2b_hex(&data, 4), d4, "len {n} size 4");
            assert_eq!(blake2b_hex(&data, 8), d8, "len {n} size 8");
            assert_eq!(blake2b_hex(&data, 32), d32, "len {n} size 32");
            assert_eq!(blake2b_hex(&data, 64), d64, "len {n} size 64");
        }
    }

    #[test]
    fn lower_hex_and_full_sha_enforce_length_and_lowercase() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(is_lower_hex(sha1, 40));
        assert!(!is_lower_hex(&sha1.to_ascii_uppercase(), 40));
        assert!(!is_lower_hex("0123456g", 8));
        assert!(is_lower_hex_range("abcdef0", 7, 40));
        assert!(!is_lower_hex_range("abcdef", 7, 40));
        assert!(!is_lower_hex_range("Abcdef0", 7, 40));
        assert!(is_full_sha(sha1));
        assert!(is_full_sha(sha256));
        assert!(!is_full_sha(&sha1[..39]));
        assert!(!is_full_sha(&sha256[..63]));
        assert!(!is_full_sha(&sha1.to_ascii_uppercase()));
    }

    #[test]
    fn full_oid_rejects_null_and_uppercase_and_abbreviated() {
        let sha1 = "ab".repeat(20);
        let sha256 = "cd".repeat(32);
        assert!(is_full_oid(&sha1), "valid sha1");
        assert!(is_full_oid(&sha256), "valid sha256");
        assert!(!is_full_oid(&"0".repeat(40)), "null sha1");
        assert!(!is_full_oid(&"0".repeat(64)), "null sha256");
        assert!(!is_full_oid(&sha1.to_ascii_uppercase()), "uppercase hex");
        assert!(!is_full_oid("abcd"), "abbreviated oid");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod hardening_w3_tests {
    use super::*;
    use std::io;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let dir = std::env::temp_dir().join(format!("fleet-infra-w3-crypto-{suffix}"));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sha256_file_refuses_fifo_and_non_regular_files_while_following_regular_symlinks() {
        let scratch = Scratch::new();
        let fifo = scratch.0.join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        let fifo_arg = fifo.clone();
        let handle = thread::spawn(move || {
            let _ = tx.send(sha256_file(&fifo_arg).map_err(|e| e.kind()));
        });
        let got = rx
            // The event is the answer arriving; `crate::testwait::patience` is that one limit, never a guess at 2 s.
            .recv_timeout(crate::testwait::patience())
            .expect("sha256_file must not block on a FIFO");
        let _ = handle.join();
        assert_eq!(got, Err(io::ErrorKind::InvalidInput));

        assert_eq!(
            sha256_file(&scratch.0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            sha256_file(Path::new("/dev/null")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let reg = scratch.0.join("reg");
        let sym = scratch.0.join("sym");
        std::fs::write(&reg, b"abc").unwrap();
        symlink(&reg, &sym).unwrap();
        assert_eq!(sha256_file(&sym).unwrap(), sha256_hex(b"abc"));
    }
}
