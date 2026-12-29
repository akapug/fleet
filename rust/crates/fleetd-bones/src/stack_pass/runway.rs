//! The rate is what free space LOST, so a pass that frees as much as is written reads as no fill at all. It is the smaller
//! of the whole history's rate and its later half's: a large copy that has ended is not a disk that is filling.

use super::{LayerState, StackItem};
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// One disk: the watched path, its free bytes now, and the hours they last (None: it is not filling).
#[derive(Clone, Debug, PartialEq)]
pub struct Runway {
    pub path: String,
    pub free: u64,
    pub hours: Option<f64>,
}

/// Where the trash pass keeps its history under the fleet's state dir, unless `trash.manifest_dir` moves it.
const HISTORY: &str = ".state/trash-reap/disk-fill.json";
/// The shortest history a rate is read from: the same day's first three hours alone said 28 h, and the next five took it back.
const MIN_SPAN_S: f64 = 6.0 * 3600.0;

fn lost_per_h(samples: &[(f64, u64)]) -> Option<f64> {
    let (first, last) = (samples.first()?, samples.last()?);
    let span_h = (last.0 - first.0) / 3600.0;
    (span_h > 0.0).then(|| (first.1 as f64 - last.1 as f64) / span_h)
}

/// The hours `samples` ((at, free bytes), oldest first, the last one now) say are left; None when the disk is not filling,
/// Err when they span too little to say.
pub fn hours_left(samples: &[(f64, u64)]) -> Result<Option<f64>, String> {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else { return Err("no sample".into()) };
    if last.0 - first.0 < MIN_SPAN_S {
        return Err(format!("{:.1} h of history, under 6 h", (last.0 - first.0) / 3600.0));
    }
    let half = last.0 - (last.0 - first.0) / 2.0;
    let later = &samples[samples.iter().position(|s| s.0 >= half).unwrap_or(0)..];
    let rate = lost_per_h(samples).ok_or("no history span")?.min(lost_per_h(later).ok_or("no span in later half")?);
    Ok((rate > 0.0).then(|| last.1 as f64 / rate))
}

/// Every watched disk the history at `global` knows, read now; None where no trash pass has kept one yet.
pub fn read(global: &Path, paths: &[String], now: f64) -> Option<Result<Vec<Runway>, String>> {
    let file = global.join(HISTORY);
    let raw = match fleetd_infra::filecache::read_bounded(&file, 4 << 20) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Err(format!("{}: {:?}", file.display(), e.kind()))),
    };
    let Ok(Value::Object(roots)) = serde_json::from_slice::<Value>(&raw) else {
        return Some(Err(format!("{} is not a JSON object", file.display())));
    };
    let device = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
    let (mut out, mut seen) = (Vec::new(), Vec::new());
    for path in paths {
        let at = match path.strip_prefix('~') {
            Some(rest) => match std::env::var_os("HOME") {
                Some(home) => Path::new(&home).join(rest.trim_start_matches('/')),
                None => continue,
            },
            None => Path::new(path).to_path_buf(),
        };
        let Some(dev) = device(&at) else { continue };
        if seen.contains(&dev) {
            continue;
        }
        seen.push(dev);
        let space = match fleetd_infra::fs::statvfs(&at) {
            Ok(s) => s,
            Err(e) => return Some(Err(format!("statvfs {path}: {:?}", e.kind()))),
        };
        // Two trash roots may share a disk: the longer history speaks for it. A sample of another size is another disk.
        let samples = roots
            .iter()
            .filter(|(root, _)| device(Path::new(root)) == Some(dev))
            .filter_map(|(_, rows)| {
                let kept: Vec<(f64, u64)> = rows
                    .as_array()?
                    .iter()
                    .filter_map(|r| Some((r.get(0)?.as_f64()?, r.get(1)?.as_u64()?, r.get(2)?.as_u64()?)))
                    .filter(|(at, _, size)| *size == space.total && *at < now)
                    .map(|(at, free, _)| (at, free))
                    .collect();
                Some(kept)
            })
            .max_by_key(Vec::len);
        let Some(mut samples) = samples.filter(|s| !s.is_empty()) else { continue };
        samples.push((now, space.avail));
        if let Ok(hours) = hours_left(&samples) {
            out.push(Runway { path: path.clone(), free: space.avail, hours });
        }
    }
    Some(Ok(out))
}

/// The hub layer's item: broken when a disk lasts under `min_h` hours, naming it, its free space and the hours.
pub fn item(read: &Option<Result<Vec<Runway>, String>>, min_h: f64) -> Option<StackItem> {
    let bar = format!(">= {}h at the rate it fills", super::fmt_g(min_h));
    let disks = match read {
        None => return None,
        Some(Err(why)) => return Some(StackItem::new("disk lasts", LayerState::Unmeasured, why.clone(), bar)),
        Some(Ok(disks)) if disks.is_empty() => {
            return Some(StackItem::new("disk lasts", LayerState::Unmeasured, "no disk with 6 h of history and a rate in the later half", bar));
        }
        Some(Ok(disks)) => disks,
    };
    let say = |d: &Runway| match d.hours {
        Some(h) => format!("{} {:.0}h ({:.0} GB free)", d.path, h, d.free as f64 / 1e9),
        None => format!("{} is not filling ({:.0} GB free)", d.path, d.free as f64 / 1e9),
    };
    let short: Vec<&Runway> = disks.iter().filter(|d| d.hours.is_some_and(|h| h < min_h)).collect();
    let (state, named) = if short.is_empty() { (LayerState::Ok, disks.iter().collect()) } else { (LayerState::Broken, short) };
    Some(StackItem::new("disk lasts", state, named.into_iter().map(say).collect::<Vec<_>>().join("; "), bar))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    fn hourly(free: &[u64]) -> Vec<(f64, u64)> {
        free.iter().enumerate().map(|(h, f)| (h as f64 * 3600.0, f * GB)).collect()
    }

    #[test]
    fn the_day_the_work_disk_filled_is_told_fifteen_hours_before_a_person_saw_it() {
        let day = [268, 258, 249, 240, 241, 237, 234, 222, 217, 211, 204, 182, 181, 180, 165, 163, 156, 152, 138, 113, 106, 92];
        let first = (2..=day.len()).find(|n| hours_left(&hourly(&day[..*n])).is_ok_and(|h| h.is_some_and(|h| h < 48.0)));
        assert_eq!(first, Some(8), "at the eighth sample, 222 GB free");
        let last = hours_left(&hourly(&day)).unwrap().unwrap();
        assert!((10.0..13.0).contains(&last), "{last}");
    }

    #[test]
    fn a_copy_that_ended_and_a_disk_that_is_cleaned_as_fast_as_it_fills_are_no_alarm() {
        assert_eq!(hours_left(&hourly(&[300, 200, 100, 100, 100, 100, 100])), Ok(None), "a copy that ended");
        assert_eq!(hours_left(&hourly(&[100, 90, 100, 90, 100, 90, 100])), Ok(None), "cleaned as fast as it fills");
        assert!(hours_left(&[(0.0, GB), (600.0, 0)]).is_err(), "ten minutes say nothing");
    }

    #[test]
    fn the_item_names_the_short_disk_and_is_absent_where_nothing_was_kept() {
        let disk = |path: &str, hours| Runway { path: path.into(), free: 92 * GB, hours };
        assert_eq!(item(&None, 48.0), None);
        let broken = item(&Some(Ok(vec![disk("/", None), disk("/work", Some(11.2))])), 48.0).unwrap();
        assert_eq!((broken.state, broken.reading.as_str()), (LayerState::Broken, "/work 11h (92 GB free)"));
        assert_eq!(item(&Some(Ok(vec![disk("/", Some(150.0))])), 48.0).unwrap().state, LayerState::Ok);
        assert_eq!(item(&Some(Err("unreadable".into())), 48.0).unwrap().state, LayerState::Unmeasured);
    }

    #[test]
    fn the_history_is_read_for_the_disk_the_path_is_on_and_a_broken_file_is_said() {
        let dir = std::env::temp_dir().join(format!("runway-{}", std::process::id()));
        let kept = dir.join(".state/trash-reap");
        std::fs::create_dir_all(&kept).unwrap();
        let here = dir.to_string_lossy().into_owned();
        let space = fleetd_infra::fs::statvfs(&dir).unwrap();
        assert_eq!(read(&dir, std::slice::from_ref(&here), 90_000.0), None, "no pass has kept a history yet");
        let rows = |size: u64| serde_json::json!({&here: [[0.0, space.avail + 100 * GB, size], [80_000.0, space.avail + 10 * GB, size]]}).to_string();
        std::fs::write(kept.join("disk-fill.json"), rows(space.total)).unwrap();
        let got = read(&dir, std::slice::from_ref(&here), 90_000.0).unwrap().unwrap();
        assert!(got.len() == 1 && got[0].hours.is_some(), "{got:?}");
        std::fs::write(kept.join("disk-fill.json"), rows(space.total + 1)).unwrap();
        assert_eq!(read(&dir, std::slice::from_ref(&here), 90_000.0), Some(Ok(Vec::new())), "another disk's samples");
        std::fs::write(kept.join("disk-fill.json"), "[").unwrap();
        assert!(read(&dir, std::slice::from_ref(&here), 90_000.0).unwrap().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
