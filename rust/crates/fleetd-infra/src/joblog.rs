//! An attempt's log, plain or packed. A reader names the plain file (`att_x.log`) and gets the same bytes either way.
//!
//! Packed (`att_x.log.zst`) is zstd frames of at most CHUNK plain bytes each, every one behind a skippable frame that
//! holds its packed and plain lengths, so a page is read without unpacking what stands before it. `zstd -d` skips those
//! frames and gives the plain file back.

use ruzstd::decoding::StreamingDecoder;
use ruzstd::encoding::{compress_to_vec, CompressionLevel};
use std::fs::{File, FileTimes, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CHUNK: usize = 1 << 20;
const MAGIC: [u8; 4] = [0x50, 0x2a, 0x4d, 0x18];
const HEAD: u64 = 16;

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The plain name of a directory entry that is a log, packed or not.
pub fn plain_name(name: &str) -> Option<&str> {
    let name = name.strip_suffix(".zst").unwrap_or(name);
    name.ends_with(".log").then_some(name)
}

/// The newest attempt's log in a job's folder, packed or not, named by its plain path, and when it was last written.
pub fn newest_attempt(dir: &Path) -> Option<(SystemTime, PathBuf)> {
    // fail-open-allow: its readers give advice; a folder that cannot be read is a job run elsewhere
    std::fs::read_dir(dir).ok()?.filter_map(|e| {
        let e = e.ok()?;
        let name = e.file_name();
        let plain = name.to_str().filter(|n| n.starts_with("att_")).and_then(plain_name)?;
        let meta = e.metadata().ok().filter(|m| m.is_file())?;
        Some((meta.modified().ok()?, dir.join(plain)))
    }).max()
}

/// One frame of a packed log: where its plain bytes start, where its packed bytes lie, and both lengths.
struct Frame { at: u64, from: u64, packed: u64, plain: u64 }

enum Bytes {
    Plain(File),
    Packed { file: File, frames: Vec<Frame>, pos: u64, held: Option<(usize, Vec<u8>)> },
}

/// An open log. `path` is the file that holds it.
pub struct Log { bytes: Bytes, len: u64, pub modified: Option<SystemTime>, pub path: PathBuf }

fn bad(path: &Path, why: &str) -> io::Error { io::Error::new(ErrorKind::InvalidData, format!("{}: {why}", path.display())) }

fn open_packed(path: PathBuf, mut file: File, size: u64, modified: Option<SystemTime>) -> io::Result<Log> {
    let (mut frames, mut at, mut next) = (Vec::new(), 0u64, 0u64);
    while next < size {
        let mut head = [0u8; HEAD as usize];
        file.seek(SeekFrom::Start(next))?;
        file.read_exact(&mut head)?;
        let word = |i: usize| u64::from(u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]));
        let (packed, plain) = (word(8), word(12));
        if head[..4] != MAGIC || word(4) != 8 || plain > CHUNK as u64 || next + HEAD + packed > size { return Err(bad(&path, "no packed log, or a cut one")); }
        frames.push(Frame { at, from: next + HEAD, packed, plain });
        at += plain;
        next += HEAD + packed;
    }
    Ok(Log { bytes: Bytes::Packed { file, frames, pos: 0, held: None }, len: at, modified, path })
}

/// The log named by its plain path, from the plain file or else from its packed twin; None when there is neither.
pub fn open(path: &Path) -> io::Result<Option<Log>> {
    if let Some((file, meta)) = crate::fs::open_regular(path)? {
        return Ok(Some(Log { len: meta.len(), modified: meta.modified().ok(), bytes: Bytes::Plain(file), path: path.to_owned() }));
    }
    // The packed file stands before the plain one goes, so a reader that just missed the plain one finds this.
    let packed = with_suffix(path, ".zst");
    let Some((file, meta)) = crate::fs::open_regular(&packed)? else { return Ok(None) };
    open_packed(packed, file, meta.len(), meta.modified().ok()).map(Some)
}

pub fn exists(path: &Path) -> bool { path.is_file() || with_suffix(path, ".zst").is_file() }

impl Log {
    /// Plain bytes. A plain log still being written may have grown since it was opened.
    pub fn len(&self) -> u64 { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
}

impl Read for Log {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (file, frames, pos, held) = match &mut self.bytes {
            Bytes::Plain(file) => return file.read(out),
            Bytes::Packed { file, frames, pos, held } => (file, frames, pos, held),
        };
        let i = frames.partition_point(|f| f.at + f.plain <= *pos);
        let Some(frame) = frames.get(i) else { return Ok(0) };
        if held.as_ref().is_none_or(|(h, _)| *h != i) {
            file.seek(SeekFrom::Start(frame.from))?;
            let mut raw = vec![0; frame.packed as usize];
            file.read_exact(&mut raw)?;
            let mut plain = Vec::with_capacity(frame.plain as usize);
            StreamingDecoder::new(raw.as_slice()).map_err(|e| bad(&self.path, &e.to_string()))?
                .take(frame.plain + 1).read_to_end(&mut plain)?;
            if plain.len() as u64 != frame.plain { return Err(bad(&self.path, "a frame does not hold the length it names")); }
            *held = Some((i, plain));
        }
        let Some((_, plain)) = held else { return Ok(0) };
        let rest = &plain[(*pos - frame.at) as usize..];
        let n = rest.len().min(out.len());
        out[..n].copy_from_slice(&rest[..n]);
        *pos += n as u64;
        Ok(n)
    }
}

impl Seek for Log {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match &mut self.bytes {
            Bytes::Plain(file) => file.seek(to),
            Bytes::Packed { pos, .. } => {
                let at = match to {
                    SeekFrom::Start(n) => Some(n),
                    SeekFrom::End(n) => self.len.checked_add_signed(n),
                    SeekFrom::Current(n) => pos.checked_add_signed(n),
                };
                *pos = at.ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "seek before the start"))?;
                Ok(*pos)
            }
        }
    }
}

/// Fill `buf` from `from` as far as it has bytes.
fn fill(from: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match from.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(more) => n += more,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Put a closed log's packed twin in its place. The plain file goes only after the twin was read back equal; stopped
/// anywhere, the plain file or both stand. The folder and the twin keep their times, which the log's age is read from.
/// Returns the bytes of the twin, or None when the log does not get smaller and stays plain. The caller says that no
/// writer has the log.
pub fn pack(path: &Path) -> io::Result<Option<u64>> {
    // A thread of its own, niced: the priority ends with it.
    std::thread::scope(|s| s.spawn(|| {
        nice_this_thread();
        pack_here(path, &|| {})
    }).join()).unwrap_or_else(|_| Err(bad(path, "packing it panicked")))
}

#[allow(unsafe_code)]
fn nice_this_thread() {
    // SAFETY: sets the calling thread's own priority; no memory is passed.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
}

fn pack_here(path: &Path, before_removal: &dyn Fn()) -> io::Result<Option<u64>> {
    let dir = path.parent().ok_or_else(|| bad(path, "no folder"))?;
    let dir_times = std::fs::metadata(dir)?.modified()?;
    let Some((mut plain, was)) = crate::fs::open_regular(path)? else { return Ok(None) };
    let (twin, part) = (with_suffix(path, ".zst"), with_suffix(path, ".zst.part"));
    let done = (|| {
        let mut out = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&part)?;
        let mut buf = vec![0; CHUNK];
        loop {
            let n = fill(&mut plain, &mut buf)?;
            if n == 0 { break; }
            let packed = compress_to_vec(&buf[..n], CompressionLevel::Fastest);
            let size = |n: usize| u32::try_from(n).map(u32::to_le_bytes).map_err(|_| bad(path, "a frame past 4 GiB"));
            out.write_all(&MAGIC)?;
            out.write_all(&8u32.to_le_bytes())?;
            out.write_all(&size(packed.len())?)?;
            out.write_all(&size(n)?)?;
            out.write_all(&packed)?;
        }
        let written = out.stream_position()?;
        if written >= was.len() { return Ok(None); }
        out.set_times(FileTimes::new().set_modified(was.modified()?))?;
        out.sync_all()?;
        let mut back = open_packed(part.clone(), File::open(&part)?, written, None)?;
        plain.seek(SeekFrom::Start(0))?;
        let mut other = vec![0; CHUNK];
        loop {
            let n = fill(&mut plain, &mut buf)?;
            if fill(&mut back, &mut other)? != n || buf[..n] != other[..n] { return Err(bad(path, "read back, the packed bytes differ")); }
            if n == 0 { break; }
        }
        std::fs::rename(&part, &twin)?;
        File::open(dir)?.sync_all()?;
        before_removal();
        // Looked at last, so that a line appended at any moment of the packing is seen: then the twin goes, not the log.
        let now = std::fs::symlink_metadata(path)?;
        if now.len() != was.len() || now.modified()? != was.modified()? {
            std::fs::remove_file(&twin)?;
            return Err(bad(path, "it was written while it was packed"));
        }
        std::fs::remove_file(path)?;
        Ok(Some(written))
    })();
    if !matches!(done, Ok(Some(_))) { let _ = std::fs::remove_file(&part); }
    File::open(dir)?.set_times(FileTimes::new().set_modified(dir_times))?;
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: lost-data: a packed log that does not read as the plain one did, or a stop that leaves neither
    #[test]
    fn a_packed_log_reads_as_the_plain_one_by_any_page_and_a_stopped_pack_loses_nothing() {
        let dir = std::env::temp_dir().join(format!("fleetd-joblog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("att_a.log");
        let mut text = Vec::new();
        for i in 0..200_000u32 { writeln!(text, "test case_{} ... ok in {}ms", i, i % 997).unwrap(); }
        assert!(text.len() > 4 * CHUNK);
        std::fs::write(&path, &text).unwrap();
        // A round killed in the middle leaves a part file beside the plain log, which still reads.
        std::fs::write(with_suffix(&path, ".zst.part"), b"half").unwrap();
        let mut held = open(&path).unwrap().unwrap();
        let written = pack(&path).unwrap().unwrap();
        assert!(written < text.len() as u64 && !path.exists() && !with_suffix(&path, ".zst.part").exists() && exists(&path));
        // A reader that had the plain file open reads it whole.
        let mut got = Vec::new();
        held.read_to_end(&mut got).unwrap();
        assert!(got == text);
        let mut log = open(&path).unwrap().unwrap();
        assert_eq!(log.len(), text.len() as u64);
        for (from, most) in [(0, 10), (CHUNK - 5, 11), (3 * CHUNK + 7, 2 * CHUNK), (text.len() - 3, 100), (text.len(), 5)] {
            log.seek(SeekFrom::Start(from as u64)).unwrap();
            let mut page = Vec::new();
            (&mut log).take(most as u64).read_to_end(&mut page).unwrap();
            assert!(page == text[from..text.len().min(from + most)], "page {from}+{most}");
        }
        // Stopped between the rename and the removal both stand, and the next pack ends it.
        std::fs::write(&path, &text).unwrap();
        assert!(pack(&path).unwrap().is_some() && !path.exists());
        // A line appended after the twin was read back: the log stays whole with it, and no twin.
        std::fs::remove_file(with_suffix(&path, ".zst")).unwrap();
        std::fs::write(&path, &text).unwrap();
        let late = || OpenOptions::new().append(true).open(&path).unwrap().write_all(b"late line\n").unwrap();
        assert!(pack_here(&path, &late).is_err());
        assert!(!with_suffix(&path, ".zst").exists() && std::fs::read(&path).unwrap().ends_with(b"late line\n"));
        std::fs::write(&path, &text).unwrap();
        assert!(pack(&path).unwrap().is_some());
        // One that does not get smaller stays as it is, and a cut twin is an error, never a short log.
        let small = dir.join("att_b.log");
        std::fs::write(&small, b"x").unwrap();
        assert!(pack(&small).unwrap().is_none() && small.exists());
        let twin = with_suffix(&path, ".zst");
        let half = std::fs::read(&twin).unwrap();
        std::fs::write(&twin, &half[..half.len() - 9]).unwrap();
        assert!(open(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
