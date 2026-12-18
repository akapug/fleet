//! An append-only ledger read line by line through one bounded buffer, never whole.
//!
//! The bound is `fleetd.ledger_line_max_bytes` (default [`LINE_MAX_BYTES`]): a line longer than it is consumed through its
//! newline but not held, and yielded as over long with no bytes, so a caller counts it as the torn or unreadable row it
//! would have been to a strict reader of that size, and the offsets after it stay exact.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The longest line a ledger reader holds by default: 16 MiB, past any row a fleet writer appends (a chat row, a task
/// row with its comments, a transcript line), far under the files the readers stopped holding whole.
pub const LINE_MAX_BYTES: usize = 16 << 20;

/// The read window a reader holds beside its line.
pub const BUF_BYTES: usize = 64 << 10;

static LINE_MAX: AtomicUsize = AtomicUsize::new(LINE_MAX_BYTES);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static THREAD_LINE_MAX: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Set the process's line bound (`fleetd.ledger_line_max_bytes`, read by the front at start); 0 is taken as 1.
pub fn set_line_max(bytes: usize) {
    let bound = bytes.max(1);
    #[cfg(any(test, feature = "test-support"))]
    {
        let scoped = THREAD_LINE_MAX.with(|slot| {
            if slot.get().is_some() {
                slot.set(Some(bound));
                true
            } else {
                false
            }
        });
        if scoped {
            return;
        }
    }
    LINE_MAX.store(bound, Ordering::Relaxed);
}

/// The process's line bound: [`LINE_MAX_BYTES`] until the front sets its setting.
pub fn line_max() -> usize {
    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(bound) = THREAD_LINE_MAX.with(std::cell::Cell::get) {
            return bound;
        }
    }
    LINE_MAX.load(Ordering::Relaxed)
}

/// The bytes of `file` in `[at, at + len)`, read whole: a line a reader met as over long (`Line::over_long`) that its caller
/// must still answer, as a whole read of the file would (a room's rows: the bound guards memory on ordinary lines, never
/// which rows a room holds).
pub fn read_span(file: &File, at: u64, len: u64) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut out = vec![0u8; usize::try_from(len).map_err(io::Error::other)?];
    file.read_exact_at(&mut out, at)?;
    Ok(out)
}

/// One line as read: where it starts, how many bytes it took (its newline included), and its bytes.
#[derive(Debug)]
pub struct Line<'a> {
    /// The byte offset the line starts at.
    pub at: u64,
    /// The bytes the line took in the file, its newline included: `at + len` is where the next line starts.
    pub len: u64,
    /// Whether the line ends in a newline; the last line of a file still being written does not.
    pub terminated: bool,
    /// The line ran past the bound: it was consumed but not held, and `bytes()` is empty.
    pub over_long: bool,
    raw: &'a [u8],
}

impl Line<'_> {
    /// The line without its newline.
    pub fn bytes(&self) -> &[u8] {
        self.raw.strip_suffix(b"\n").unwrap_or(self.raw)
    }

    /// The line as the file holds it, its newline included when it has one.
    pub fn raw(&self) -> &[u8] {
        self.raw
    }
}

/// A reader of lines from `at`: one buffered window and the current line, nothing else.
pub struct Lines<R> {
    inner: BufReader<R>,
    at: u64,
    line_max: usize,
    line: Vec<u8>,
}

impl Lines<File> {
    /// `file`'s lines from byte `from`.
    pub fn from_offset(mut file: File, from: u64) -> io::Result<Lines<File>> {
        file.seek(SeekFrom::Start(from))?;
        Ok(Lines::new(file, from))
    }

    /// The whole lines in the last `last` bytes of `file` (of `size` bytes): a start inside a line skips to the next one,
    /// as a tail reader drops its first, partial line.
    pub fn tail(file: File, size: u64, last: u64) -> io::Result<Lines<File>> {
        let from = size.saturating_sub(last);
        let mut lines = Lines::from_offset(file, from)?;
        if from > 0 {
            lines.skip_line()?;
        }
        Ok(lines)
    }
}

impl<R: Read> Lines<R> {
    /// The lines of `reader`, which stands at byte `at` of its file.
    pub fn new(reader: R, at: u64) -> Lines<R> {
        Lines { inner: BufReader::with_capacity(BUF_BYTES, reader), at, line_max: line_max(), line: Vec::new() }
    }

    /// The offset the next line starts at: past every line read so far.
    pub fn offset(&self) -> u64 {
        self.at
    }

    /// Consume the rest of the current line, its newline included, holding none of it; -> the bytes skipped.
    pub fn skip_line(&mut self) -> io::Result<u64> {
        let mut skipped = 0u64;
        loop {
            let avail = self.inner.fill_buf()?;
            if avail.is_empty() {
                break;
            }
            let (take, found) = match avail.iter().position(|b| *b == b'\n') {
                Some(i) => (i + 1, true),
                None => (avail.len(), false),
            };
            self.inner.consume(take);
            skipped += take as u64;
            if found {
                break;
            }
        }
        self.at += skipped;
        Ok(skipped)
    }

    /// The next line, or None at the end of the file.
    pub fn next_line(&mut self) -> io::Result<Option<Line<'_>>> {
        self.line.clear();
        let (mut took, mut terminated, mut over_long) = (0u64, false, false);
        loop {
            let avail = self.inner.fill_buf()?;
            if avail.is_empty() {
                break;
            }
            let (take, found) = match avail.iter().position(|b| *b == b'\n') {
                Some(i) => (i + 1, true),
                None => (avail.len(), false),
            };
            if !over_long {
                let content = self.line.len() + take - usize::from(found);
                if content > self.line_max {
                    over_long = true;
                    self.line = Vec::new();
                } else {
                    self.line.extend_from_slice(&avail[..take]);
                }
            }
            self.inner.consume(take);
            took += take as u64;
            if found {
                terminated = true;
                break;
            }
        }
        if took == 0 {
            return Ok(None);
        }
        let at = self.at;
        self.at += took;
        Ok(Some(Line { at, len: took, terminated, over_long, raw: &self.line }))
    }

    /// Run `f` on each line to the end of the file; -> the offset past the last line read.
    pub fn for_each(mut self, mut f: impl FnMut(Line<'_>)) -> io::Result<u64> {
        while let Some(line) = self.next_line()? {
            f(line);
        }
        Ok(self.at)
    }
}

/// The lines `read_to_string` then `str::lines` would give, one at a time: a `\r` dropped before its newline, no empty last
/// line, and an error where the whole read would have refused the file (a line not UTF-8, "stream did not contain valid
/// UTF-8") or held a line past the bound; the first error ends the lines.
pub struct TextLines<R> {
    lines: Lines<R>,
    done: bool,
}

impl<R: Read> Lines<R> {
    /// These lines as text, as [`TextLines`] reads them.
    pub fn text(self) -> TextLines<R> {
        TextLines { lines: self, done: false }
    }
}

impl<R: Read> Iterator for TextLines<R> {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<io::Result<String>> {
        if self.done {
            return None;
        }
        let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
        let got = match self.lines.next_line() {
            Ok(None) => None,
            Err(e) => Some(Err(e)),
            Ok(Some(line)) if line.over_long => Some(Err(bad("a line past fleetd.ledger_line_max_bytes"))),
            Ok(Some(line)) => {
                let bytes = if line.terminated { line.bytes().strip_suffix(b"\r").unwrap_or(line.bytes()) } else { line.bytes() };
                Some(std::str::from_utf8(bytes).map(str::to_string).map_err(|_| bad("stream did not contain valid UTF-8")))
            }
        };
        self.done = !matches!(got, Some(Ok(_)));
        got
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/test_lines.rs"]
#[doc(hidden)]
mod test_lines;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use test_lines::{scope_thread_line_max, LineMaxGuard};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::teeth::PeakCounting;
    use std::io::Cursor;

    #[global_allocator]
    static ALLOC: PeakCounting = PeakCounting;

    fn all(data: &[u8], max: usize) -> Vec<(u64, u64, bool, bool, Vec<u8>)> {
        let mut out = Vec::new();
        let mut lines = Lines::new(Cursor::new(data), 0);
        lines.line_max = max.max(1);
        lines
            .for_each(|l| out.push((l.at, l.len, l.terminated, l.over_long, l.bytes().to_vec())))
            .unwrap();
        out
    }

    #[test]
    fn lines_split_as_a_whole_read_splits_them() {
        let data = b"a\n\nbb\nccc";
        let want: Vec<&[u8]> = data.split(|b| *b == b'\n').collect();
        let got = all(data, 1 << 20);
        assert_eq!(got.iter().map(|l| l.4.as_slice()).collect::<Vec<_>>(), want);
        assert_eq!(got.iter().map(|l| (l.0, l.1, l.2)).collect::<Vec<_>>(), vec![(0, 2, true), (2, 1, true), (3, 3, true), (6, 3, false)]);
        assert!(all(b"", 8).is_empty(), "an empty file has no line (a whole read's one empty piece is no row)");
    }

    #[test]
    fn a_line_past_the_bound_is_consumed_not_held_and_the_offsets_stay_exact() {
        let got = all(b"ok\n0123456789\nnext\n", 4);
        assert_eq!(got, vec![(0, 3, true, false, b"ok".to_vec()), (3, 11, true, true, vec![]), (14, 5, true, false, b"next".to_vec())]);
    }

    #[test]
    fn a_tail_drops_its_partial_first_line() {
        let dir = std::env::temp_dir().join(format!("fleet-infra-lines-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("l.jsonl");
        std::fs::write(&path, b"first\nsecond\nthird\n").unwrap();
        let mut got = Vec::new();
        let end = Lines::tail(File::open(&path).unwrap(), 19, 10).unwrap().for_each(|l| got.push(l.bytes().to_vec())).unwrap();
        assert_eq!((got, end), (vec![b"third".to_vec()], 19));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_lines_are_read_to_string_then_lines() {
        for data in [&b"a\r\nb\n\nc\r"[..], b"", b"\n", b"x\ny\n", b"one"] {
            let want: Vec<String> = std::str::from_utf8(data).unwrap().lines().map(str::to_string).collect();
            let got: Vec<String> = Lines::new(Cursor::new(data), 0).text().map(Result::unwrap).collect();
            assert_eq!(got, want, "{data:?}");
        }
        let mut bad = Lines::new(Cursor::new(&b"ok\n\xff\nafter\n"[..]), 0).text();
        assert_eq!(bad.next().unwrap().unwrap(), "ok");
        assert_eq!(bad.next().unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(bad.next().is_none(), "the first fault ends the lines");
    }

    /// The tooth: a 64 MiB ledger read through here holds one window and one line, never the file.
    #[test]
    fn a_64_mib_ledger_reads_in_a_bounded_heap() {
        let line = format!("{{\"row\":\"{}\"}}\n", "x".repeat(1000));
        let data = line.repeat((64 << 20) / line.len() + 1).into_bytes();
        let (rows, peak) = crate::teeth::peak(|| {
            let mut n = 0usize;
            Lines::new(Cursor::new(&data), 0).for_each(|_| n += 1).unwrap();
            n
        });
        assert_eq!(rows, data.len() / line.len());
        assert!(peak < 1 << 20, "a line reader held {peak} bytes over a {} byte ledger", data.len());
        let (_, whole) = crate::teeth::peak(|| std::hint::black_box(data.to_vec()).split(|b| *b == b'\n').count());
        assert!(whole >= 64 << 20, "the counter sees a whole read ({whole} bytes)");
    }
}
