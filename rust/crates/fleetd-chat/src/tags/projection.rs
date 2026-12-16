//! `fleet q tagged` (gen3 chatread/tags.py:469-677). Count stored rows, not just this resident's posts.
//! Each lane's v2 cursor and counts move together. The projection body serializes queries.

use crate::statkey::{is_settled, stamp_of, Stamp};
use crate::store::{blake2b_hex, ChatStore, DM_PREFIX, STATE_SUBDIR};
use fleetd_infra::fs::{HeldDirectory, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;

const BUDGET: u64 = 128 << 20;
type Counts = BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>>;

#[derive(Deserialize, Serialize)]
struct Cursor {
    v: u8, dev: u64, ino: u64, size: u64, mtime_ns: i64, ctime_ns: i64,
    off: u64, proof: Option<String>, counts: Counts,
}

// Gen3 jsonl.mark_proof: prove the bytes immediately before the last complete line boundary.
fn proof(file: &File, off: u64) -> io::Result<String> {
    let mut buf = [0; 256];
    let n = off.min(buf.len() as u64);
    file.read_exact_at(&mut buf[..n as usize], off - n)?;
    Ok(blake2b_hex(&buf[..n as usize], 16))
}

impl Cursor {
    fn resume(dir: &HeldDirectory, name: &str, file: &File, stamp: Stamp) -> Option<Self> {
        let saved = dir.open_read(name.as_ref()).ok()?;
        let meta = saved.metadata().ok()?;
        if !meta.is_file() || meta.len() > 8 << 20 { return None; }
        let mark: Self = serde_json::from_reader(BufReader::new(saved.take(8 << 20))).ok()?;
        let same = (mark.dev, mark.ino, mark.size, mark.mtime_ns, mark.ctime_ns) == stamp;
        // Only a growing file can reuse a changed stamp. A matching partial cursor must also advance.
        if mark.v != 2 || mark.off == 0 || mark.off > mark.size || (mark.dev, mark.ino) != (stamp.0, stamp.1)
            || (!same && stamp.2 <= mark.size) { return None; }
        if !(same && is_settled(stamp) && mark.off == stamp.2) && mark.proof.as_ref()? != &proof(file, mark.off).ok()? {
            return None;
        }
        Some(mark)
    }
}

fn count(counts: &mut Counts, row: &Map<String, Value>) {
    let mut bump = |outcome: &str, tag: &str| {
        let sender = row.get("from").filter(|v| crate::render::truthy(Some(v))).map(crate::render::py_str).unwrap_or_default();
        let n = counts.entry(outcome.into()).or_default().entry(tag.into()).or_default().entry(sender).or_default();
        *n = n.saturating_add(1);
    };
    if let Some(items) = super::form(row) {
        for item in items { bump("sealed", item["tag"].as_str().unwrap()); }
    } else if let Some(tag) = row.get("text").and_then(Value::as_str).and_then(super::opened) {
        bump("unsealed", tag);
    }
}

fn fold(mut file: File, dir: Option<&HeldDirectory>, lane: &str, budget: &mut u64) -> io::Result<(Counts, bool)> {
    let meta = file.metadata()?;
    if !meta.is_file() { return Err(io::ErrorKind::InvalidData.into()); }
    let stamp @ (dev, ino, size, mtime_ns, ctime_ns) = stamp_of(&meta);
    let name = format!("{lane}.json");
    let saved = dir.and_then(|d| Cursor::resume(d, &name, &file, stamp));
    let (mut off, mut counts) = saved.map(|m| (m.off, m.counts)).unwrap_or_default();
    if off < size && *budget > 0 {
        file.seek(SeekFrom::Start(off))?;
        let mut input = BufReader::new((&file).take((size - off).min(*budget)));
        let mut line = Vec::new();
        while input.read_until(b'\n', &mut line)? != 0 {
            *budget -= line.len() as u64;
            if line.last() != Some(&b'\n') { break; }
            off += line.len() as u64;
            if let Ok(row) = serde_json::from_str(&String::from_utf8_lossy(&line)) { count(&mut counts, &row); }
            line.clear();
        }
        if let Some(dir) = dir {
            let mark = Cursor { v: 2, dev, ino, size, mtime_ns, ctime_ns, off, proof: Some(proof(&file, off)?), counts };
            // A failed checkpoint never loses this read; the next call folds from the preceding mark.
            if let Ok(bytes) = fleetd_infra::json::encode(&mark) {
                let _ = dir.replace_atomic(name.as_ref(), &bytes, ReplaceOptions { mode: 0o600 });
            }
            counts = mark.counts;
        }
    }
    Ok((counts, off == size))
}

/// Gen3's bound-store view. A missing namespace is empty; a failed listing or incomplete fold is not.
pub fn lines(store: &ChatStore) -> Vec<String> { view(store, BUDGET) }

fn view(store: &ChatStore, mut budget: u64) -> Vec<String> {
    let mut lanes = Vec::new();
    let mut unlisted = Vec::new();
    for (dm, ns) in [(false, "room"), (true, "dm")] {
        if crate::readop::list_rooms_into(store, dm, &mut lanes).is_err() { unlisted.push(ns); }
    }
    // The bus root may be a link. Below it, neither a lane nor a cursor may redirect the read or write.
    let root = store.chat_dir.canonicalize().and_then(|p| HeldDirectory::open(&p)).ok();
    let dm = root.as_ref().and_then(|r| r.open_dir_child("dm".as_ref()).ok());
    let cursors = root.as_ref().filter(|_| !lanes.is_empty()).and_then(|r| {
        r.open_or_create_dir_child(STATE_SUBDIR.as_ref()).ok()?.open_or_create_dir_child(super::FIELD.as_ref()).ok()
    });
    let mut got = BTreeMap::<_, u64>::new();
    let mut unread = Vec::new();
    let mut behind = 0;
    for lane in &lanes {
        let parent = if lane.starts_with(DM_PREFIX) { &dm } else { &root };
        let path = store.room_key_path(lane);
        let result = parent.as_ref().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
            .and_then(|d| d.open_read(path.file_name().unwrap()))
            .and_then(|file| fold(file, cursors.as_ref(), lane, &mut budget));
        let Ok((counts, caught)) = result else { unread.push(lane.as_str()); continue };
        if !caught { behind += 1; }
        for (outcome, tags) in counts {
            if !matches!(outcome.as_str(), "sealed" | "unsealed") { continue; }
            for (tag, senders) in tags {
                for (sender, n) in senders {
                    let sum = got.entry((outcome.clone(), tag.clone(), sender)).or_default();
                    *sum = sum.saturating_add(n);
                }
            }
        }
    }
    let plural = |n| if n == 1 { "" } else { "s" };
    let mut note = format!("state/tagged cursors over {} lanes", lanes.len());
    if !unlisted.is_empty() {
        note += &format!("; UNKNOWN the {} namespace{} would not list", unlisted.join(" and "), plural(unlisted.len()));
    }
    if !unread.is_empty() {
        unread.sort_unstable();
        note += &format!("; UNKNOWN {} lane{} could not be read ({})", unread.len(), plural(unread.len()), unread[..unread.len().min(3)].join(", "));
    }
    if behind > 0 {
        note += &format!("; {behind} lane{} not yet folded (the per-call budget stopped short)", plural(behind));
    }
    if got.is_empty() {
        let status = if unlisted.is_empty() && unread.is_empty() && behind == 0 { "none in the chat store" }
            else { "UNKNOWN, no tagged row was read and the store was not read whole" };
        return vec![format!("tagged rows: {status} ({note}; a row that opens with <say>, <fact>, <claim>, <ask>, <verdict> or <finding> is counted)")];
    }
    let mut totals = BTreeMap::<_, [u64; 2]>::new();
    for ((outcome, tag, _), n) in &got {
        let total = &mut totals.entry(tag).or_default()[usize::from(outcome != "sealed")];
        *total = total.saturating_add(*n);
    }
    let summary = totals.into_iter().map(|(tag, [s, u])| format!("{tag} {s} sealed / {u} unsealed")).collect::<Vec<_>>().join(", ");
    let mut out = vec![format!("tagged rows in the chat store, {note}: {summary}")];
    let mut rows: Vec<_> = got.into_iter().collect();
    rows.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    for ((outcome, tag, sender), n) in rows { out.push(format!("  {outcome:<8} {tag:<8} {sender:<28} {n}")); }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn fixture(test: impl FnOnce(&ChatStore)) {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("tagged-{}-{stamp}", std::process::id()));
        let store = ChatStore::new(root.join("chat"), &root);
        store.ensure_dirs().unwrap();
        test(&store);
        fs::remove_dir_all(root).unwrap();
    }

    const ROW: &str = "{\"from\":\"seat-x\",\"text\":\"<say>one</say>\"}\n";

    #[test]
    fn partial_marks_resume_and_only_count_complete_lines() {
        fixture(|store| {
            assert!(lines(store)[0].contains("none in the chat store"));
            let path = store.room_path("node-a");
            fs::write(&path, ROW.repeat(2)).unwrap();
            let short = view(store, 1);
            assert!(short[0].contains("UNKNOWN") && short[0].contains("1 lane not yet folded"));
            let first = view(store, ROW.len() as u64);
            assert!(first[0].contains("1 lane not yet folded") && first[0].contains("1 unsealed"));
            let second = view(store, ROW.len() as u64);
            assert!(second[0].contains("2 unsealed") && !second[0].contains("not yet folded"));
            assert_eq!(second, view(store, 0));
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(ROW.trim_end().as_bytes()).unwrap();
            assert!(lines(store)[0].contains("2 unsealed"));
            writeln!(file).unwrap();
            assert!(lines(store)[0].contains("3 unsealed"));
        });
    }

    #[test]
    fn rewritten_replaced_and_truncated_rooms_drop_old_counts() {
        fixture(|store| {
            let path = store.room_path("node-a");
            fs::write(&path, ROW.repeat(12)).unwrap();
            assert!(lines(store)[0].contains("12 unsealed"));
            fs::write(&path, ROW.repeat(12).replacen("say", "ask", 1)).unwrap();
            File::open(&path).unwrap().set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
            assert!(lines(store)[0].contains("ask 0 sealed / 1 unsealed, say 0 sealed / 11 unsealed"));
            fs::write(&path, ROW).unwrap();
            assert!(lines(store)[0].contains("say 0 sealed / 1 unsealed"));
            fs::write(&path, ROW.replace("say", "ask").repeat(2)).unwrap();
            assert!(lines(store)[0].ends_with("ask 0 sealed / 2 unsealed"));
            let replacement = path.with_extension("new");
            fs::write(&replacement, ROW.repeat(3)).unwrap();
            fs::rename(replacement, path).unwrap();
            assert!(lines(store)[0].ends_with("say 0 sealed / 3 unsealed"));
        });
    }

    #[test]
    fn unsafe_namespaces_are_unknown_and_cursor_links_cannot_redirect_writes() {
        fixture(|store| {
            let dm = store.chat_dir.join("dm");
            fs::remove_dir(&dm).unwrap();
            std::os::unix::fs::symlink(&store.global_dir, dm).unwrap();
            std::os::unix::fs::symlink(&store.global_dir, store.state_family_dir("tagged")).unwrap();
            assert!(lines(store)[0].contains("UNKNOWN the dm namespace would not list"));
            fs::write(store.room_path("node-a"), ROW).unwrap();
            let got = lines(store);
            assert!(got[0].contains("UNKNOWN") && got[0].contains("1 unsealed"));
            assert!(!store.global_dir.join("node-a.json").exists());
        });
    }
}
