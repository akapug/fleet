//! An append-only record read past a cursor, and a file's stat key. A ledger reader takes only the bytes appended since
//! its last read, whole lines only, and starts over when the file was replaced or cut short (a rotation or a trim), so no
//! reader walks a whole ledger to find what is new.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// What a file is and how it last changed: equal keys mean no change a reader could see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatKey {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

/// own-stamp: the tail reader's StatKey, its own no-follow shape
/// The file's key now, or None when nothing is at the path.
pub fn stat_key(path: &Path) -> io::Result<Option<StatKey>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some(StatKey {
            dev: m.dev(),
            ino: m.ino(),
            size: m.size(),
            mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
            ctime_ns: m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128,
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Bytes appended since the last read: whole lines, and whether the cursor started over.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Delta {
    pub bytes: Vec<u8>,
    pub reset: bool,
}

/// A cursor on one append-only file.
#[derive(Debug)]
pub struct Tail {
    path: PathBuf,
    id: Option<(u64, u64)>,
    at: u64,
}

impl Tail {
    pub fn new(path: &Path) -> Tail {
        Tail {
            path: path.to_path_buf(),
            id: None,
            at: 0,
        }
    }

    /// Cursor positioned at the current end of an existing regular file so the first read takes
    /// only bytes appended after construction. Absent or non-regular paths start at offset 0;
    /// later rotation or truncation resets to 0 as usual.
    pub fn at_end(path: &Path) -> Tail {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => Tail {
                path: path.to_path_buf(),
                id: Some((meta.dev(), meta.ino())),
                at: meta.size(),
            },
            _ => Tail::new(path),
        }
    }

    /// The byte offset the next read starts at.
    pub fn at(&self) -> u64 {
        self.at
    }

    /// Read at most `max` bytes past the cursor, ending at the last whole line. An absent file reads nothing. A line
    /// longer than `max` is InvalidData: the reader's bound is too small for its record.
    pub fn read(&mut self, max: u64) -> io::Result<Delta> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&self.path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Delta::default()),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let id = Some((meta.dev(), meta.ino()));
        let mut reset = false;
        if self.id != id || meta.size() < self.at {
            reset = self.id.is_some();
            self.id = id;
            self.at = 0;
        }
        let start = self.at;
        let want = meta.size().saturating_sub(start).min(max);
        let mut bytes = Vec::with_capacity(want.min(64 * 1024) as usize);
        file.seek(SeekFrom::Start(start))?;
        Read::by_ref(&mut file).take(want).read_to_end(&mut bytes)?;
        if meta.size() >= crate::fs::COLD_FADVISE_BYTES && !bytes.is_empty() {
            crate::fs::fadvise_dontneed_range(&file, start, bytes.len() as u64);
        }
        match bytes.iter().rposition(|b| *b == b'\n') {
            Some(last) => bytes.truncate(last + 1),
            None if bytes.len() as u64 == max && max > 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: a line longer than {max} bytes", self.path.display()),
                ))
            }
            None => bytes.clear(),
        }
        self.at += bytes.len() as u64;
        Ok(Delta { bytes, reset })
    }
}

/// The `len` bytes ending at `offset`, the trailing proof of an append-only reader: equal to what it read before means the file grew past what it proved, `None` means the file cannot be read at that offset (rotation, trim, unreadable).
pub fn read_proof(file: &mut File, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 || offset < len as u64 {
        return Some(Vec::new());
    }
    file.seek(SeekFrom::Start(offset - len as u64)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

const SEEK_SKIP_BUF_BYTES: usize = 8192;

fn skip_partial_line(file: &mut File) -> io::Result<u64> {
    let mut buf = [0u8; SEEK_SKIP_BUF_BYTES];
    let mut skipped = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(skipped),
            Ok(n) => {
                if let Some(pos) = buf[..n].iter().position(|&b| b == b'\n') {
                    return Ok(skipped + pos as u64 + 1);
                }
                skipped += n as u64;
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn skip_line_bufread(reader: &mut impl BufRead) -> io::Result<bool> {
    loop {
        let (found, consume) = match reader.fill_buf() {
            Ok([]) => return Ok(false),
            Ok(buf) => match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => (true, pos + 1),
                None => (false, buf.len()),
            },
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        reader.consume(consume);
        if found {
            return Ok(true);
        }
    }
}

pub fn seek_since(
    file: &mut File,
    size: u64,
    since: f64,
    grain: u64,
    probe: usize,
    clock: impl Fn(&[u8]) -> Option<f64>,
) -> io::Result<u64> {
    seek_since_bounded(
        file,
        size,
        since,
        grain,
        probe,
        crate::lines::line_max() as u64,
        clock,
    )
}

fn seek_since_bounded(
    file: &mut File,
    size: u64,
    since: f64,
    grain: u64,
    probe: usize,
    max_line: u64,
    clock: impl Fn(&[u8]) -> Option<f64>,
) -> io::Result<u64> {
    let grain = grain.max(1);
    let max_line = max_line.max(1);
    let mut first_after = |offset: u64| -> io::Result<Option<f64>> {
        file.seek(SeekFrom::Start(offset))?;
        let mut lines = BufReader::with_capacity(SEEK_SKIP_BUF_BYTES, &mut *file);
        if offset > 0 && !skip_line_bufread(&mut lines)? {
            return Ok(None);
        }
        let mut raw = Vec::new();
        for _ in 0..probe {
            raw.clear();
            let n = (&mut lines).take(max_line).read_until(b'\n', &mut raw)? as u64;
            if n == 0 {
                return Ok(None);
            }
            if !raw.ends_with(b"\n") {
                if n < max_line {
                    return Ok(None);
                }
                raw = Vec::new();
                if !skip_line_bufread(&mut lines)? {
                    return Ok(None);
                }
                continue;
            }
            if let Some(at) = clock(&raw) {
                return Ok(Some(at));
            }
        }
        Ok(None)
    };
    let (mut lo, mut hi) = (0, size);
    while hi - lo > grain {
        let mid = lo + (hi - lo) / 2;
        match first_after(mid)? {
            Some(at) if at < since => lo = mid,
            _ => hi = mid,
        }
    }
    if lo == 0 {
        return Ok(0);
    }
    file.seek(SeekFrom::Start(lo))?;
    let skipped = skip_partial_line(file)?;
    Ok(lo.saturating_add(skipped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::io::Write;

    #[test]
    fn reads_only_whole_appended_lines_and_restarts_on_replace() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-infra-tail-{}",
            hex_encode(&random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("l.jsonl");
        let mut t = Tail::new(&path);
        assert_eq!(t.read(1024).unwrap(), Delta::default());
        let mut f = File::create(&path).unwrap();
        f.write_all(b"a\nb\npart").unwrap();
        assert_eq!(t.read(1024).unwrap().bytes, b"a\nb\n");
        f.write_all(b"ial\n").unwrap();
        assert_eq!(t.read(1024).unwrap().bytes, b"partial\n");
        assert_eq!(t.read(1024).unwrap().bytes, b"");
        let before = stat_key(&path).unwrap().unwrap();
        std::fs::write(dir.join("new"), b"z\n").unwrap();
        std::fs::rename(dir.join("new"), &path).unwrap();
        assert_ne!(stat_key(&path).unwrap().unwrap(), before);
        let d = t.read(1024).unwrap();
        assert!(d.reset);
        assert_eq!(d.bytes, b"z\n");
        std::fs::write(&path, b"0123456789").unwrap();
        assert!(t.read(4).is_err(), "a line past the bound is named");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::crypto::{hex_encode, random_bytes};
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let suffix = hex_encode(&random_bytes::<16>().unwrap());
            let dir = std::env::temp_dir().join(format!("fleet-infra-w3-tail-{suffix}"));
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
    fn tail_read_refuses_fifo_and_non_regular_files_while_following_regular_symlinks() {
        let scratch = Scratch::new();
        let fifo = scratch.0.join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        let fifo_arg = fifo.clone();
        let handle = thread::spawn(move || {
            let mut tail = Tail::new(&fifo_arg);
            let _ = tx.send(tail.read(1024).map_err(|e| e.kind()));
        });
        let got = rx
            // The event is the answer arriving; `crate::testwait::patience` is that one limit, never a guess at 2 s.
            .recv_timeout(crate::testwait::patience())
            .expect("Tail::read must not block on a FIFO");
        let _ = handle.join();
        assert_eq!(got, Err(io::ErrorKind::InvalidInput));

        assert_eq!(
            Tail::new(&scratch.0).read(1024).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            Tail::new(Path::new("/dev/null")).read(1024).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let reg = scratch.0.join("reg.jsonl");
        let sym = scratch.0.join("sym.jsonl");
        std::fs::write(&reg, b"one\ntwo\n").unwrap();
        symlink(&reg, &sym).unwrap();
        let mut tail = Tail::new(&sym);
        assert_eq!(tail.read(u64::MAX).unwrap().bytes, b"one\ntwo\n");
    }

    #[test]
    fn tail_at_end_skips_preexisting_bytes_and_resets_on_truncation_or_rotation() {
        use std::io::Write;
        let scratch = Scratch::new();
        let path = scratch.0.join("ledger.jsonl");

        // Absent file starts at 0 and reads once created.
        let mut absent = Tail::at_end(&path);
        assert_eq!(absent.at(), 0);
        std::fs::write(&path, b"old-1\nold-2\n").unwrap();
        let d0 = absent.read(4096).unwrap();
        assert_eq!(d0.bytes, b"old-1\nold-2\n");
        assert!(!d0.reset);

        // Existing file starts at EOF and skips prior bytes until new lines are appended.
        let mut tail = Tail::at_end(&path);
        assert_eq!(tail.at(), 12);
        let empty = tail.read(4096).unwrap();
        assert!(empty.bytes.is_empty());
        assert!(!empty.reset);

        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"new-3\n").unwrap();
        drop(f);
        let d1 = tail.read(4096).unwrap();
        assert_eq!(d1.bytes, b"new-3\n");
        assert!(!d1.reset);

        // Truncation resets to 0 and reports reset = true.
        std::fs::write(&path, b"fresh\n").unwrap();
        let d2 = tail.read(4096).unwrap();
        assert_eq!(d2.bytes, b"fresh\n");
        assert!(d2.reset);

        // Atomic rename (inode rotation) resets to 0 and reports reset = true.
        let tmp = scratch.0.join("ledger.jsonl.tmp");
        std::fs::write(&tmp, b"rotated-line-longer-than-before\n").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let d3 = tail.read(4096).unwrap();
        assert_eq!(d3.bytes, b"rotated-line-longer-than-before\n");
        assert!(d3.reset);
    }
}
