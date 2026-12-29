
use fleetd_infra::fs::{HeldDirectory, ReplaceOptions};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum bytes one pasted chat picture may hold (5 MiB).
pub(crate) const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;
/// Maximum bytes all kept pasted chat pictures may hold together (200 MiB).
pub(crate) const DEFAULT_MAX_TOTAL: usize = 200 * 1024 * 1024;
/// How many days a kept picture may remain before sweep.
pub(crate) const DEFAULT_KEEP_DAYS: usize = 30;

/// Where a kept picture is read back, by its name.
pub(crate) const PATH: &str = "/chat-image/";

const ENDINGS: [&str; 3] = ["png", "jpg", "webp"];

/// The file ending of the picture these bytes are, by their own first bytes and never by what the page calls them.
fn ending(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { return Some("png"); }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) { return Some("jpg"); }
    (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice())).then_some("webp")
}

/// Whether a name is one [`keep`] writes: the picture's sha256 and its ending. Nothing else in the folder is ever cleared.
fn is_kept(name: &OsStr) -> bool {
    name.to_str().and_then(|n| n.split_once('.')).is_some_and(|(stem, end)| {
        stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) && ENDINGS.contains(&end)
    })
}

/// The words of a message and the pictures between them: each piece of words with the name of the picture behind it, "" for
/// one whose address was cut short with the text.
pub(crate) fn pieces(text: &str) -> Vec<(&str, Option<&str>)> {
    const OPEN: &str = "[image ";
    let (mut out, mut from, mut at) = (Vec::new(), 0, 0);
    while let Some(found) = text[at..].find(OPEN).map(|i| at + i) {
        let tail = &text[found + OPEN.len()..];
        let (path, end) = tail.find(']').map_or((tail, None), |i| (&tail[..i], Some(i)));
        at = found + OPEN.len();
        let name = match end {
            Some(_) => path.rsplit_once("/chat-images/").map(|(_, name)| name).filter(|name| is_kept(OsStr::new(name))),
            None => (path.starts_with(['/', '~']) && !path.contains(char::is_whitespace)).then_some(""),
        };
        let Some(name) = name else { continue };
        out.push((&text[from..found], Some(name)));
        at = end.map_or(text.len(), |i| at + i + 1);
        from = at;
    }
    out.push((&text[from..], None));
    out
}

/// A message's words where only a line of them fits: a picture is a word, not its address.
pub(crate) fn named(text: &str) -> String {
    pieces(text).into_iter().map(|(words, picture)| words.to_owned() + picture.map_or("", |_| "[picture]")).collect()
}

/// One kept picture and its kind, by the name [`keep`] gave it; none when there is no such picture (any more).
pub(crate) fn read(global: &Path, name: &str) -> std::io::Result<Option<(Vec<u8>, &'static str)>> {
    if !is_kept(OsStr::new(name)) { return Ok(None); }
    match fleetd_infra::fs::read_no_follow(&global.join("console/chat-images").join(name), DEFAULT_MAX_BYTES as u64, false) {
        Ok((bytes, _)) => Ok(ending(&bytes).map(|end| (bytes, match end { "png" => "image/png", "jpg" => "image/jpeg", _ => "image/webp" }))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Clear the kept pictures past `keep_days`, then the oldest until all together hold at most `max_total` bytes. `new`,
/// the one just written, stays whatever its size.
fn sweep(dir: &HeldDirectory, new: &OsStr, max_total: u64, keep_days: u64) -> std::io::Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let oldest = now.saturating_sub_unsigned(keep_days.saturating_mul(86_400));
    let clear = |name: &OsStr| match dir.unlink_child(name, false) {
        // Another paste's sweep got there first.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        done => done,
    };
    // When it was written, its bytes and its name: oldest first.
    let mut kept: Vec<((i64, i64), u64, OsString)> = Vec::new();
    let mut total = 0_u64;
    for name in dir.list_names()?.into_iter().filter(|n| is_kept(n)) {
        let stat = match dir.stat_child(&name) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            stat => stat?,
        };
        if name != new && stat.mtime < oldest { clear(&name)?; continue; }
        total = total.saturating_add(stat.size);
        if name != new { kept.push(((stat.mtime, stat.mtime_nsec), stat.size, name)); }
    }
    kept.sort();
    for (_, size, name) in kept {
        if total <= max_total { break; }
        clear(&name)?;
        total = total.saturating_sub(size);
    }
    Ok(())
}

/// Keep one picture under `<global>/console/chat-images/`, readable by this user alone, and answer its address, with why
/// the older ones could not be cleared when they could not.
pub(crate) fn keep(global: &Path, bytes: &[u8], max_total: usize, keep_days: usize) -> Result<(PathBuf, Option<String>), (u16, String)> {
    let Some(ending) = ending(bytes) else { return Err((400, "it is not a PNG, JPEG or WebP image".into())) };
    let failed = |e: std::io::Error| (503, format!("the image was not kept: {e}"));
    let root = std::path::absolute(global).map_err(failed)?;
    let dir = HeldDirectory::open(&root)
        .and_then(|d| d.open_or_create_dir_child(OsStr::new("console")))
        .and_then(|d| d.open_or_create_dir_child(OsStr::new("chat-images")))
        .map_err(failed)?;
    let name = OsString::from(format!("{}.{ending}", fleetd_infra::crypto::sha256_hex(bytes)));
    dir.replace_atomic(&name, bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|e| (503, format!("the image was not kept: {e:?}")))?;
    let uncleared = sweep(&dir, &name, max_total as u64, keep_days as u64).err().map(|e| format!("Older pictures were not cleared: {e}."));
    Ok((root.join("console/chat-images").join(name), uncleared))
}
