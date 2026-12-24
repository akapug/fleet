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

/// Bytes one backward window of [`lines_rev`] reads at a time.
const REV_CHUNK: u64 = 256 << 10;

/// The lines of the regular file at `path`, newest first — the last line first, a final line still without its newline visited as one candidate — each line's bytes without its `\n` (a trailing `\r` kept), until `visit` answers true or the file's start is reached.
pub fn lines_rev(path: &Path, mut visit: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
    let mut file = match crate::fs::open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let size = meta.len();
    let cold = size >= crate::fs::COLD_FADVISE_BYTES;
    let line_max = crate::lines::line_max();
    // The straddling line at the window frontier: its bytes collected from newer windows, in file order; `over`
    // marks it past the line bound. `nls` is the window's '\n' offsets, reused across windows.
    let mut carry: Vec<u8> = Vec::new();
    let mut over = false;
    let mut nls: Vec<usize> = Vec::new();
    let mut buf = vec![0u8; REV_CHUNK as usize];
    let mut pos = size;
    let mut first = true;
    'scan: while pos > 0 {
        let start = pos.saturating_sub(REV_CHUNK);
        let want = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..want])?;
        if cold {
            crate::fs::fadvise_dontneed_range(&file, start, want as u64);
        }
        let chunk = &buf[..want];
        nls.clear();
        nls.extend(chunk.iter().enumerate().filter_map(|(i, &b)| (b == b'\n').then_some(i)));
        if let Some(&last) = nls.last() {
            // The segment after the last '\n' completes the straddling line: the newest line this window holds.
            // The first window's tail is the file's last line — visited only when non-empty (a file ending in
            // '\n' has no unterminated tail); every later completion is a real line, an empty one included.
            if !over {
                let mut line = Vec::with_capacity(chunk.len() - last - 1 + carry.len());
                line.extend_from_slice(&chunk[last + 1..]);
                line.extend_from_slice(&carry);
                if line.len() <= line_max && !(first && line.is_empty()) && visit(&line) {
                    break 'scan;
                }
            }
            over = false;
            carry.clear();
            // The whole lines between this window's '\n's, right to left.
            for j in (1..nls.len()).rev() {
                let seg = &chunk[nls[j - 1] + 1..nls[j]];
                if seg.len() <= line_max && visit(seg) {
                    break 'scan;
                }
            }
            // The segment before the first '\n' heads the next older straddler — or is the file's first line.
            let head = &chunk[..nls[0]];
            if start == 0 {
                if head.len() <= line_max && visit(head) {
                    break 'scan;
                }
            } else if head.len() > line_max {
                over = true;
                carry = Vec::new();
            } else {
                carry = head.to_vec();
            }
        } else if start == 0 {
            // The file's first line runs to the scan frontier: the whole window plus what newer windows collected.
            let mut line = Vec::with_capacity(chunk.len() + carry.len());
            line.extend_from_slice(chunk);
            line.extend_from_slice(&carry);
            if !over && line.len() <= line_max && visit(&line) {
                break 'scan;
            }
        } else if over || carry.len() + chunk.len() > line_max {
            over = true;
            carry = Vec::new();
        } else {
            let mut line = Vec::with_capacity(chunk.len() + carry.len());
            line.extend_from_slice(chunk);
            line.extend_from_slice(&carry);
            carry = line;
        }
        pos = start;
        first = false;
    }
    Ok(())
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

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleet-infra-lines-rev-{tag}-{}",
            hex_encode(&random_bytes::<8>().unwrap())
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn visited(path: &Path) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        lines_rev(path, |line| {
            out.push(line.to_vec());
            false
        })
        .unwrap();
        out
    }

    #[test]
    fn lines_rev_visits_newest_first_the_unterminated_tail_and_empty_lines() {
        let dir = scratch("order");
        let path = dir.join("l.jsonl");
        for (data, want) in [
            (&b"a\nb\nc"[..], vec![b"c".to_vec(), b"b".to_vec(), b"a".to_vec()]),
            (&b"a\nb\nc\n"[..], vec![b"c".to_vec(), b"b".to_vec(), b"a".to_vec()]),
            (&b"a\n\nb\n"[..], vec![b"b".to_vec(), Vec::new(), b"a".to_vec()]),
            (&b"\n"[..], vec![Vec::new()]),
            (&b"one"[..], vec![b"one".to_vec()]),
            (&b""[..], vec![]),
        ] {
            std::fs::write(&path, data).unwrap();
            assert_eq!(visited(&path), want, "{data:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines_rev_stops_at_the_first_answer_and_refuses_links() {
        let dir = scratch("stop");
        let path = dir.join("l.jsonl");
        std::fs::write(&path, b"old\nmid\nnew\n").unwrap();
        let mut seen = Vec::new();
        lines_rev(&path, |line| {
            seen.push(line.to_vec());
            line == b"mid"
        })
        .unwrap();
        assert_eq!(seen, vec![b"new".to_vec(), b"mid".to_vec()]);
        // An absent file visits nothing; a symlinked one is an error, as read_no_follow refuses it.
        let mut none = Vec::new();
        lines_rev(&dir.join("missing.jsonl"), |line| {
            none.push(line.to_vec());
            false
        })
        .unwrap();
        assert!(none.is_empty());
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(lines_rev(&link, |_| false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lines_rev_reassembles_lines_across_windows() {
        let dir = scratch("wide");
        let path = dir.join("l.jsonl");
        // Past REV_CHUNK so lines straddle windows, with a giant line and empty lines among them.
        let giant = "g".repeat(REV_CHUNK as usize + 100);
        let mut data = String::new();
        for i in 0..40 {
            data.push_str(&format!("row-{i:03}-{}\n", "x".repeat(i % 7)));
        }
        data.push_str(&giant);
        data.push('\n');
        for i in 40..80 {
            data.push_str(&format!("row-{i:03}\n"));
        }
        std::fs::write(&path, &data).unwrap();
        let mut want: Vec<&str> = data.lines().collect();
        want.reverse();
        let got = visited(&path);
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want.iter()) {
            assert_eq!(g.as_slice(), w.as_bytes());
        }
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
