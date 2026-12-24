
use fleetd_infra::fs::{HeldDirectory, ReplaceOptions};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// `console.chat_image_max_bytes`: its default, and the most it may be set to.
pub(crate) const DEFAULT_MAX_BYTES: usize = 5 * 1024 * 1024;
pub(crate) const MAX_BYTES_CAP: usize = 16 * 1024 * 1024;
/// `console.chat_images_max_total_bytes`: what all kept pictures may hold together.
pub(crate) const DEFAULT_MAX_TOTAL: usize = 200 * 1024 * 1024;
pub(crate) const MAX_TOTAL_CAP: usize = 10 * 1024 * 1024 * 1024;
/// `console.chat_images_keep_days`: how old a kept picture may get.
pub(crate) const DEFAULT_KEEP_DAYS: usize = 30;
pub(crate) const MAX_KEEP_DAYS: usize = 3_650;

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
