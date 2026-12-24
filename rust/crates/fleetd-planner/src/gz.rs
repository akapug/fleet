//! Bounded in-process RFC 1952 (GZIP) + RFC 1951 (DEFLATE) rolling-tail decompressor.
//!
//! Used by `moneyread` to inspect compressed Devin CLI `.log.gz` files without spawning `gzip -dc`
//! (eliminating subprocess churn and child `wchar` rollup into the daemon's `/proc/io`) and without
//! buffering up to `DEVIN_GZ_MAX` (64 MiB) of uncompressed output in RAM: a single ring buffer sized
//! `max(tail_bytes, 32 KiB)` serves as both the DEFLATE sliding window and the rolling tail.

/// RFC 1952 §2.3.1 GZIP identification bytes and compression method (DEFLATE = 8).
const GZIP_ID1: u8 = 0x1f;
const GZIP_ID2: u8 = 0x8b;
const GZIP_CM_DEFLATE: u8 = 8;
/// RFC 1952 §2.3.1 GZIP header flag bits.
const GZIP_FLAG_FHCRC: u8 = 0x02;
const GZIP_FLAG_FEXTRA: u8 = 0x04;
const GZIP_FLAG_FNAME: u8 = 0x08;
const GZIP_FLAG_FCOMMENT: u8 = 0x10;
const GZIP_FLAG_RESERVED: u8 = 0xe0;
/// RFC 1952 §2.3.1 fixed header (10 B) and trailer (CRC32 + ISIZE = 8 B) lengths.
const GZIP_FIXED_HEADER_SKIP: usize = 6;
/// RFC 1951 §3.2.5 maximum LZ77 back-reference distance (32 KiB).
const DEFLATE_WINDOW_SIZE: usize = 32_768;
/// RFC 1951 §3.2.2 maximum Huffman code length (15 bits) and 9-bit primary decode lookup table.
const HUFF_MAX_BITS: usize = 15;
const HUFF_FAST_BITS: usize = 9;
const HUFF_FAST_SIZE: usize = 1 << HUFF_FAST_BITS;
const HUFF_FAST_MASK: u64 = (HUFF_FAST_SIZE - 1) as u64;
const HUFF_CL_MAX_BITS: usize = 7;
/// RFC 1951 §3.2.7 dynamic block header bases and bounds.
const HLIT_BASE: usize = 257;
const HLIT_MAX: usize = 286;
const HDIST_BASE: usize = 1;
const HDIST_MAX: usize = 30;
const HCLEN_BASE: usize = 4;
const CL_ALPHABET_LEN: usize = 19;
const FIXED_LITLEN_COUNT: usize = 288;
const FIXED_DIST_COUNT: usize = 32;
const EOB_SYM: u16 = 256;
const LEN_SYM_FIRST: u16 = 257;
const LEN_SYM_LAST: u16 = 285;
const DIST_SYM_LAST: u16 = 29;
const BIT_REFILL_THRESHOLD: u32 = 56;
/// IEEE 802.3 / RFC 1952 CRC32 reflected polynomial.
const CRC32_POLY: u32 = 0xedb8_8320;
const CRC32_TABLE: [u32; 256] = make_crc32_table();

/// RFC 1951 §3.2.7 code-length alphabet permutation order.
const CL_ORDER: [usize; CL_ALPHABET_LEN] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// RFC 1951 §3.2.5 length base values and extra bit counts for symbols 257..=285.
const LEN_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// RFC 1951 §3.2.5 distance base values and extra bit counts for symbols 0..=29.
const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ CRC32_POLY } else { crc >> 1 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xff) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    crc
}

fn crc32_slice(bytes: &[u8]) -> u32 {
    !crc32_update(!0u32, bytes)
}

fn reverse_bits(mut code: u32, bits: usize) -> usize {
    let mut rev = 0usize;
    for _ in 0..bits {
        rev = (rev << 1) | ((code & 1) as usize);
        code >>= 1;
    }
    rev
}

struct BitReader<'a> {
    input: &'a [u8],
    pos: usize,
    bit_buf: u64,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0, bit_buf: 0, bit_cnt: 0 }
    }

    #[inline]
    fn refill(&mut self) {
        while self.bit_cnt <= BIT_REFILL_THRESHOLD && self.pos < self.input.len() {
            self.bit_buf |= u64::from(self.input[self.pos]) << self.bit_cnt;
            self.bit_cnt += 8;
            self.pos += 1;
        }
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, &'static str> {
        if n == 0 {
            return Ok(0);
        }
        self.refill();
        if self.bit_cnt < n {
            return Err("truncated deflate stream");
        }
        let mask = (1u64 << n) - 1;
        let val = (self.bit_buf & mask) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Ok(val)
    }

    fn align_and_rewind(&mut self) {
        let pad = self.bit_cnt & 7;
        self.bit_buf >>= pad;
        self.bit_cnt -= pad;
        let whole_bytes = (self.bit_cnt / 8) as usize;
        self.pos -= whole_bytes;
        self.bit_buf = 0;
        self.bit_cnt = 0;
    }

    fn read_exact_slice(&mut self, len: usize) -> Result<&'a [u8], &'static str> {
        let end = self.pos.checked_add(len).filter(|&e| e <= self.input.len()).ok_or("truncated gzip stream")?;
        let slice = &self.input[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, &'static str> {
        Ok(self.read_exact_slice(1)?[0])
    }

    fn read_u16_le(&mut self) -> Result<u16, &'static str> {
        let b = self.read_exact_slice(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32_le(&mut self) -> Result<u32, &'static str> {
        let b = self.read_exact_slice(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn skip_cstring(&mut self) -> Result<(), &'static str> {
        while self.pos < self.input.len() {
            let b = self.input[self.pos];
            self.pos += 1;
            if b == 0 {
                return Ok(());
            }
        }
        Err("unterminated gzip header string")
    }
}

struct HuffmanTree {
    fast: [(u16, u8); HUFF_FAST_SIZE],
    count: [u16; HUFF_MAX_BITS + 1],
    first_code: [u32; HUFF_MAX_BITS + 1],
    first_sym: [u16; HUFF_MAX_BITS + 1],
    symbols: Vec<u16>,
    max_len: usize,
}

impl HuffmanTree {
    fn build(lengths: &[u8], max_bits: usize, allow_empty: bool) -> Result<Self, &'static str> {
        let mut count = [0u16; HUFF_MAX_BITS + 1];
        let mut total = 0usize;
        let mut max_len = 0usize;
        for &len in lengths {
            let l = usize::from(len);
            if l > max_bits {
                return Err("huffman code length exceeds max");
            }
            if l > 0 {
                count[l] += 1;
                total += 1;
                max_len = max_len.max(l);
            }
        }
        if total == 0 {
            if allow_empty {
                return Ok(Self {
                    fast: [(0, 0); HUFF_FAST_SIZE],
                    count,
                    first_code: [0; HUFF_MAX_BITS + 1],
                    first_sym: [0; HUFF_MAX_BITS + 1],
                    symbols: Vec::new(),
                    max_len: 0,
                });
            }
            return Err("empty huffman tree");
        }
        let mut left = 1i32;
        for &c in &count[1..=max_bits] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err("oversubscribed huffman tree");
            }
        }
        if left > 0 && !(total == 1 && count[1] == 1) {
            return Err("incomplete huffman tree");
        }

        let mut first_code = [0u32; HUFF_MAX_BITS + 1];
        let mut first_sym = [0u16; HUFF_MAX_BITS + 1];
        let mut code = 0u32;
        let mut sym_off = 0u16;
        for l in 1..=max_bits {
            code <<= 1;
            first_code[l] = code;
            first_sym[l] = sym_off;
            code += u32::from(count[l]);
            sym_off += count[l];
        }

        let mut next_sym = first_sym;
        let mut next_code = first_code;
        let mut symbols = vec![0u16; total];
        let mut fast = [(0u16, 0u8); HUFF_FAST_SIZE];
        for (sym, &len) in lengths.iter().enumerate() {
            let l = usize::from(len);
            if l == 0 {
                continue;
            }
            let sym_u16 = sym as u16;
            let idx = usize::from(next_sym[l]);
            next_sym[l] += 1;
            symbols[idx] = sym_u16;
            let c = next_code[l];
            next_code[l] += 1;
            if l <= HUFF_FAST_BITS {
                let rev = reverse_bits(c, l);
                let step = 1usize << l;
                let mut slot = rev;
                while slot < HUFF_FAST_SIZE {
                    fast[slot] = (sym_u16, len);
                    slot += step;
                }
            }
        }
        Ok(Self { fast, count, first_code, first_sym, symbols, max_len })
    }

    #[inline]
    fn decode(&self, bits: &mut BitReader<'_>) -> Result<u16, &'static str> {
        if self.symbols.is_empty() {
            return Err("symbol in empty huffman tree");
        }
        bits.refill();
        let (sym, len) = self.fast[(bits.bit_buf & HUFF_FAST_MASK) as usize];
        if len != 0 {
            let need = u32::from(len);
            if bits.bit_cnt < need {
                return Err("truncated huffman code");
            }
            bits.bit_buf >>= need;
            bits.bit_cnt -= need;
            return Ok(sym);
        }
        let mut code = 0u32;
        for l in 1..=self.max_len {
            code = (code << 1) | bits.read_bits(1)?;
            let count = u32::from(self.count[l]);
            if count > 0 && code >= self.first_code[l] {
                let delta = code - self.first_code[l];
                if delta < count {
                    let idx = usize::from(self.first_sym[l]) + delta as usize;
                    return Ok(self.symbols[idx]);
                }
            }
        }
        Err("invalid huffman code")
    }
}

fn fixed_trees() -> Result<(HuffmanTree, HuffmanTree), &'static str> {
    let mut litlen = [0u8; FIXED_LITLEN_COUNT];
    litlen[..=143].fill(8);
    litlen[144..=255].fill(9);
    litlen[256..=279].fill(7);
    litlen[280..=287].fill(8);
    let dist = [5u8; FIXED_DIST_COUNT];
    Ok((
        HuffmanTree::build(&litlen, HUFF_MAX_BITS, false)?,
        HuffmanTree::build(&dist, HUFF_MAX_BITS, false)?,
    ))
}

fn dynamic_trees(bits: &mut BitReader<'_>) -> Result<(HuffmanTree, HuffmanTree), &'static str> {
    let hlit = bits.read_bits(5)? as usize + HLIT_BASE;
    let hdist = bits.read_bits(5)? as usize + HDIST_BASE;
    let hclen = bits.read_bits(4)? as usize + HCLEN_BASE;
    if hlit > HLIT_MAX || hdist > HDIST_MAX {
        return Err("invalid dynamic huffman header");
    }
    let mut cl_lengths = [0u8; CL_ALPHABET_LEN];
    for &slot in CL_ORDER.iter().take(hclen) {
        cl_lengths[slot] = bits.read_bits(3)? as u8;
    }
    let cl_tree = HuffmanTree::build(&cl_lengths, HUFF_CL_MAX_BITS, false)?;

    let want = hlit + hdist;
    let mut all = Vec::with_capacity(want);
    while all.len() < want {
        let sym = cl_tree.decode(bits)?;
        match sym {
            0..=15 => all.push(sym as u8),
            16 => {
                let prev = *all.last().ok_or("repeat without previous code length")?;
                let rep = bits.read_bits(2)? as usize + 3;
                if all.len() + rep > want {
                    return Err("code length repeat overflow");
                }
                all.resize(all.len() + rep, prev);
            }
            17 => {
                let rep = bits.read_bits(3)? as usize + 3;
                if all.len() + rep > want {
                    return Err("zero code length repeat overflow");
                }
                all.resize(all.len() + rep, 0);
            }
            18 => {
                let rep = bits.read_bits(7)? as usize + 11;
                if all.len() + rep > want {
                    return Err("long zero code length repeat overflow");
                }
                all.resize(all.len() + rep, 0);
            }
            _ => return Err("invalid code length symbol"),
        }
    }
    if all[usize::from(EOB_SYM)] == 0 {
        return Err("missing end-of-block code");
    }
    let litlen = HuffmanTree::build(&all[..hlit], HUFF_MAX_BITS, false)?;
    let dist = HuffmanTree::build(&all[hlit..], HUFF_MAX_BITS, true)?;
    Ok((litlen, dist))
}

struct RollingTail {
    buf: Vec<u8>,
    cap: usize,
    write_pos: usize,
    wrapped: bool,
    total_out: usize,
    max_total: usize,
    member_out: u64,
    member_crc: u32,
}

impl RollingTail {
    fn new(tail_bytes: usize, max_total: usize) -> Self {
        let cap = tail_bytes.max(DEFLATE_WINDOW_SIZE);
        Self {
            buf: Vec::new(),
            cap,
            write_pos: 0,
            wrapped: false,
            total_out: 0,
            max_total,
            member_out: 0,
            member_crc: !0u32,
        }
    }

    fn start_member(&mut self) {
        self.member_out = 0;
        self.member_crc = !0u32;
    }

    fn finish_member(&self) -> (u32, u32) {
        (!self.member_crc, self.member_out as u32)
    }

    #[inline]
    fn push_byte(&mut self, b: u8) -> Result<(), &'static str> {
        if self.total_out >= self.max_total {
            return Err("decompressed gzip exceeds bound");
        }
        self.total_out += 1;
        self.member_out += 1;
        self.member_crc = (self.member_crc >> 8) ^ CRC32_TABLE[((self.member_crc ^ u32::from(b)) & 0xff) as usize];
        if !self.wrapped {
            self.buf.push(b);
            if self.buf.len() == self.cap {
                self.wrapped = true;
                self.write_pos = 0;
            }
        } else {
            self.buf[self.write_pos] = b;
            self.write_pos += 1;
            if self.write_pos == self.cap {
                self.write_pos = 0;
            }
        }
        Ok(())
    }

    fn push_slice(&mut self, data: &[u8]) -> Result<(), &'static str> {
        if self.total_out.checked_add(data.len()).is_none_or(|n| n > self.max_total) {
            return Err("decompressed gzip exceeds bound");
        }
        self.total_out += data.len();
        self.member_out += data.len() as u64;
        self.member_crc = crc32_update(self.member_crc, data);
        for &b in data {
            if !self.wrapped {
                self.buf.push(b);
                if self.buf.len() == self.cap {
                    self.wrapped = true;
                    self.write_pos = 0;
                }
            } else {
                self.buf[self.write_pos] = b;
                self.write_pos += 1;
                if self.write_pos == self.cap {
                    self.write_pos = 0;
                }
            }
        }
        Ok(())
    }

    fn copy_from_window(&mut self, dist: usize, len: usize) -> Result<(), &'static str> {
        if dist == 0 || dist > DEFLATE_WINDOW_SIZE || (dist as u64) > self.member_out {
            return Err("invalid deflate back-reference distance");
        }
        if self.total_out.checked_add(len).is_none_or(|n| n > self.max_total) {
            return Err("decompressed gzip exceeds bound");
        }
        for _ in 0..len {
            let cur = if self.wrapped { self.write_pos } else { self.buf.len() };
            let src = if cur >= dist { cur - dist } else { self.cap - (dist - cur) };
            let b = self.buf[src];
            self.total_out += 1;
            self.member_out += 1;
            self.member_crc = (self.member_crc >> 8) ^ CRC32_TABLE[((self.member_crc ^ u32::from(b)) & 0xff) as usize];
            if !self.wrapped {
                self.buf.push(b);
                if self.buf.len() == self.cap {
                    self.wrapped = true;
                    self.write_pos = 0;
                }
            } else {
                self.buf[self.write_pos] = b;
                self.write_pos += 1;
                if self.write_pos == self.cap {
                    self.write_pos = 0;
                }
            }
        }
        Ok(())
    }

    fn into_tail(self, tail_bytes: usize) -> Vec<u8> {
        if tail_bytes == 0 || self.buf.is_empty() {
            return Vec::new();
        }
        if !self.wrapped {
            let keep = tail_bytes.min(self.buf.len());
            return self.buf[self.buf.len() - keep..].to_vec();
        }
        let keep = tail_bytes.min(self.cap);
        let mut out = Vec::with_capacity(keep);
        if keep <= self.write_pos {
            out.extend_from_slice(&self.buf[self.write_pos - keep..self.write_pos]);
        } else {
            let from_end = keep - self.write_pos;
            out.extend_from_slice(&self.buf[self.cap - from_end..]);
            out.extend_from_slice(&self.buf[..self.write_pos]);
        }
        out
    }
}

fn inflate_block(
    bits: &mut BitReader<'_>,
    litlen: &HuffmanTree,
    dist_tree: &HuffmanTree,
    out: &mut RollingTail,
) -> Result<(), &'static str> {
    loop {
        let sym = litlen.decode(bits)?;
        if sym < EOB_SYM {
            out.push_byte(sym as u8)?;
        } else if sym == EOB_SYM {
            return Ok(());
        } else if (LEN_SYM_FIRST..=LEN_SYM_LAST).contains(&sym) {
            let idx = usize::from(sym - LEN_SYM_FIRST);
            let len = LEN_BASE[idx] + bits.read_bits(LEN_EXTRA[idx])? as usize;
            let dsym = dist_tree.decode(bits)?;
            if dsym > DIST_SYM_LAST {
                return Err("invalid deflate distance symbol");
            }
            let didx = usize::from(dsym);
            let dist = DIST_BASE[didx] + bits.read_bits(DIST_EXTRA[didx])? as usize;
            out.copy_from_window(dist, len)?;
        } else {
            return Err("invalid deflate literal/length symbol");
        }
    }
}

fn parse_gzip_header(reader: &mut BitReader<'_>) -> Result<(), &'static str> {
    let start = reader.pos;
    if reader.read_u8()? != GZIP_ID1 || reader.read_u8()? != GZIP_ID2 {
        return Err("invalid gzip magic");
    }
    if reader.read_u8()? != GZIP_CM_DEFLATE {
        return Err("unsupported gzip compression method");
    }
    let flg = reader.read_u8()?;
    if flg & GZIP_FLAG_RESERVED != 0 {
        return Err("reserved gzip header flags set");
    }
    // Skip MTIME (4), XFL (1), OS (1).
    let _ = reader.read_exact_slice(GZIP_FIXED_HEADER_SKIP)?;
    if flg & GZIP_FLAG_FEXTRA != 0 {
        let xlen = usize::from(reader.read_u16_le()?);
        let _ = reader.read_exact_slice(xlen)?;
    }
    if flg & GZIP_FLAG_FNAME != 0 {
        reader.skip_cstring()?;
    }
    if flg & GZIP_FLAG_FCOMMENT != 0 {
        reader.skip_cstring()?;
    }
    if flg & GZIP_FLAG_FHCRC != 0 {
        let hdr_crc = (crc32_slice(&reader.input[start..reader.pos]) & 0xffff) as u16;
        let expected = reader.read_u16_le()?;
        if hdr_crc != expected {
            return Err("gzip header crc mismatch");
        }
    }
    Ok(())
}

/// Decompress one or more concatenated RFC 1952 GZIP members from `input`, enforcing an upper bound
/// of `max_decompressed` total uncompressed bytes and returning only the last `tail_bytes`.
/// Fails closed on corrupt headers, malformed DEFLATE streams, CRC32/ISIZE mismatches, trailing
/// non-gzip garbage, or decompressed output exceeding `max_decompressed`.
pub(crate) fn decompress_tail(
    input: &[u8],
    tail_bytes: usize,
    max_decompressed: usize,
) -> Result<Vec<u8>, &'static str> {
    if input.is_empty() {
        return Err("empty gzip input");
    }
    let mut reader = BitReader::new(input);
    let mut out = RollingTail::new(tail_bytes, max_decompressed);
    while reader.pos < input.len() {
        parse_gzip_header(&mut reader)?;
        out.start_member();
        loop {
            let bfinal = reader.read_bits(1)?;
            let btype = reader.read_bits(2)?;
            match btype {
                0 => {
                    reader.align_and_rewind();
                    let len = reader.read_u16_le()?;
                    let nlen = reader.read_u16_le()?;
                    if len != !nlen {
                        return Err("stored deflate block length mismatch");
                    }
                    let slice = reader.read_exact_slice(usize::from(len))?;
                    out.push_slice(slice)?;
                }
                1 => {
                    let (litlen, dist) = fixed_trees()?;
                    inflate_block(&mut reader, &litlen, &dist, &mut out)?;
                }
                2 => {
                    let (litlen, dist) = dynamic_trees(&mut reader)?;
                    inflate_block(&mut reader, &litlen, &dist, &mut out)?;
                }
                _ => return Err("invalid deflate block type"),
            }
            if bfinal != 0 {
                break;
            }
        }
        reader.align_and_rewind();
        let expected_crc = reader.read_u32_le()?;
        let expected_isize = reader.read_u32_le()?;
        let (actual_crc, actual_isize) = out.finish_member();
        if actual_crc != expected_crc || actual_isize != expected_isize {
            return Err("gzip trailer crc/isize mismatch");
        }
    }
    Ok(out.into_tail(tail_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn gzip_with_args(input: &[u8], args: &[&str]) -> Vec<u8> {
        let mut child = Command::new("gzip")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn gzip");
        child.stdin.take().unwrap().write_all(input).expect("feed gzip");
        let out = child.wait_with_output().expect("wait gzip");
        assert!(out.status.success(), "gzip failed");
        out.stdout
    }

    #[test]
    fn decompresses_empty_stored_fixed_dynamic_and_multimember_streams() {
        // Empty payload
        let gz_empty = gzip_with_args(b"", &["-c"]);
        assert_eq!(decompress_tail(&gz_empty, 1024, 1024).unwrap(), b"");

        // Stored / low-compression (-0 / -1) and high-compression (-9) payloads
        let mut payload = Vec::new();
        for i in 0..4_000usize {
            payload.extend_from_slice(format!("line-{i:05} repeated_token_aaaaaaaaaa xyz\n").as_bytes());
        }
        for flag in ["-1", "-6", "-9"] {
            let gz = gzip_with_args(&payload, &["-c", flag]);
            let full = decompress_tail(&gz, payload.len(), payload.len()).unwrap();
            assert_eq!(full, payload, "mismatch for gzip {flag}");
            let tail = decompress_tail(&gz, 4096, payload.len()).unwrap();
            assert_eq!(tail, &payload[payload.len() - 4096..], "tail mismatch for gzip {flag}");
        }

        // Multi-member concatenated stream
        let mut multi = gzip_with_args(b"first-member\n", &["-c"]);
        multi.extend_from_slice(&gzip_with_args(b"second-member\n", &["-c"]));
        assert_eq!(decompress_tail(&multi, 1024, 1024).unwrap(), b"first-member\nsecond-member\n");

        // Header with FEXTRA, FNAME, FCOMMENT, FHCRC and a stored DEFLATE block (BTYPE=0)
        let msg = b"hello stored block!";
        let mut raw = vec![GZIP_ID1, GZIP_ID2, GZIP_CM_DEFLATE, GZIP_FLAG_FEXTRA | GZIP_FLAG_FNAME | GZIP_FLAG_FCOMMENT | GZIP_FLAG_FHCRC];
        raw.extend_from_slice(&[0, 0, 0, 0, 0, 3]); // MTIME, XFL, OS
        raw.extend_from_slice(&2u16.to_le_bytes());
        raw.extend_from_slice(b"EX"); // FEXTRA
        raw.extend_from_slice(b"test.log\0"); // FNAME
        raw.extend_from_slice(b"comment\0"); // FCOMMENT
        let hcrc = (crc32_slice(&raw) & 0xffff) as u16;
        raw.extend_from_slice(&hcrc.to_le_bytes()); // FHCRC
        raw.push(0x01); // BFINAL=1, BTYPE=00 (stored)
        let len = u16::try_from(msg.len()).expect("short test message");
        raw.extend_from_slice(&len.to_le_bytes());
        raw.extend_from_slice(&(!len).to_le_bytes());
        raw.extend_from_slice(msg);
        raw.extend_from_slice(&crc32_slice(msg).to_le_bytes());
        raw.extend_from_slice(&u32::try_from(msg.len()).expect("short test message").to_le_bytes());
        assert_eq!(decompress_tail(&raw, 64, 64).unwrap(), msg);
    }

    #[test]
    fn fails_closed_on_corrupt_and_oversized_streams() {
        assert!(decompress_tail(b"", 1024, 1024).is_err());
        assert!(decompress_tail(b"not gzip at all", 1024, 1024).is_err());

        let valid = gzip_with_args(b"hello world\n", &["-c"]);
        // Truncated
        assert!(decompress_tail(&valid[..valid.len() - 1], 1024, 1024).is_err());
        // Corrupt CRC
        let mut bad_crc = valid.clone();
        let idx = bad_crc.len() - 6;
        bad_crc[idx] ^= 0x01;
        assert!(decompress_tail(&bad_crc, 1024, 1024).is_err());
        // Trailing garbage after valid member
        let mut trailing = valid.clone();
        trailing.extend_from_slice(b"junk");
        assert!(decompress_tail(&trailing, 1024, 1024).is_err());

        // Oversized stream (zip-bomb protection): 512 KiB of zeros compressed to ~550 bytes, cap at 64 KiB
        let zeros = vec![b'A'; 512 * 1024];
        let bomb = gzip_with_args(&zeros, &["-c", "-9"]);
        assert!(bomb.len() < 4096, "fixture should compress tightly");
        assert!(decompress_tail(&bomb, 4096, 64 * 1024).is_err());
        // Within exact bound succeeds and returns exact tail
        let ok = decompress_tail(&bomb, 1024, 512 * 1024).unwrap();
        assert_eq!(ok.len(), 1024);
        assert!(ok.iter().all(|&b| b == b'A'));
    }
}
