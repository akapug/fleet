//! SLH-DSA signing and verification (NIST FIPS 205, the SHAKE parameter sets, pure deterministic signing with a context
//! string): the signing and verification a notary log's heads and witness countersignatures run under (matching
//! `dregg_sig.sign` / `dregg_sig.verify`). SHAKE256 is the vetted `sha3` crate's; the hypertree, WOTS+ and FORS walks
//! below are FIPS 205 Algorithms 4-12, 14-18, 20, 22 and 24 over it, proven bit-for-bit against vectors dregg-sig
//! itself signed (`fleetd-infra tests/slhdsa_vectors.json` and deterministic `dregg_sig` keygen/sign vectors).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use sha3::digest::core_api::{Buffer, ExtendableOutputCore, UpdateCore, XofReaderCore};
use sha3::digest::{ExtendableOutput, Update, XofReader};
use sha3::{Shake256, Shake256Core};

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
const WOTS_PRF: u32 = 5;
const FORS_PRF: u32 = 6;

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

#[inline]
fn shake256_one(buf: &mut Buffer<Shake256Core>, input: &[u8], out: &mut [u8]) {
    let mut core = Shake256Core::default();
    buf.digest_blocks(input, |blocks| core.update_blocks(blocks));
    let mut reader = core.finalize_xof_core(buf);
    let block = reader.read_block();
    out.copy_from_slice(&block[..out.len()]);
}

#[inline]
fn th1_into(buf: &mut Buffer<Shake256Core>, n: usize, seed: &[u8], adrs: &Adrs, a: &[u8], out: &mut [u8]) {
    if n <= 64 && seed.len() == n && a.len() <= 64 {
        let mut inp = [0u8; 160];
        let body = n + 32;
        let end = body + a.len();
        inp[..n].copy_from_slice(seed);
        inp[n..body].copy_from_slice(&adrs.0);
        inp[body..end].copy_from_slice(a);
        shake256_one(buf, &inp[..end], &mut out[..n]);
        return;
    }
    let mut core = Shake256Core::default();
    buf.digest_blocks(seed, |blocks| core.update_blocks(blocks));
    buf.digest_blocks(&adrs.0, |blocks| core.update_blocks(blocks));
    buf.digest_blocks(a, |blocks| core.update_blocks(blocks));
    let mut reader = core.finalize_xof_core(buf);
    let block = reader.read_block();
    out[..n].copy_from_slice(&block[..n]);
}

#[inline]
fn th2_into(buf: &mut Buffer<Shake256Core>, n: usize, seed: &[u8], adrs: &Adrs, a: &[u8], b: &[u8], out: &mut [u8]) {
    let mut inp = [0u8; 224];
    let p1 = n + 32;
    let p2 = p1 + n;
    let end = p2 + n;
    inp[..n].copy_from_slice(seed);
    inp[n..p1].copy_from_slice(&adrs.0);
    inp[p1..p2].copy_from_slice(a);
    inp[p2..end].copy_from_slice(b);
    shake256_one(buf, &inp[..end], &mut out[..n]);
}

/// Algorithm 5, chain (in-place, zero heap allocations): `steps` applications of F starting from `start`.
fn chain_in_place(
    buf: &mut Buffer<Shake256Core>,
    n: usize,
    node: &mut [u8; 64],
    start: u32,
    steps: u32,
    seed: &[u8],
    adrs: &mut Adrs,
) {
    if steps == 0 {
        return;
    }
    let mut inp = [0u8; 160];
    let body = n + 32;
    let end = body + n;
    inp[..n].copy_from_slice(seed);
    inp[n..body].copy_from_slice(&adrs.0);
    inp[body..end].copy_from_slice(&node[..n]);
    for j in start..start + steps {
        inp[n + 28..body].copy_from_slice(&j.to_be_bytes());
        let mut core = Shake256Core::default();
        buf.digest_blocks(&inp[..end], |blocks| core.update_blocks(blocks));
        let mut reader = core.finalize_xof_core(buf);
        let block = reader.read_block();
        inp[body..end].copy_from_slice(&block[..n]);
    }
    adrs.index(start + steps - 1);
    node[..n].copy_from_slice(&inp[body..end]);
}

struct SignCtx<'a> {
    p: &'a Param,
    sk_seed: &'a [u8],
    seed: &'a [u8],
    buf: Buffer<Shake256Core>,
}

/// Algorithm 6, wots_pkGen (reusing caller's `tops` scratch buffer).
fn wots_pk_gen_into(ctx: &mut SignCtx<'_>, adrs: &Adrs, tops: &mut [u8], out: &mut [u8; 64]) {
    let n = ctx.p.n;
    let body = n + 32;
    let end = body + n;
    let mut sk_adrs = *adrs;
    sk_adrs.kind(WOTS_PRF);
    sk_adrs.keypair(adrs.get(20));
    let mut sk_inp = [0u8; 160];
    sk_inp[..n].copy_from_slice(ctx.seed);
    sk_inp[n..body].copy_from_slice(&sk_adrs.0);
    sk_inp[body..end].copy_from_slice(ctx.sk_seed);
    let mut ch_inp = [0u8; 160];
    ch_inp[..n].copy_from_slice(ctx.seed);
    ch_inp[n..body].copy_from_slice(&adrs.0);
    for i in 0..ctx.p.len() {
        let chain = (i as u32).to_be_bytes();
        sk_inp[n + 24..n + 28].copy_from_slice(&chain);
        shake256_one(&mut ctx.buf, &sk_inp[..end], &mut ch_inp[body..end]);
        ch_inp[n + 24..n + 28].copy_from_slice(&chain);
        for j in 0..W as u32 - 1 {
            ch_inp[n + 28..body].copy_from_slice(&j.to_be_bytes());
            let mut core = Shake256Core::default();
            ctx.buf.digest_blocks(&ch_inp[..end], |blocks| core.update_blocks(blocks));
            let mut reader = core.finalize_xof_core(&mut ctx.buf);
            let block = reader.read_block();
            ch_inp[body..end].copy_from_slice(&block[..n]);
        }
        tops[i * n..(i + 1) * n].copy_from_slice(&ch_inp[body..end]);
    }
    let mut pk_adrs = *adrs;
    pk_adrs.kind(WOTS_PK);
    pk_adrs.keypair(adrs.get(20));
    th1_into(&mut ctx.buf, n, ctx.seed, &pk_adrs, &tops[..ctx.p.len() * n], out);
}

/// Algorithm 7, wots_sign.
fn wots_sign(ctx: &mut SignCtx<'_>, msg: &[u8], adrs: &mut Adrs) -> Vec<u8> {
    let n = ctx.p.n;
    let mut digits = base_2b(msg, 4, ctx.p.len1());
    let csum: u32 = digits.iter().map(|d| W as u32 - 1 - d).sum::<u32>() << 4;
    digits.extend(base_2b(&(csum as u16).to_be_bytes(), 4, LEN2));
    let mut sk_adrs = *adrs;
    sk_adrs.kind(WOTS_PRF);
    sk_adrs.keypair(adrs.get(20));
    let mut sig = vec![0u8; ctx.p.len() * n];
    let mut node = [0u8; 64];
    for (i, &d) in digits.iter().enumerate() {
        sk_adrs.height(i as u32);
        th1_into(&mut ctx.buf, n, ctx.seed, &sk_adrs, ctx.sk_seed, &mut node);
        adrs.height(i as u32);
        chain_in_place(&mut ctx.buf, n, &mut node, 0, d, ctx.seed, adrs);
        sig[i * n..(i + 1) * n].copy_from_slice(&node[..n]);
    }
    sig
}

/// Algorithm 9, xmss_node (stack-allocated nodes + shared scratch buffer).
fn xmss_node_into(ctx: &mut SignCtx<'_>, i: u32, z: u32, adrs: &mut Adrs, tops: &mut [u8], out: &mut [u8; 64]) {
    if z == 0 {
        adrs.kind(WOTS_HASH);
        adrs.keypair(i);
        wots_pk_gen_into(ctx, adrs, tops, out);
        return;
    }
    let mut left = [0u8; 64];
    let mut right = [0u8; 64];
    xmss_node_into(ctx, 2 * i, z - 1, adrs, tops, &mut left);
    xmss_node_into(ctx, 2 * i + 1, z - 1, adrs, tops, &mut right);
    adrs.kind(TREE);
    adrs.height(z);
    adrs.index(i);
    th2_into(&mut ctx.buf, ctx.p.n, ctx.seed, adrs, &left[..ctx.p.n], &right[..ctx.p.n], out);
}

const HT_CHUNK_Z: usize = 6;

fn sign_workers(tasks: usize) -> usize {
    if tasks <= 1 {
        return 1;
    }
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(tasks)
        .min(8)
}

/// Algorithm 10, xmss_sign (given precomputed auth path bytes for this layer).
fn xmss_sign_with_auth(ctx: &mut SignCtx<'_>, msg: &[u8], idx: u32, adrs: &mut Adrs, auth: &[u8]) -> Vec<u8> {
    adrs.kind(WOTS_HASH);
    adrs.keypair(idx);
    let mut sig = wots_sign(ctx, msg, adrs);
    sig.extend_from_slice(auth);
    sig
}

enum HtAuthTask {
    /// All auth-path levels `0..small_levels` for one XMSS layer (at most `2^HT_CHUNK_Z - 1` leaves).
    Small { layer: usize, tree: u64, leaf: u32, levels: usize },
    /// One subtree of height `HT_CHUNK_Z` contributing to `(layer, j)` at chunk index `sub`.
    Chunk { layer: usize, tree: u64, j: usize, sub: usize, node_idx: u32 },
}

enum HtAuthOut {
    Small { layer: usize, bytes: Vec<u8> },
    Chunk { layer: usize, j: usize, sub: usize, node: [u8; 64] },
}

fn ht_auth_paths(ctx: &mut SignCtx<'_>, layers: &[(u64, u32)]) -> Vec<Vec<u8>> {
    let p = ctx.p;
    let small_levels = p.hp.min(HT_CHUNK_Z);
    let mut tasks = Vec::new();
    for (layer, &(tree, leaf)) in layers.iter().enumerate() {
        for j in (small_levels..p.hp).rev() {
            let k = (leaf >> j) ^ 1;
            let shift = j - HT_CHUNK_Z;
            let count = 1usize << shift;
            for sub in 0..count {
                tasks.push(HtAuthTask::Chunk {
                    layer,
                    tree,
                    j,
                    sub,
                    node_idx: (k << shift) + sub as u32,
                });
            }
        }
        if small_levels > 0 {
            tasks.push(HtAuthTask::Small { layer, tree, leaf, levels: small_levels });
        }
    }

    let run_task = |sctx: &mut SignCtx<'_>, tops: &mut [u8], task: &HtAuthTask| -> HtAuthOut {
        match *task {
            HtAuthTask::Small { layer, tree, leaf, levels } => {
                let mut adrs = Adrs([0; 32]);
                adrs.layer(layer as u32);
                adrs.tree(tree);
                let mut bytes = Vec::with_capacity(levels * p.n);
                let mut node = [0u8; 64];
                for j in 0..levels {
                    let k = (leaf >> j) ^ 1;
                    xmss_node_into(sctx, k, j as u32, &mut adrs, tops, &mut node);
                    bytes.extend_from_slice(&node[..p.n]);
                }
                HtAuthOut::Small { layer, bytes }
            }
            HtAuthTask::Chunk { layer, tree, j, sub, node_idx } => {
                let mut adrs = Adrs([0; 32]);
                adrs.layer(layer as u32);
                adrs.tree(tree);
                let mut node = [0u8; 64];
                xmss_node_into(sctx, node_idx, HT_CHUNK_Z as u32, &mut adrs, tops, &mut node);
                HtAuthOut::Chunk { layer, j, sub, node }
            }
        }
    };

    let total_leaves = (p.d as u64).saturating_mul((1u64 << p.hp) - 1);
    let workers = if total_leaves >= 64 { sign_workers(tasks.len()) } else { 1 };
    let outputs: Vec<HtAuthOut> = if workers <= 1 {
        let mut tops = vec![0u8; p.len() * p.n];
        tasks.iter().map(|t| run_task(ctx, &mut tops, t)).collect()
    } else {
        let next = AtomicUsize::new(0);
        let tasks_ref = &tasks;
        let sk_seed = ctx.sk_seed;
        let seed = ctx.seed;
        thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| {
                        let mut local = SignCtx { p, sk_seed, seed, buf: Buffer::<Shake256Core>::default() };
                        let mut tops = vec![0u8; p.len() * p.n];
                        let mut out = Vec::new();
                        loop {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            if idx >= tasks_ref.len() {
                                break;
                            }
                            out.push(run_task(&mut local, &mut tops, &tasks_ref[idx]));
                        }
                        out
                    })
                })
                .collect();
            let mut all = Vec::with_capacity(tasks_ref.len());
            for h in handles {
                match h.join() {
                    Ok(v) => all.extend(v),
                    Err(e) => std::panic::resume_unwind(e),
                }
            }
            all
        })
    };

    let mut auths = vec![vec![0u8; p.hp * p.n]; p.d];
    let mut chunks: Vec<Vec<Vec<[u8; 64]>>> = (0..p.d)
        .map(|_| {
            (small_levels..p.hp)
                .map(|j| vec![[0u8; 64]; 1usize << (j - HT_CHUNK_Z)])
                .collect()
        })
        .collect();

    for item in outputs {
        match item {
            HtAuthOut::Small { layer, bytes } => {
                auths[layer][..bytes.len()].copy_from_slice(&bytes);
            }
            HtAuthOut::Chunk { layer, j, sub, node } => {
                chunks[layer][j - small_levels][sub] = node;
            }
        }
    }

    for (layer, &(tree, leaf)) in layers.iter().enumerate() {
        let mut adrs = Adrs([0; 32]);
        adrs.layer(layer as u32);
        adrs.tree(tree);
        for j in small_levels..p.hp {
            let k = (leaf >> j) ^ 1;
            let shift = j - HT_CHUNK_Z;
            let nodes = &mut chunks[layer][j - small_levels];
            let mut count = nodes.len();
            for level in 0..shift {
                let parent_count = count / 2;
                let base_idx = k << (shift - 1 - level);
                let h = (HT_CHUNK_Z + 1 + level) as u32;
                for m in 0..parent_count {
                    adrs.kind(TREE);
                    adrs.height(h);
                    adrs.index(base_idx + m as u32);
                    let mut merged = [0u8; 64];
                    th2_into(
                        &mut ctx.buf,
                        p.n,
                        ctx.seed,
                        &adrs,
                        &nodes[2 * m][..p.n],
                        &nodes[2 * m + 1][..p.n],
                        &mut merged,
                    );
                    nodes[m] = merged;
                }
                count = parent_count;
            }
            auths[layer][j * p.n..(j + 1) * p.n].copy_from_slice(&nodes[0][..p.n]);
        }
    }
    auths
}

/// Algorithm 12, ht_sign.
fn ht_sign(ctx: &mut SignCtx<'_>, msg: &[u8], mut idx_tree: u64, mut idx_leaf: u32) -> Vec<u8> {
    let p = ctx.p;
    let mut layers = Vec::with_capacity(p.d);
    layers.push((idx_tree, idx_leaf));
    for _ in 1..p.d {
        idx_leaf = (idx_tree & ((1 << p.hp) - 1)) as u32;
        idx_tree >>= p.hp;
        layers.push((idx_tree, idx_leaf));
    }
    let auths = ht_auth_paths(ctx, &layers);
    let mut sig_ht = Vec::with_capacity(p.d * (p.hp + p.len()) * p.n);
    let mut cur_msg = msg.to_vec();
    for (j, &(tree, leaf)) in layers.iter().enumerate() {
        let mut adrs = Adrs([0; 32]);
        adrs.layer(j as u32);
        adrs.tree(tree);
        let sig_tmp = xmss_sign_with_auth(ctx, &cur_msg, leaf, &mut adrs, &auths[j]);
        sig_ht.extend_from_slice(&sig_tmp);
        if j + 1 < p.d {
            cur_msg = xmss_pk(p, leaf, &sig_tmp, &cur_msg, ctx.seed, &mut adrs);
        }
    }
    sig_ht
}

/// Algorithm 14, fors_skGen (into stack buffer).
fn fors_sk_gen_into(ctx: &mut SignCtx<'_>, adrs: &Adrs, idx: u32, out: &mut [u8; 64]) {
    let mut sk_adrs = *adrs;
    sk_adrs.kind(FORS_PRF);
    sk_adrs.keypair(adrs.get(20));
    sk_adrs.height(0);
    sk_adrs.index(idx);
    th1_into(&mut ctx.buf, ctx.p.n, ctx.seed, &sk_adrs, ctx.sk_seed, out);
}

/// Algorithm 15, fors_node (stack-allocated, zero heap allocations).
fn fors_node_into(ctx: &mut SignCtx<'_>, i: u32, z: u32, adrs: &mut Adrs, out: &mut [u8; 64]) {
    if z == 0 {
        let mut sk = [0u8; 64];
        fors_sk_gen_into(ctx, adrs, i, &mut sk);
        adrs.height(0);
        adrs.index(i);
        th1_into(&mut ctx.buf, ctx.p.n, ctx.seed, adrs, &sk[..ctx.p.n], out);
        return;
    }
    let mut left = [0u8; 64];
    let mut right = [0u8; 64];
    fors_node_into(ctx, 2 * i, z - 1, adrs, &mut left);
    fors_node_into(ctx, 2 * i + 1, z - 1, adrs, &mut right);
    adrs.height(z);
    adrs.index(i);
    th2_into(&mut ctx.buf, ctx.p.n, ctx.seed, adrs, &left[..ctx.p.n], &right[..ctx.p.n], out);
}

/// Algorithm 16, fors_sign.
fn fors_sign(ctx: &mut SignCtx<'_>, md: &[u8], adrs: &Adrs) -> Vec<u8> {
    let p = ctx.p;
    let indices = base_2b(md, p.a, p.k);
    let tree_bytes = (p.a + 1) * p.n;
    let sign_one = |sctx: &mut SignCtx<'_>, i: usize, idx: u32| -> Vec<u8> {
        let mut local_adrs = *adrs;
        let mut part = Vec::with_capacity(tree_bytes);
        let mut buf = [0u8; 64];
        let base = (i as u32) << p.a;
        fors_sk_gen_into(sctx, &local_adrs, base + idx, &mut buf);
        part.extend_from_slice(&buf[..p.n]);
        for j in 0..p.a {
            let s = (idx >> j) ^ 1;
            fors_node_into(sctx, ((i as u32) << (p.a - j)) + s, j as u32, &mut local_adrs, &mut buf);
            part.extend_from_slice(&buf[..p.n]);
        }
        part
    };

    let total_leaves = (p.k as u64).saturating_mul(1u64 << p.a);
    let workers = if total_leaves >= 4096 { sign_workers(p.k) } else { 1 };
    let mut sig = vec![0u8; p.k * tree_bytes];
    if workers <= 1 {
        for (i, &idx) in indices.iter().enumerate() {
            let part = sign_one(ctx, i, idx);
            sig[i * tree_bytes..(i + 1) * tree_bytes].copy_from_slice(&part);
        }
        return sig;
    }

    let next = AtomicUsize::new(0);
    let indices_ref = &indices;
    let sk_seed = ctx.sk_seed;
    let seed = ctx.seed;
    let parts = thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut local = SignCtx { p, sk_seed, seed, buf: Buffer::<Shake256Core>::default() };
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= indices_ref.len() {
                            break;
                        }
                        out.push((i, sign_one(&mut local, i, indices_ref[i])));
                    }
                    out
                })
            })
            .collect();
        let mut all = Vec::with_capacity(indices_ref.len());
        for h in handles {
            match h.join() {
                Ok(v) => all.extend(v),
                Err(e) => std::panic::resume_unwind(e),
            }
        }
        all
    });
    for (i, part) in parts {
        sig[i * tree_bytes..(i + 1) * tree_bytes].copy_from_slice(&part);
    }
    sig
}

/// Algorithm 22 (slh_sign, pure deterministic with `opt_rand = PK.seed`, matching `dregg_sig.sign`).
/// Returns None if `p` is invalid, `sk.len() != 4 * p.n`, or `ctx.len() > 255`.
pub fn sign(p: &Param, sk: &[u8], msg: &[u8], ctx: &[u8]) -> Option<Vec<u8>> {
    if !p.is_valid() || sk.len() != 4 * p.n || ctx.len() > 255 {
        return None;
    }
    let (sk_seed, rest) = sk.split_at(p.n);
    let (sk_prf, pk) = rest.split_at(p.n);
    let (pk_seed, pk_root) = pk.split_at(p.n);
    let mut r = vec![0u8; p.n];
    shake256(&[sk_prf, pk_seed, &[0, ctx.len() as u8], ctx, msg], &mut r);
    let mut digest = vec![0u8; p.m];
    shake256(&[&r, pk_seed, pk_root, &[0, ctx.len() as u8], ctx, msg], &mut digest);
    let md_len = (p.k * p.a).div_ceil(8);
    let tree_bits = p.h - p.h / p.d;
    let tree_len = tree_bits.div_ceil(8);
    let leaf_bits = p.h / p.d;
    let be = |b: &[u8]| b.iter().fold(0u64, |acc, x| (acc << 8) | u64::from(*x));
    let idx_tree = be(&digest[md_len..md_len + tree_len]) & (u64::MAX >> (64 - tree_bits));
    let idx_leaf = (be(&digest[md_len + tree_len..md_len + tree_len + leaf_bits.div_ceil(8)]) & ((1 << leaf_bits) - 1)) as u32;
    let mut sctx = SignCtx { p, sk_seed, seed: pk_seed, buf: Buffer::<Shake256Core>::default() };
    let mut adrs = Adrs([0; 32]);
    adrs.tree(idx_tree);
    adrs.kind(FORS_TREE);
    adrs.keypair(idx_leaf);
    let sig_fors = fors_sign(&mut sctx, &digest[..md_len], &adrs);
    let pk_fors = fors_pk(p, &sig_fors, &digest[..md_len], pk_seed, &mut adrs);
    let sig_ht = ht_sign(&mut sctx, &pk_fors, idx_tree, idx_leaf);
    let mut out = Vec::with_capacity(p.sig_bytes());
    out.extend_from_slice(&r);
    out.extend_from_slice(&sig_fors);
    out.extend_from_slice(&sig_ht);
    Some(out)
}

#[cfg(test)]
/// Algorithm 18 (slh_keygen_internal): deterministic keypair generation for tests.
fn keygen(p: &Param, sk_seed: &[u8], sk_prf: &[u8], pk_seed: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if !p.is_valid() || sk_seed.len() != p.n || sk_prf.len() != p.n || pk_seed.len() != p.n {
        return None;
    }
    let mut sctx = SignCtx { p, sk_seed, seed: pk_seed, buf: Buffer::<Shake256Core>::default() };
    let mut tops = vec![0u8; p.len() * p.n];
    let mut adrs = Adrs([0; 32]);
    adrs.layer((p.d - 1) as u32);
    let mut pk_root = [0u8; 64];
    xmss_node_into(&mut sctx, 0, p.hp as u32, &mut adrs, &mut tops, &mut pk_root);
    let mut pk = Vec::with_capacity(2 * p.n);
    pk.extend_from_slice(pk_seed);
    pk.extend_from_slice(&pk_root[..p.n]);
    let mut sk = Vec::with_capacity(4 * p.n);
    sk.extend_from_slice(sk_seed);
    sk.extend_from_slice(sk_prf);
    sk.extend_from_slice(&pk);
    Some((sk, pk))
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

    #[test]
    fn sign_and_keygen_match_dregg_sig_bit_for_bit() {
        use crate::crypto::hex_encode;
        // 128f: full keygen + sign + verify bit-for-bit against dregg_sig.
        let p_fast = param("128f").unwrap();
        let sk_seed: Vec<u8> = (1u8..=16).collect();
        let sk_prf: Vec<u8> = (101u8..=116).collect();
        let pk_seed: Vec<u8> = (201u8..=216).collect();
        let (sk_f, pk_f) = keygen(&p_fast, &sk_seed, &sk_prf, &pk_seed).unwrap();
        assert_eq!(
            hex_encode(&pk_f),
            "c9cacbcccdcecfd0d1d2d3d4d5d6d7d8074649a8847ecb828b67601ab36a9b00",
            "128f pk must match dregg_sig.keygen"
        );
        let sig_f = sign(&p_fast, &sk_f, b"hello notary", b"notary-head-v1").unwrap();
        assert_eq!(sig_f.len(), p_fast.sig_bytes());
        let mut sig_f_fp = [0u8; 32];
        shake256(&[&sig_f], &mut sig_f_fp);
        assert_eq!(
            hex_encode(&sig_f_fp),
            "55c818fcdadba3f4dcef161f2fec4cb56cfd1ff6bc8bd28f8b6bacae7fd93bf5",
            "128f sig must match dregg_sig.sign bit-for-bit"
        );
        assert!(verify(&p_fast, &pk_f, b"hello notary", &sig_f, b"notary-head-v1"));
        assert!(!verify(&p_fast, &pk_f, b"hello notarY", &sig_f, b"notary-head-v1"));

        // 128s: sign + verify bit-for-bit against dregg_sig (default production param).
        let p_small = param("128s").unwrap();
        let pk_s_root = hex_decode_lower("7f012df49249464b028a404406e84bf2").unwrap();
        let mut pk_s = Vec::with_capacity(32);
        pk_s.extend_from_slice(&pk_seed);
        pk_s.extend_from_slice(&pk_s_root);
        let mut sk_s = Vec::with_capacity(64);
        sk_s.extend_from_slice(&sk_seed);
        sk_s.extend_from_slice(&sk_prf);
        sk_s.extend_from_slice(&pk_s);
        let sig_s = sign(&p_small, &sk_s, b"hello notary", b"notary-head-v1").unwrap();
        assert_eq!(sig_s.len(), p_small.sig_bytes());
        let mut sig_s_fp = [0u8; 32];
        shake256(&[&sig_s], &mut sig_s_fp);
        assert_eq!(
            hex_encode(&sig_s_fp),
            "a01d7f1b74c67ffb29c56e00ddc8e207731d05f8eae52acf8df882052fd8d7ef",
            "128s sig must match dregg_sig.sign bit-for-bit"
        );
        assert!(verify(&p_small, &pk_s, b"hello notary", &sig_s, b"notary-head-v1"));
        assert!(!verify(&p_small, &pk_s, b"hello notarY", &sig_s, b"notary-head-v1"));

        assert!(sign(&p_fast, &[0u8; 10], b"msg", b"ctx").is_none(), "short sk refused");
        assert!(sign(&p_fast, &[0u8; 64], b"msg", &[0u8; 256]).is_none(), "oversized ctx refused");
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
