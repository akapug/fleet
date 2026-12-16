//! What a PNG says in words. Its pixels are compressed bytes, and a short private name turns up in them by chance (12-15:
//! 24 hits in two README pictures that hold no text at all), so a name scan of those bytes says nothing about the picture.
//! Everything else in the file is still scanned, and a picture with a chunk that can carry words is refused whole.

const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// The chunks a picture may have beside its pixels (IDAT), each with the most data the PNG specification gives it: size,
/// palette and colour. Words live in the others (tEXt, zTXt, iTXt, eXIf, iCCP, sPLT, a vendor's own).
const ALLOWED: [(&[u8], usize); 8] = [
    (b"IHDR", 13), (b"PLTE", 768), (b"tRNS", 256), (b"gAMA", 4), (b"cHRM", 32), (b"sRGB", 1), (b"pHYs", 9), (b"IEND", 0),
];

/// Compressed bytes hold a run of this many printable ones about once in ten million; plain words put among them do always.
const PLAIN_RUN: usize = 16;

/// None: no PNG. Err: a PNG that may not ship, with the reason. Ok: the bytes of it a scan can read, which is all of it
/// but the compressed pixels, and of those any stretch of plain text.
pub(crate) fn readable(body: &[u8]) -> Option<Result<Vec<u8>, &'static str>> {
    body.strip_prefix(SIGNATURE).map(chunks)
}

fn chunks(mut rest: &[u8]) -> Result<Vec<u8>, &'static str> {
    const SHORT: &str = "is a PNG cut short";
    let mut out = Vec::new();
    loop {
        let (head, after) = rest.split_at_checked(8).ok_or(SHORT)?;
        let (len, kind) = head.split_at(4);
        let len = len.iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
        let (data, after) = after.split_at_checked(len + 4).ok_or(SHORT)?; // the data and its checksum
        if out.is_empty() && kind != b"IHDR" {
            return Err("is a PNG that does not begin with its header");
        }
        if kind == b"IDAT" {
            for run in data.split(|b| !matches!(b, b' '..=b'~' | b'\t' | b'\r' | b'\n')).filter(|r| r.len() >= PLAIN_RUN) {
                out.extend_from_slice(run);
                out.push(b'\n');
            }
        } else if ALLOWED.iter().any(|(k, max)| *k == kind && len <= *max) {
            out.extend_from_slice(head);
            out.extend_from_slice(data);
            out.push(b'\n');
        } else {
            return Err("is a PNG with a chunk that can carry words; save it again without its metadata");
        }
        if kind == b"IEND" {
            return if after.is_empty() { Ok(out) } else { Err("is a PNG with bytes after its end") };
        }
        rest = after;
    }
}
