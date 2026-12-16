//! SLH-DSA verification (NIST FIPS 205, the SHAKE parameter sets, pure signing with a context string): the check a
//! notary log's signed heads and its witness's countersignatures are read under (gen3 `fleetd/notaryread.py` handed them to
//! the notary core's `dregg_sig.verify`, a Python binding of dregg-sig-core's `fips205.rs`). Verification only: fleet signs
//! nothing with it. SHAKE256 is the vetted `sha3` crate's; the hypertree, WOTS+ and FORS walks below are FIPS 205
//! Algorithms 4-8, 11, 17 and 20 over it, proven against vectors dregg-sig itself signed
//! (fleetd-infra tests/slhdsa_vectors.json).

use sha3::digest::{ExtendableOutput, Update, XofReader};
use sha3::Shake256;

/// One SHAKE parameter set (FIPS 205 Table 2): n, h, d, h', a, k, m. lg_w is 4 for every set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Param {
    pub n: usize,
    pub h: usize,
    pub d: usize,
    pub hp: usize,
    pub a: usize,
    pub k: usize,
    pub m: usize,
}

/// The set a name names, as dregg-sig spells them: `128s` or `SLH-DSA-SHAKE-128s`, and so on.
pub fn param(name: &str) -> Option<Param> {
    let short = name.strip_prefix("SLH-DSA-SHAKE-").unwrap_or(name);
    let p = |n, h, d, hp, a, k, m| Param { n, h, d, hp, a, k, m };
    Some(match short {
        "128s" => p(16, 63, 7, 9, 12, 14, 30),
        "128f" => p(16, 66, 22, 3, 6, 33, 34),
        "192s" => p(24, 63, 7, 9, 14, 17, 39),
        "192f" => p(24, 66, 22, 3, 8, 33, 42),
        "256s" => p(32, 64, 8, 8, 14, 22, 47),
        "256f" => p(32, 68, 17, 4, 9, 35, 49),
        _ => return None,
    })
}

const W: usize = 16;
const LEN2: usize = 3;
const WOTS_HASH: u32 = 0;
const WOTS_PK: u32 = 1;
const TREE: u32 = 2;
const FORS_TREE: u32 = 3;
const FORS_ROOTS: u32 = 4;

impl Param {
    fn len1(&self) -> usize {
        self.n.saturating_mul(2)
    }

    fn len(&self) -> usize {
        self.len1().saturating_add(LEN2)
    }

    fn checked_sig_bytes(&self) -> Option<usize> {
        let len = self.n.checked_mul(2)?.checked_add(LEN2)?;
        let fors = self.k.checked_mul(self.a.checked_add(1)?)?.checked_mul(self.n)?;
        let ht = self.d.checked_mul(self.hp.checked_add(len)?)?.checked_mul(self.n)?;
        self.n.checked_add(fors)?.checked_add(ht)
    }

    fn is_valid(&self) -> bool {
        if !(1..=64).contains(&self.n)
            || self.d == 0
            || !(1..=31).contains(&self.hp)
            || !(1..=24).contains(&self.a)
            || self.k == 0
        {
            return false;
        }
        if self.d.checked_mul(self.hp) != Some(self.h) {
            return false;
        }
        let tree_bits = self.h - self.hp;
        if !(1..=64).contains(&tree_bits) {
            return false;
        }
        let Some(max_fors_idx) = (self.k as u64).checked_mul(1u64 << self.a) else {
            return false;
        };
        if max_fors_idx > u32::MAX as u64 {
            return false;
        }
        let Some(md_bits) = self.k.checked_mul(self.a) else {
            return false;
        };
        let Some(need_m) = md_bits
            .div_ceil(8)
            .checked_add(tree_bits.div_ceil(8))
            .and_then(|v| v.checked_add(self.hp.div_ceil(8)))
        else {
            return false;
        };
        need_m <= self.m && self.checked_sig_bytes().is_some()
    }

    /// Bytes of a signature: R, the FORS signature, then d XMSS signatures.
    pub fn sig_bytes(&self) -> usize {
        self.checked_sig_bytes().unwrap_or(usize::MAX)
    }
}

/// The 32-byte address (FIPS 205 section 4.2): layer, tree, type, then three words.
#[derive(Clone, Copy)]
struct Adrs([u8; 32]);

impl Adrs {
    fn word(&mut self, at: usize, v: u32) {
        self.0[at..at + 4].copy_from_slice(&v.to_be_bytes());
    }
    fn get(&self, at: usize) -> u32 {
        u32::from_be_bytes([self.0[at], self.0[at + 1], self.0[at + 2], self.0[at + 3]])
    }
    fn layer(&mut self, l: u32) {
        self.word(0, l);
    }
    fn tree(&mut self, t: u64) {
        self.0[4..8].fill(0);
        self.0[8..16].copy_from_slice(&t.to_be_bytes());
    }
    fn kind(&mut self, y: u32) {
        self.word(16, y);
        self.0[20..32].fill(0);
    }
    fn keypair(&mut self, i: u32) {
        self.word(20, i);
    }
    /// Chain address and tree height share a word, as do hash address and tree index.
    fn height(&mut self, i: u32) {
        self.word(24, i);
    }
    fn index(&mut self, i: u32) {
        self.word(28, i);
    }
}

/// SHAKE256 of the parts, `out.len()` bytes.
pub fn shake256(parts: &[&[u8]], out: &mut [u8]) {
    let mut h = Shake256::default();
    for p in parts {
        h.update(p);
    }
    h.finalize_xof().read(out);
}

/// F, H and T_l are one function in the SHAKE sets: SHAKE256(PK.seed || ADRS || M, 8n).
fn th(p: &Param, seed: &[u8], adrs: &Adrs, m: &[&[u8]]) -> Vec<u8> {
    let mut h = Shake256::default();
    h.update(seed);
    h.update(&adrs.0);
    for x in m {
        h.update(x);
    }
    let mut out = vec![0u8; p.n];
    h.finalize_xof().read(&mut out);
    out
}

/// Algorithm 4, base_2b: `out_len` b-bit integers from x, high bits first.
fn base_2b(x: &[u8], b: usize, out_len: usize) -> Vec<u32> {
    let (mut at, mut bits, mut total) = (0usize, 0usize, 0u64);
    let mask = (1u64 << b) - 1;
    (0..out_len)
        .map(|_| {
            while bits < b {
                total = ((total << 8) | u64::from(x.get(at).copied().unwrap_or(0))) & 0xffff_ffff;
                at += 1;
                bits += 8;
            }
            bits -= b;
            ((total >> bits) & mask) as u32
        })
        .collect()
}

/// Algorithm 8, wots_pkFromSig.
fn wots_pk(p: &Param, sig: &[u8], msg: &[u8], seed: &[u8], adrs: &mut Adrs) -> Vec<u8> {
    let mut digits = base_2b(msg, 4, p.len1());
    let csum: u32 = digits.iter().map(|d| W as u32 - 1 - d).sum::<u32>() << 4;
    digits.extend(base_2b(&(csum as u16).to_be_bytes(), 4, LEN2));
    let mut tops = Vec::with_capacity(p.len() * p.n);
    for (i, &d) in digits.iter().enumerate() {
        adrs.height(i as u32);
        let mut node = sig[i * p.n..(i + 1) * p.n].to_vec();
        for j in d..W as u32 - 1 {
            adrs.index(j);
            node = th(p, seed, adrs, &[&node]);
        }
        tops.extend_from_slice(&node);
    }
    let mut pk_adrs = *adrs;
    pk_adrs.kind(WOTS_PK);
    pk_adrs.keypair(adrs.get(20));
    th(p, seed, &pk_adrs, &[&tops])
}

/// The walk up an authentication path from a leaf at `idx` (Algorithms 11 and 17 share it).
fn climb(p: &Param, mut node: Vec<u8>, idx: u32, auth: &[u8], levels: usize, seed: &[u8], adrs: &mut Adrs) -> Vec<u8> {
    for j in 0..levels {
        adrs.height(j as u32 + 1);
        let sib = &auth[j * p.n..(j + 1) * p.n];
        let at = adrs.get(28);
        node = if (idx >> j) & 1 == 0 {
            adrs.index(at / 2);
            th(p, seed, adrs, &[&node, sib])
        } else {
            adrs.index(at.saturating_sub(1) / 2);
            th(p, seed, adrs, &[sib, &node])
        };
    }
    node
}

/// Algorithm 11, xmss_pkFromSig.
fn xmss_pk(p: &Param, idx: u32, sig: &[u8], msg: &[u8], seed: &[u8], adrs: &mut Adrs) -> Vec<u8> {
    adrs.kind(WOTS_HASH);
    adrs.keypair(idx);
    let (wots, auth) = sig.split_at(p.len() * p.n);
    let leaf = wots_pk(p, wots, msg, seed, adrs);
    adrs.kind(TREE);
    adrs.index(idx);
    climb(p, leaf, idx, auth, p.hp, seed, adrs)
}

/// Algorithm 17, fors_pkFromSig.
fn fors_pk(p: &Param, sig: &[u8], md: &[u8], seed: &[u8], adrs: &mut Adrs) -> Vec<u8> {
    let indices = base_2b(md, p.a, p.k);
    let mut roots = Vec::with_capacity(p.k * p.n);
    for (i, &idx) in indices.iter().enumerate() {
        let part = &sig[i * (p.a + 1) * p.n..(i + 1) * (p.a + 1) * p.n];
        adrs.height(0);
        adrs.index(((i as u32) << p.a) + idx);
        let leaf = th(p, seed, adrs, &[&part[..p.n]]);
        roots.extend_from_slice(&climb(p, leaf, idx, &part[p.n..], p.a, seed, adrs));
    }
    let mut pk_adrs = *adrs;
    pk_adrs.kind(FORS_ROOTS);
    pk_adrs.keypair(adrs.get(20));
    th(p, seed, &pk_adrs, &[&roots])
}

/// Algorithm 24 (slh_verify, pure): whether `sig` is `pk`'s signature of `msg` under `ctx`. A wrong length or a
/// context past 255 bytes is no signature.
pub fn verify(p: &Param, pk: &[u8], msg: &[u8], sig: &[u8], ctx: &[u8]) -> bool {
    if !p.is_valid() {
        return false;
    }
    if pk.len() != 2 * p.n || sig.len() != p.sig_bytes() || ctx.len() > 255 {
        return false;
    }
    let (seed, root) = pk.split_at(p.n);
    let (r, rest) = sig.split_at(p.n);
    let (fors, ht) = rest.split_at(p.k * (p.a + 1) * p.n);
    let mut digest = vec![0u8; p.m];
    shake256(&[r, seed, root, &[0, ctx.len() as u8], ctx, msg], &mut digest);
    let md_len = (p.k * p.a).div_ceil(8);
    let tree_bits = p.h - p.h / p.d;
    let tree_len = tree_bits.div_ceil(8);
    let leaf_bits = p.h / p.d;
    let be = |b: &[u8]| b.iter().fold(0u64, |acc, x| (acc << 8) | u64::from(*x));
    let mut idx_tree = be(&digest[md_len..md_len + tree_len]) & (u64::MAX >> (64 - tree_bits));
    let mut idx_leaf = (be(&digest[md_len + tree_len..md_len + tree_len + leaf_bits.div_ceil(8)]) & ((1 << leaf_bits) - 1)) as u32;
    let mut adrs = Adrs([0; 32]);
    adrs.tree(idx_tree);
    adrs.kind(FORS_TREE);
    adrs.keypair(idx_leaf);
    let mut node = fors_pk(p, fors, &digest[..md_len], seed, &mut adrs);
    let xmss = (p.hp + p.len()) * p.n;
    for j in 0..p.d {
        if j > 0 {
            idx_leaf = (idx_tree & ((1 << p.hp) - 1)) as u32;
            idx_tree >>= p.hp;
        }
        let mut adrs = Adrs([0; 32]);
        adrs.layer(j as u32);
        adrs.tree(idx_tree);
        node = xmss_pk(p, idx_leaf, &ht[j * xmss..(j + 1) * xmss], &node, seed, &mut adrs);
    }
    node == root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::hex_decode_lower;
    use serde_json::Value;

    fn hex(v: &Value, k: &str) -> Vec<u8> {
        hex_decode_lower(v[k].as_str().unwrap()).unwrap()
    }

    #[test]
    fn dregg_sig_signatures_verify_and_any_change_does_not() {
        let doc: Value = serde_json::from_str(include_str!("../tests/slhdsa_vectors.json")).unwrap();
        let vectors = doc["vectors"].as_array().unwrap();
        assert!(vectors.len() >= 4, "every family of sets is read");
        for v in vectors {
            let p = param(v["param"].as_str().unwrap()).unwrap();
            let (pk, msg, ctx, mut sig) = (hex(v, "pk"), hex(v, "msg"), hex(v, "ctx"), hex(v, "sig"));
            assert_eq!(sig.len(), p.sig_bytes(), "{}", v["param"]);
            assert!(verify(&p, &pk, &msg, &sig, &ctx), "{} verifies", v["param"]);
            assert!(!verify(&p, &pk, b"another message", &sig, &ctx));
            assert!(!verify(&p, &pk, &msg, &sig, b"notary-witness-v1"), "a context is part of what is signed");
            let mid = sig.len() / 2;
            sig[mid] ^= 1;
            assert!(!verify(&p, &pk, &msg, &sig, &ctx), "one flipped bit");
            assert!(!verify(&p, &pk, &msg, &sig[..mid], &ctx), "a short signature");
        }
        for s in doc["shake"].as_array().unwrap() {
            let mut out = [0u8; 32];
            shake256(&[&hex(s, "in")], &mut out);
            assert_eq!(out.to_vec(), hex(s, "out"));
        }
        assert!(param("SLH-DSA-SHAKE-128s").is_some() && param("128x").is_none());
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn verify_rejects_malformed_params_without_panicking() {
        let zero_d = Param { n: 16, h: 63, d: 0, hp: 9, a: 12, k: 14, m: 30 };
        let pk16 = vec![0u8; 32];
        let sig_zero_d = vec![0u8; zero_d.sig_bytes()];
        assert!(!verify(&zero_d, &pk16, b"msg", &sig_zero_d, b""));

        let short_m = Param { n: 16, h: 63, d: 7, hp: 9, a: 12, k: 14, m: 0 };
        let sig_short_m = vec![0u8; short_m.sig_bytes()];
        assert!(!verify(&short_m, &pk16, b"msg", &sig_short_m, b""));

        let zero_tree = Param { n: 16, h: 1, d: 1, hp: 1, a: 4, k: 1, m: 32 };
        let sig_zero_tree = vec![0u8; zero_tree.sig_bytes()];
        assert!(!verify(&zero_tree, &pk16, b"msg", &sig_zero_tree, b""));

        let huge_hp = Param { n: 16, h: 128, d: 2, hp: 64, a: 4, k: 1, m: 64 };
        let sig_huge_hp = vec![0u8; huge_hp.sig_bytes()];
        assert!(!verify(&huge_hp, &pk16, b"msg", &sig_huge_hp, b""));

        let zero_a = Param { n: 16, h: 63, d: 7, hp: 9, a: 0, k: 14, m: 30 };
        let sig_zero_a = vec![0u8; zero_a.sig_bytes()];
        assert!(!verify(&zero_a, &pk16, b"msg", &sig_zero_a, b""));

        let huge_n = Param { n: usize::MAX, h: 63, d: 7, hp: 9, a: 12, k: 14, m: 30 };
        assert!(!verify(&huge_n, &[], b"msg", &[], b""));
    }
}
