//! Replay one landing log through a fold under the writer this tree ships: `log_replay DATA_DIR [NOW_MS]`.
//! DATA_DIR holds `fleet-dev.jsonl` (a copy of the live log) and `project-row.txt` (the
//! `land.next.projects` row for fleet-dev). Times the decode paths `fleet land unread` and
//! `fleet land where` ride (`log::read`, `heads::with_lifecycle`, `heads::landings`,
//! `heads::behind`, `unread::flagged_in_log`) on the unfolded file, then folds a copy —
//! compact digests on by default, or the program-25 wire form when the caller sets
//! `FLEET_LAND_LOG_P25=1` in this process's environment — probes the folded file the same
//! way, and dumps every decoded entry as JSONL to `entries-<form>.jsonl` so the two runs'
//! outputs can be `cmp`ed byte for byte. Run it twice, the second time with the variable set;
//! the unfolded probe prints only on the first (digest) run because the unfolded file does
//! not depend on the writer.

use fleetd_land::kinds::{Oid, Project};
use fleetd_land::log::{read, Event, Log, Rows};
use fleetd_land::{heads, project, unread};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

struct Probe<'a> {
    ancestors: &'a unread::AncestorLookup<'a>,
    family_of: &'a dyn Fn(&str) -> Option<String>,
    commits: &'a [Oid],
    project: &'a Project,
}

struct Out {
    entries: usize,
    lifecycle: usize,
    landings: usize,
    behind: String,
    unread: usize,
    read: std::time::Duration,
    /// sha256 over each probe's whole answer, lifecycle/landings/answers as JSON, behind/unread as Debug:
    /// equal sums across the unfolded, p25 and digest logs are the parity the counts only suggest.
    sums: [String; 5],
    /// The answers themselves, kept so a digest run can show where its folded probe first differs.
    texts: [String; 5],
}

/// What the three answers that read the landing record say of `path` at `now_ms`, as one text: the stand of main's head (`fleet q main`), the late and silent lines beside it, and the open reds (`heads::open_reds_of`, the red search).
fn answers(path: &Path, now_ms: u64) -> Result<String, String> {
    let mut state = heads::WatchShown::default();
    let shown = heads::show_watch(path, &mut state, now_ms, true, now_ms, None).map_err(|e| format!("{e:?}"))?;
    let (late, silent) = shown.unwrap_or_default();
    let reds = heads::open_reds_of(path).map_err(|e| format!("{e:?}"))?;
    Ok(format!(
        "head_commit {:?}\nhead_stand {:?}\nlate {:?}\nsilent {:?}\nreds {:?}",
        state.head_commit,
        state.head_stand,
        late,
        silent,
        reds,
    ))
}

impl Probe<'_> {
    /// `label` names the dump files (`unfolded`, `digest`, `p25`) written beside the probed log.
    fn run(&self, path: &Path, label: &str, now_ms: u64) -> Out {
        let t = Instant::now();
        let entries = read(path).expect("the copy reads");
        let read_t = t.elapsed();
        let life = heads::with_lifecycle(path, true, |rows| rows.to_vec()).expect("lifecycle fold");
        let land = heads::landings(path).expect("landings");
        let behind = heads::behind(path, self.commits).expect("behind");
        let flagged = unread::flagged_in_log(path, self.ancestors, self.family_of, self.project).expect("flagged unread");
        let answers = answers(path, now_ms).expect("the three answers read");
        let texts = [
            serde_json::to_string(&life).unwrap(),
            serde_json::to_string(&land).unwrap(),
            format!("{behind:?}"),
            format!("{flagged:?}"),
            answers,
        ];
        let sums = texts.each_ref().map(|t| fleetd_infra::crypto::sha256_hex(t.as_bytes()));
        // One entry per line so `diff` names the rows that part, not just the byte they start at.
        if let Some(dir) = path.parent() {
            for (name, rows) in [("lifecycle", &life), ("landings", &land)] {
                let mut dump = String::with_capacity(rows.len() * 256);
                for e in rows.iter() {
                    dump.push_str(&serde_json::to_string(e).unwrap());
                    dump.push('\n');
                }
                std::fs::write(dir.join(format!("probe-{name}-{label}.jsonl")), dump).unwrap();
            }
            std::fs::write(dir.join(format!("probe-behind-{label}.txt")), &texts[2]).unwrap();
            std::fs::write(dir.join(format!("probe-unread-{label}.txt")), &texts[3]).unwrap();
            std::fs::write(dir.join(format!("probe-answers-{label}.txt")), &texts[4]).unwrap();
        }
        Out {
            entries: entries.len(),
            lifecycle: life.len(),
            landings: land.len(),
            behind: format!("{behind:?}"),
            unread: flagged.len(),
            read: read_t,
            sums,
            texts,
        }
    }
}

fn trigger_fold(path: &Path, now_ms: u64) {
    let rows = Rows::open(path).expect("the copy opens for append");
    rows.append_all(now_ms, vec![Event::Beat { tally: None, part: "replay".into(), round: 0, did: "replay fold trigger".into(), ended: None }])
        .expect("one append triggers the fold");
    drop(rows);
}

fn main() {
    let dir = PathBuf::from(fleetd_infra::argv::process_args().into_iter().next().expect("usage: log_replay DATA_DIR [NOW_MS]"));
    // The fold's young/old split reads the Beat's at_ms as "now"; wall clock would make the
    // two runs fold at different points. The caller passes one NOW_MS to both runs.
    let now_ms = fleetd_infra::argv::process_args().get(1).map(|s| s.parse::<u64>().expect("NOW_MS is epoch ms")).unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    });
    let src = dir.join("fleet-dev.jsonl");
    let before_bytes = std::fs::metadata(&src).unwrap().len();
    // The writer latches compact_digests at Rows::open; the environment is the only switch,
    // set by the caller for the p25 run. Reading it here only names the output files.
    let p25 = std::env::var_os("FLEET_LAND_LOG_P25").is_some();
    let tag = if p25 { "p25" } else { "digest" };

    let row = std::fs::read_to_string(dir.join("project-row.txt")).unwrap();
    let project: Project = project::named("fleet-dev", &[row]).expect("the fleet-dev project row names");
    let ancestors: &unread::AncestorLookup<'_> = &|need: &[&Oid]| {
        Ok(need.iter().map(|o| (*o).clone()).collect())
    };
    let family_of = &|_seat: &str| -> Option<String> { None };
    let commits = [
        Oid::try_from("b3e1d10ce1bca0d794d68c737aab05ef58ba8627".to_owned()).unwrap(),
        Oid::try_from("463579c91fc2b16702801e5d14fb11533ac0d5b8".to_owned()).unwrap(),
    ];
    let probe = Probe { ancestors, family_of, commits: &commits, project: &project };

    // ---- unfolded form: reader cost independent of the writer, printed once (digest run) ----
    let full = if p25 {
        None
    } else {
        let t = Instant::now();
        Some((probe.run(&src, "unfolded", now_ms), ms(t)))
    };

    // ---- folded copy under this run's writer form ----
    let folded = dir.join(format!("folded-{tag}.jsonl"));
    std::fs::copy(&src, &folded).unwrap();
    trigger_fold(&folded, now_ms);
    let folded_bytes = std::fs::metadata(&folded).unwrap().len();

    let t = Instant::now();
    let f = probe.run(&folded, &tag, now_ms);
    let t_all_f = ms(t);

    // Decoded-entry dump: the parity check is `cmp entries-digest.jsonl entries-p25.jsonl`.
    let entries_path = dir.join(format!("entries-{tag}.jsonl"));
    let entries = read(&folded).expect("folded reads");
    let mut dump = std::fs::File::create(&entries_path).unwrap();
    for entry in &entries {
        writeln!(dump, "{}", serde_json::to_string(entry).unwrap()).unwrap();
    }

    println!("[{}] bytes: {before_bytes} -> {folded_bytes} ({:.2}x smaller)", tag, before_bytes as f64 / folded_bytes.max(1) as f64);
    let sums_line = |o: &Out| format!("sha256 lifecycle={} landings={} behind={} unread={}", o.sums[0], o.sums[1], o.sums[2], o.sums[3]);
    if let Some((o, t_all)) = &full {
        println!("[unfolded] entries {} | lifecycle {} | landings {} | behind {} | unread {}", o.entries, o.lifecycle, o.landings, o.behind, o.unread);
        println!("[unfolded] TIMING ms: read {:.0} | all five {:.0}", o.read.as_secs_f64() * 1000.0, t_all);
        println!("[unfolded] {}", sums_line(o));
    }
    println!("[{tag}] entries {} | lifecycle {} | landings {} | behind {} | unread {}", f.entries, f.lifecycle, f.landings, f.behind, f.unread);
    println!("[{tag}] TIMING ms: read {:.0} | all five {:.0}", f.read.as_secs_f64() * 1000.0, t_all_f);
    println!("[{tag}] {}", sums_line(&f));
    // Where the folded probe first parts from the unfolded one, when it does.
    if let Some((o, _)) = &full {
        for (name, i) in [("lifecycle", 0), ("landings", 1), ("behind", 2), ("unread", 3), ("answers", 4)] {
            if o.texts[i] != f.texts[i] {
                let (a, b) = (&o.texts[i], &f.texts[i]);
                let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
                let lo = at.saturating_sub(120);
                let hi = |s: &str| String::from_utf8_lossy(&s.as_bytes()[lo..(at + 160).min(s.len())]).into_owned();
                println!("[{tag}] DIFF {name} at byte {at} (lens {} vs {}): unfolded …{}…", a.len(), b.len(), hi(a));
                println!("[{tag}] DIFF {name} same spot: digest …{}…", hi(b));
            }
        }
        // Field-level diff of the two JSON answers: objects recurse, arrays and scalars
        // count whole, so each differing field names itself once per entry.
        for (name, i) in [("lifecycle", 0), ("landings", 1)] {
            let va: Vec<serde_json::Value> = serde_json::from_str(&o.texts[i]).unwrap();
            let vb: Vec<serde_json::Value> = serde_json::from_str(&f.texts[i]).unwrap();
            let mut counts = std::collections::BTreeMap::<String, usize>::new();
            let mut nd = 0usize;
            for (u, v) in va.iter().zip(vb.iter()) {
                if u != v {
                    nd += 1;
                    field_diffs(u, v, "$", &mut counts);
                }
            }
            println!("[{tag}] FIELD-DIFF {name}: {nd} of {} paired entries differ (lens {} vs {})", va.len().min(vb.len()), va.len(), vb.len());
            for (p, c) in counts.iter().take(40) {
                println!("[{tag}]   {c:6} {p}");
            }
            if va.len() != vb.len() {
                println!("[{tag}]   LENGTH {} vs {}", va.len(), vb.len());
            }
        }
    }
}

/// Accumulate `path` for every leaf where two JSON values part; objects recurse, everything else counts whole.
fn field_diffs(a: &serde_json::Value, b: &serde_json::Value, path: &str, out: &mut std::collections::BTreeMap<String, usize>) {
    if let (serde_json::Value::Object(x), serde_json::Value::Object(y)) = (a, b) {
        for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
            let p = format!("{path}.{k}");
            match (x.get(k), y.get(k)) {
                (Some(u), Some(v)) => field_diffs(u, v, &p, out),
                _ => *out.entry(p).or_default() += 1,
            }
        }
    } else if a != b {
        *out.entry(path.to_string()).or_default() += 1;
    }
}
