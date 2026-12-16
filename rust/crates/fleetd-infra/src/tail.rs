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

/// The byte offset of a line boundary at or before the first line whose `clock` reads at least `since`: a bisection on an
/// append-ordered record, O(log size) reads (gen3 proxyusage.seek_offset_stream, agentcost.seek). Each probe skips the
/// partial line at its midpoint and reads at most `probe` whole lines for one that carries a clock. 0 for a file within one
/// `grain` or whose lines carry no clock; an error is the caller's to read (gen3's readers start at 0).
pub fn seek_since(
    file: &mut File,
    size: u64,
    since: f64,
    grain: u64,
    probe: usize,
    clock: impl Fn(&[u8]) -> Option<f64>,
) -> io::Result<u64> {
    let grain = grain.max(1);
    let mut first_after = |offset: u64| -> io::Result<Option<f64>> {
        file.seek(SeekFrom::Start(offset))?;
        let mut lines = BufReader::new(&mut *file);
        let mut raw = Vec::new();
        if offset > 0 {
            lines.read_until(b'\n', &mut raw)?;
        }
        for _ in 0..probe {
            raw.clear();
            if lines.read_until(b'\n', &mut raw)? == 0 || !raw.ends_with(b"\n") {
                return Ok(None);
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
    let mut raw = Vec::new();
    BufReader::new(&mut *file).read_until(b'\n', &mut raw)?;
    Ok(lo + raw.len() as u64)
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
    use std::time::Duration;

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
            .recv_timeout(Duration::from_secs(2))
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
}
