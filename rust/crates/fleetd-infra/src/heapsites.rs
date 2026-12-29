//! What each call site of this program holds, from the allocator's own heap profile ([`crate::alloc::dump_heap_profile`]).
//! One reading for the whole process: every live block is charged to the innermost function of a fleet crate on the stack
//! that asked for it, with the nearest caller in another module beside it, so no structure has to report itself. Bytes are
//! scaled up from the samples as jeprof does. The names come from the program's own symbol table.

use std::collections::BTreeMap;
use std::io::{BufReader, Error, ErrorKind, Read, Result};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The live bytes one call site holds. `site` is `function < caller`; its first part is the crate.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Site {
    pub site: String,
    pub bytes: u64,
    pub blocks: u64,
}

impl Site {
    /// The crate the bytes are charged to, or None where no frame of the stack had a fleet function's name.
    pub fn owner(&self) -> Option<&str> {
        self.site.split("::").next().filter(|c| is_ours(c))
    }
}

const NO_NAME: &str = "no fleet frame";

fn is_ours(name: &str) -> bool {
    name.starts_with("fleetd_")
}

/// Every call site in the profile at `dump`, the biggest first.
pub fn read(dump: &Path, names: &Names) -> Result<Vec<Site>> {
    let text = std::fs::read_to_string(dump)?;
    let bad = |what: &str| Error::new(ErrorKind::InvalidData, format!("heap profile: {what}"));
    let rate: f64 = text.strip_prefix("heap_v2/").and_then(|t| t.lines().next()?.parse().ok()).ok_or_else(|| bad("no sample rate"))?;
    let (blocks, maps) = text.split_once("MAPPED_LIBRARIES:").ok_or_else(|| bad("no map of the program"))?;
    let (base, end) = mapped(maps, &names.program).ok_or_else(|| bad("the program is not in its map"))?;
    let mut stacks = Vec::new();
    for block in blocks.split("\n@ ").skip(1) {
        let mut lines = block.lines();
        let Some(stack) = lines.next() else { continue };
        let total = lines.next().and_then(|l| l.trim().strip_prefix("t*: "));
        let Some((n, b)) = total.and_then(|t| t.split_once(": ")).and_then(|(n, b)| Some((n.parse::<u64>().ok()?, b.split(' ').next()?.parse::<u64>().ok()?))) else {
            continue;
        };
        if n == 0 {
            continue;
        }
        let scale = 1.0 / (1.0 - (-(b as f64 / n as f64) / rate).exp());
        // A return address points past its call.
        let at = stack.split(' ').filter_map(|a| u64::from_str_radix(a.trim_start_matches("0x"), 16).ok());
        let at: Vec<u64> = at.filter(|a| (base + 1..end).contains(a)).map(|a| a - base - 1).collect();
        stacks.push((at, (b as f64 * scale) as u64, (n as f64 * scale) as u64));
    }
    let mut wanted: Vec<u64> = stacks.iter().flat_map(|s| s.0.iter().copied()).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let names: BTreeMap<u64, String> = wanted.into_iter().filter_map(|a| Some((a, names.at(a)?))).collect();
    let mut by: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for (stack, bytes, blocks) in stacks {
        let mut ours = stack.iter().filter_map(|a| names.get(a)).filter(|f| is_ours(f) && !f.starts_with("fleetd_infra::heap") && !f.starts_with("fleetd_infra::alloc"));
        let mut site = ours.next().map_or_else(|| NO_NAME.to_owned(), String::clone);
        let module = |f: &str| f.split("::").take(2).map(str::to_owned).collect::<Vec<_>>();
        if let Some(caller) = ours.find(|f| module(f) != module(&site)) {
            site = format!("{site} < {caller}");
        }
        let held = by.entry(site).or_default();
        held.0 += bytes;
        held.1 += blocks;
    }
    let mut out: Vec<Site> = by.into_iter().map(|(site, (bytes, blocks))| Site { site, bytes, blocks }).collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.bytes));
    Ok(out)
}

/// Where `program` was mapped: the address its file begins at, and the end of its last part.
fn mapped(maps: &str, program: &Path) -> Option<(u64, u64)> {
    let own = std::fs::read_link(program).unwrap_or_else(|_| program.to_path_buf());
    let name = own.file_name()?.to_str()?.trim_end_matches(" (deleted)");
    let mut found: Option<(u64, u64)> = None;
    for line in maps.lines() {
        let path = line.trim_end_matches(" (deleted)");
        if !path.rsplit_once('/').is_some_and(|(_, file)| file == name) {
            continue;
        }
        let mut words = line.split_whitespace();
        let (start, end) = words.next()?.split_once('-')?;
        let hex = |s: &str| u64::from_str_radix(s, 16).ok();
        let offset = hex(words.nth(1)?)?;
        found = Some((found.map_or(hex(start)?.checked_sub(offset)?, |f| f.0), hex(end)?));
    }
    found
}

/// The functions of one program, by its symbol table: read through once for a version (eight bytes a function are kept),
/// while the text of a name is read where a profile asks for it.
pub struct Names {
    program: PathBuf,
    file: std::fs::File,
    /// Where the names' text begins in the file.
    texts: u64,
    /// Each function's start and its name's place in the text, by start.
    starts: Vec<(u32, u32)>,
}

impl Names {
    /// This process's own, read at the first call.
    pub fn own() -> Result<&'static Names> {
        static OWN: OnceLock<Names> = OnceLock::new();
        if let Some(names) = OWN.get() {
            return Ok(names);
        }
        let names = Names::of(Path::new("/proc/self/exe"))?;
        Ok(OWN.get_or_init(|| names))
    }

    pub fn of(program: &Path) -> Result<Names> {
        let file = std::fs::File::open(program)?;
        let part = |at: u64, len: usize| -> Result<Vec<u8>> {
            let mut buf = vec![0; len];
            file.read_exact_at(&mut buf, at).map(|()| buf)
        };
        let num = |b: &[u8], at: usize, len: usize| b[at..at + len].iter().rev().fold(0u64, |n, x| n << 8 | u64::from(*x));
        let none = || Error::new(ErrorKind::InvalidData, format!("{}: no symbol table", program.display()));
        let head = part(0, 64)?;
        if !head.starts_with(b"\x7fELF\x02\x01") {
            return Err(none());
        }
        let sections = part(num(&head, 0x28, 8), (num(&head, 0x3c, 2) * 64) as usize)?;
        let sections = sections.as_chunks::<64>().0;
        let table = sections.iter().find(|s| num(*s, 4, 4) == 2).ok_or_else(none)?;
        let texts = sections.get(num(table, 40, 4) as usize).map(|s| num(s, 24, 8)).ok_or_else(none)?;
        let mut from = file.try_clone()?;
        std::io::Seek::seek(&mut from, std::io::SeekFrom::Start(num(table, 24, 8)))?;
        let mut rows = BufReader::with_capacity(1 << 18, from.take(num(table, 32, 8)));
        let mut row = [0u8; 24];
        let mut starts = Vec::new();
        while rows.read_exact(&mut row).is_ok() {
            if let (2, Ok(start @ 1..)) = (row[4] & 15, u32::try_from(num(&row, 8, 8))) {
                starts.push((start, num(&row, 0, 4) as u32));
            }
        }
        starts.sort_unstable();
        starts.shrink_to_fit();
        Ok(Names { program: program.to_path_buf(), file, texts, starts })
    }

    /// The function that holds `at`: the last one that starts at or before it.
    fn at(&self, at: u64) -> Option<String> {
        let n = self.starts.partition_point(|s| u64::from(s.0) <= at).checked_sub(1)?;
        let mut text = [0u8; 512];
        let len = self.file.read_at(&mut text, self.texts + u64::from(self.starts[n].1)).ok()?;
        Some(path_of(&String::from_utf8_lossy(text[..len].split(|b| *b == 0).next()?)))
    }
}

/// `crate::module::function` from a symbol in Rust's v0 names (`_RNvNtCs1_11fleetd_land3log5whole`): the words that carry
/// their own length, up to the type arguments, which name a crate again. Any other symbol is answered as it stands.
fn path_of(symbol: &str) -> String {
    let Some(mut rest) = symbol.strip_prefix("_R") else {
        return symbol.to_owned();
    };
    let mut path: Vec<&str> = Vec::new();
    while let Some(tag) = rest.chars().next() {
        if tag.is_ascii_digit() {
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let word = rest[digits..].strip_prefix('_').unwrap_or(&rest[digits..]);
            let Some((word, after)) = rest[..digits].parse().ok().and_then(|n| word.split_at_checked(n)) else { break };
            if path.len() == 6 || path.first() == Some(&word) {
                break;
            }
            if !word.is_empty() {
                path.push(word);
            }
            rest = after;
        } else if matches!(tag, 's' | 'B' | 'L' | 'G' | 'K') {
            // A number in base 62 that ends in `_`: a disambiguator, a word said before, a lifetime, a constant.
            rest = rest.split_once('_').map_or("", |(_, after)| after);
        } else {
            // `N` has one more letter, the kind of name that follows.
            rest = rest.get(if tag == 'N' { 2 } else { 1 }..).unwrap_or("");
        }
    }
    path.join("::")
}
