//! Real-size 10k/hr scale checks folded into `land_scoreboard` (`--scale [CASE...]`).
use crate::{fast_import, git, git_command, oid, part, running, this_commit, Rng};
use fleetd_infra::crypto::sha256_hex;
use fleetd_land::bad::Bad;
use fleetd_land::choose::{Before as PastRed, Chooser, Known as ChooseKnown, Rules as ChooseRules};
use fleetd_land::clocks::Clocks;
use fleetd_land::enter_merge::{Before as MergeBefore, Merged, Merger, Pass, Repo, Take, Went};
use fleetd_land::kinds::{Answer, ChangeId, Check, Landed, Oid, Place, Proof, TestId, Touched};
use fleetd_land::log::{Entry, Event, Log, Rows};
use fleetd_land::seams::Choose;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::{fmt::Write as _, fs::{self, OpenOptions}, io::{BufWriter, Write}, path::{Path, PathBuf}, process::Command};
use std::sync::{atomic::{AtomicU64, AtomicUsize, Ordering}, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const CRATES: &[(&str, usize, usize, usize, &[&str])] = &[
    ("fleetd-infra", 112, 452, 8, &[]),
    ("fleetd-judge", 13, 68, 2, &["fleetd-infra"]),
    ("fleetd-bones", 148, 773, 6, &["fleetd-infra"]),
    ("fleetd-fab", 226, 1870, 10, &["fleetd-infra", "fleetd-judge"]),
    ("fleetd-seats", 545, 2954, 22, &["fleetd-bones", "fleetd-infra"]),
    ("fleetd-store", 153, 558, 12, &["fleetd-bones", "fleetd-fab", "fleetd-infra", "fleetd-seats"]),
    ("fleetd-actuators", 48, 273, 4, &["fleetd-bones", "fleetd-infra", "fleetd-seats", "fleetd-store"]),
    ("fleetd-chat", 214, 1054, 6, &["fleetd-infra", "fleetd-seats", "fleetd-store"]),
    ("fleetd-console", 197, 1053, 8, &["fleetd-chat", "fleetd-infra", "fleetd-seats", "fleetd-store"]),
    ("fleetd-land", 60, 67, 12, &["fleetd-infra", "fleetd-store"]),
    ("fleetd-housekeeping", 114, 534, 8, &["fleetd-bones", "fleetd-chat", "fleetd-infra", "fleetd-seats", "fleetd-store", "fleetd-tasks"]),
    ("fleetd-release", 115, 800, 12, &["fleetd-bones", "fleetd-chat", "fleetd-console", "fleetd-infra", "fleetd-land", "fleetd-seats", "fleetd-store"]),
    ("fleetd-gates", 303, 1248, 16, &["fleetd-bones", "fleetd-infra", "fleetd-judge", "fleetd-land", "fleetd-release", "fleetd-store", "fleetd-tasks"]),
    ("fleetd-hooks", 397, 1965, 10, &["fleetd-bones", "fleetd-chat", "fleetd-gates", "fleetd-housekeeping", "fleetd-infra", "fleetd-seats", "fleetd-store", "fleetd-tasks"]),
    ("fleetd-front", 294, 1312, 10, &["fleetd-actuators", "fleetd-bones", "fleetd-chat", "fleetd-console", "fleetd-fab", "fleetd-gates", "fleetd-hooks", "fleetd-housekeeping", "fleetd-infra", "fleetd-judge", "fleetd-planner", "fleetd-release", "fleetd-seats", "fleetd-store", "fleetd-tasks"]),
    ("fleetd-planner", 252, 1391, 4, &["fleetd-bones", "fleetd-chat", "fleetd-front", "fleetd-infra", "fleetd-seats", "fleetd-store", "fleetd-tasks"]),
    ("fleetd-tasks", 218, 1035, 4, &["fleetd-bones", "fleetd-chat", "fleetd-front", "fleetd-gates", "fleetd-infra", "fleetd-planner", "fleetd-seats", "fleetd-store"]),
];
// 11,114 non-crate files + 3,409 crate files + 4 root files = 14,527 tracked files.
const NON_CRATE: &[(&str, &str, usize)] = &[
    ("docs", "md", 4500), ("ledger", "jsonl", 2500), ("culture", "md", 1500),
    ("go/pkg", "go", 1000), ("scripts", "py", 600), ("checks", "json", 500), ("export", "jsonl", 514),
];
const PARTS_SH: &str = r#"echo .; echo rust; git grep -E '^(name|fleetd-[a-z-]+) *=' "$1" -- 'rust/crates/*/Cargo.toml' | sed 's/^[^:]*://' | awk -F'[/:= ]+' '{d="rust/crates/"$3; if(!(d in n)) n[d]=d" rust"; if($5!="name") n[d]=n[d]" rust/crates/"$5} END{for(d in n) {print n[d]; k++} exit !k}'"#;
const ALL_CASES: &[&str] = &["reads", "parts", "merge", "log", "choose", "clocks"];

struct TestRow { id: TestId, crate_idx: usize, danger: bool, core_ms: u64, reads: Vec<String> }
struct ScaleRepo {
    repo: PathBuf, seed: Place, tracked: usize, all_parts: BTreeSet<String>,
    crate_files: Vec<Vec<String>>, non_crate: Vec<String>, tests: Vec<TestRow>, deps: Vec<Vec<usize>>,
}

fn r2(x: f64) -> f64 { (x * 100.0).round() / 100.0 }
fn stats(s: &mut [f64]) -> (f64, f64, f64) { s.sort_by(f64::total_cmp); (r2(part(s, 0.5)), r2(part(s, 0.95)), r2(part(s, 1.0))) }
fn row(case: &str, s: &mut [f64], detail: &str) -> Value {
    let (p50, p95, max) = stats(s);
    println!("| {case:<22} | {:>4} | {p50:>7.2} | {p95:>7.2} | {max:>7.2} | {detail} |", s.len());
    json!({"n": s.len(), "p50_ms": p50, "p95_ms": p95, "max_ms": max, "detail": detail})
}
fn proof(check: Check, place: &Place, inputs: Option<String>, at: u64, core_ms: u64) -> Proof {
    Proof { check, place: place.clone(), answer: Answer::Passed, inputs: inputs.map(Into::into), runner: "toy".into(), job: "j".into(), started_ms: at, ended_ms: at, core_ms, tests_ms: 0 }
}
fn landed_ev(id: String, place: &Place, touched: Touched, chosen: Vec<TestId>, at: u64) -> Event {
    Event::Landed(Landed { change: ChangeId(id), author: "toy".into(), place: place.clone(), touched, chosen, asked_at_ms: at, waited: vec![], undoes: None, unread: false, none_owed: None, reader_ms: 0, lines: None, looked_at: None })
}
fn kv_u64(text: &str, key: &str) -> u64 {
    text.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse().ok()).unwrap_or(0)
}
fn rss_mb() -> (f64, f64) {
    let s = fs::read_to_string("/proc/self/status").unwrap_or_default();
    (r2(kv_u64(&s, "VmRSS:") as f64 / 1024.0), r2(kv_u64(&s, "VmHWM:") as f64 / 1024.0))
}
fn loose_objects(repo: &Path) -> (u64, u64) {
    let s = git(repo, &["count-objects", "-v"]);
    (kv_u64(&s, "count: "), kv_u64(&s, "size: "))
}
fn fs_type(path: &Path) -> String {
    let p = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let s = p.to_string_lossy();
    fs::read_to_string("/proc/mounts").unwrap_or_default().lines().filter_map(|l| {
        let mut f = l.split_whitespace();
        let (_, mp, ty) = (f.next()?, f.next()?, f.next()?);
        (s.as_ref() == mp || mp == "/" || s.starts_with(&format!("{mp}/"))).then(|| (mp.len(), ty.to_string()))
    }).max_by_key(|(n, _)| *n).map_or_else(|| "unknown".into(), |(_, t)| t)
}
fn scale_root() -> (PathBuf, String) {
    let tag = format!("land-scoreboard-scale-{}", std::process::id());
    let mut cands: Vec<PathBuf> = std::env::var_os("LAND_SCALE_DIR").into_iter().map(PathBuf::from).collect();
    if cands.is_empty() {
        cands.extend([std::env::temp_dir(), PathBuf::from("/var/tmp")]);
        cands.extend(std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from).into_iter().chain(std::env::current_dir().ok()));
    }
    for pass in [false, true] {
        for d in &cands {
            let ty = fs_type(d);
            if !pass && matches!(ty.as_str(), "tmpfs" | "ramfs" | "unknown") { continue; }
            let p = d.join(&tag);
            if fs::create_dir_all(&p).is_ok() { return (p, ty); }
        }
    }
    let p = std::env::temp_dir().join(tag);
    fs::create_dir_all(&p).expect("scale work dir");
    (p.clone(), fs_type(&p))
}

fn seed_scale_repo(repo: &Path, seed_val: u64) -> ScaleRepo {
    fs::create_dir_all(repo).expect("scale repo dir");
    git(repo, &["init", "-q", "--bare", "-b", "main"]);
    git(repo, &["config", "gc.auto", "0"]);
    let (mut s, mut tracked) = (String::with_capacity(8 << 20), 0usize);
    s.push_str("commit refs/heads/main\ncommitter toy <toy@example.invalid> 1700000000 +0000\ndata 4\nseed\n");
    let mut put = |path: &str, body: &str| { tracked += 1; let _ = writeln!(s, "M 100644 inline {path}\ndata {}\n{body}", body.len()); };
    let members: String = CRATES.iter().map(|c| format!("  \"crates/{}\",\n", c.0)).collect();
    put("rust/Cargo.toml", &format!("[workspace]\nresolver = \"2\"\nmembers = [\n{members}]\n"));
    put("rust/Cargo.lock", "version = 3\n");
    put(".gitattributes", "CHANGES.txt merge=union\n");
    put("CHANGES.txt", "seed\n");
    let mut all_parts = BTreeSet::from([".".to_string(), "rust".to_string()]);
    let crate_files: Vec<Vec<String>> = CRATES.iter().map(|&(name, files, _, _, deps)| {
        all_parts.insert(format!("rust/crates/{name}"));
        let mut toml = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n");
        for d in deps { let _ = writeln!(toml, "{d} = {{ path = \"../{d}\" }}"); }
        put(&format!("rust/crates/{name}/Cargo.toml"), &toml);
        (0..files.saturating_sub(1).max(1)).map(|f| {
            let p = match f { 0 => format!("rust/crates/{name}/src/lib.rs"), _ if f % 5 == 0 => format!("rust/crates/{name}/tests/suite_{f:03}.rs"), _ => format!("rust/crates/{name}/src/mod_{f:03}.rs") };
            put(&p, &format!("pub const V_{f:03}: u64 = 100;\n"));
            p
        }).collect()
    }).collect();
    let mut non_crate = Vec::with_capacity(11_200);
    for &(dir, ext, count) in NON_CRATE {
        for i in 0..count {
            let p = format!("{dir}/b{:02}/item_{i:04}.{ext}", i / 100);
            put(&p, &format!("# {dir} {i}\n"));
            non_crate.push(p);
        }
    }
    fast_import(repo, &s);
    let (commit, tree) = (oid(&git(repo, &["rev-parse", "main"])), oid(&git(repo, &["rev-parse", "main^{tree}"])));
    let by_name: HashMap<&str, usize> = CRATES.iter().enumerate().map(|(i, c)| (c.0, i)).collect();
    let deps: Vec<Vec<usize>> = (0..CRATES.len()).map(|i| {
        let (mut seen, mut todo) = (BTreeSet::new(), vec![i]);
        while let Some(u) = todo.pop() { if seen.insert(u) { todo.extend(CRATES[u].4.iter().filter_map(|d| by_name.get(d).copied())); } }
        seen.into_iter().collect()
    }).collect();
    let (mut rng, mut tests) = (Rng(seed_val ^ 0x517c_c1b7_2722_0a95), Vec::with_capacity(17_500));
    for (ci, &(name, _, count, guards, _)) in CRATES.iter().enumerate() {
        let (part_s, cf) = (format!("rust/crates/{name}"), &crate_files[ci]);
        for ti in 0..count {
            let f = &cf[ti % cf.len()];
            let prog = if ti % 4 == 0 { "lib".into() } else { format!("suite_{}", (ti / 4) % 4) };
            let stem = Path::new(f).file_stem().and_then(|x| x.to_str()).unwrap_or("m");
            let id = TestId::try_from([part_s.clone(), prog, format!("{stem}::{}_{ti:04}", if ti < guards { "guard" } else { "case" })]).expect("TestId");
            let core_ms = ((-1.4 * (1.0 - rng.unit()).ln()).exp() * 180.0).clamp(40.0, 15_000.0) as u64;
            let mut reads = vec![f.clone(), cf[(ti + 1) % cf.len()].clone()];
            if let Some(&di) = deps[ci].iter().find(|&&d| d != ci) { reads.push(crate_files[di][ti % crate_files[di].len()].clone()); }
            tests.push(TestRow { id, crate_idx: ci, danger: ti < guards, core_ms, reads });
        }
    }
    ScaleRepo { repo: repo.to_owned(), seed: Place { commit: commit.clone(), tree, parent: commit }, crate_files, non_crate, tests, deps, all_parts, tracked }
}

fn seed_entries(ws: &ScaleRepo, base_w: &[String], at: u64) -> Vec<Entry> {
    let (mut rows, mut seq) = (Vec::with_capacity(ws.tests.len() + 8), 0u64);
    let mut push = |ev: Event| { seq += 1; rows.push(Entry::new(seq, at, ev)); };
    push(landed_ev("seed".into(), &ws.seed, Touched { parts: ws.all_parts.clone().into(), ..Touched::default() }, vec![], at));
    push(Event::Answered(proof(Check::Types(ws.all_parts.clone().into()), &ws.seed, None, at, 1000)));
    push(Event::Listed { place: ws.seed.clone(), reads: ws.tests.iter().map(|t| (t.id.clone(), Some(base_w[t.crate_idx].clone().into()))).collect(), guards: ws.tests.iter().filter(|t| t.danger).map(|t| (t.id.clone(), true)).collect(), gone: vec![] });
    for t in &ws.tests { push(Event::Answered(proof(Check::Test(t.id.clone()), &ws.seed, Some(base_w[t.crate_idx].clone()), at, t.core_ms))); }
    rows
}

fn compute_reads(ws: &ScaleRepo, commit: &str, include_rest: bool) -> (Vec<String>, f64, usize) {
    let t0 = Instant::now();
    let out = git_command(&ws.repo).args(["ls-tree", "-r", "-z", commit]).output().expect("ls-tree");
    assert!(out.status.success(), "git ls-tree failed");
    let prefixes: Vec<String> = CRATES.iter().map(|c| format!("rust/crates/{}/", c.0)).collect();
    let (mut own, mut rest, mut files) = (vec![Vec::with_capacity(8192); CRATES.len()], Vec::with_capacity(1 << 20), 0usize);
    for entry in out.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        files += 1;
        let path = std::str::from_utf8(entry.split(|&b| b == b'\t').nth(1).unwrap_or(b"")).unwrap_or("");
        let ci = path.starts_with("rust/crates/").then(|| prefixes.iter().position(|p| path.starts_with(p.as_str()))).flatten();
        let dst = match ci { Some(i) => &mut own[i], None => &mut rest };
        dst.extend_from_slice(entry);
        dst.push(0);
    }
    let own_hex: Vec<String> = own.iter().map(|b| sha256_hex(b)).collect();
    let rest_hex = if include_rest { sha256_hex(&rest) } else { String::new() };
    let digests = (0..CRATES.len()).map(|ci| {
        let mut s = if include_rest { rest_hex.clone() } else { String::new() };
        ws.deps[ci].iter().for_each(|&d| s.push_str(&own_hex[d]));
        sha256_hex(s.as_bytes())
    }).collect();
    (digests, t0.elapsed().as_secs_f64() * 1000.0, files)
}

fn run_parts(repo: &Path, commit: &str) -> (bool, f64) {
    let t0 = Instant::now();
    let ok = Command::new("sh").args(["-c", PARTS_SH, "parts", commit]).current_dir(repo).env("GIT_DIR", repo).output().expect("parts").status.success();
    (ok, t0.elapsed().as_secs_f64() * 1000.0)
}

struct MergeCheck(Option<PathBuf>);
impl MergeBefore for MergeCheck {
    fn pass(&self, _: &Merged) -> Pass { Pass::Yes }
    fn counts(&self, _: &Merged, next: &Merged, _: &BTreeSet<String>, _: bool) -> bool {
        self.0.as_ref().is_none_or(|r| run_parts(r, next.place.commit.as_str()).0)
    }
}

fn case_reads(ws: &ScaleRepo) -> (Value, Vec<String>, Vec<String>) {
    let sample = |rest: bool| -> (Vec<String>, Vec<f64>, usize) {
        let (mut ms, mut first, mut files) = (vec![], vec![], 0);
        for i in 0..10 {
            let (d, t, n) = compute_reads(ws, ws.seed.commit.as_str(), rest);
            if i == 0 { first = d; files = n; }
            ms.push(t);
        }
        (first, ms, files)
    };
    let ((base_w, mut w_ms, files), (base_n, mut n_ms, _)) = (sample(true), sample(false));
    let body = "# doc edit\nrev = 2\n";
    let nc = fast_import(&ws.repo, &format!("commit refs/scale/nc\nmark :1\ncommitter toy <toy@example.invalid> 1700000100 +0000\ndata 2\nnc\nfrom {}\nM 100644 inline {}\ndata {}\n{body}get-mark :1\n", ws.seed.commit.as_str(), ws.non_crate[0], body.len()));
    let ((nc_w, _, _), (nc_n, _, _)) = (compute_reads(ws, &nc, true), compute_reads(ws, &nc, false));
    let inv_w = ws.tests.iter().filter(|t| nc_w[t.crate_idx] != base_w[t.crate_idx]).count();
    let inv_n = ws.tests.iter().filter(|t| nc_n[t.crate_idx] != base_n[t.crate_idx]).count();
    let (pct_w, pct_n) = (r2(inv_w as f64 * 100.0 / ws.tests.len() as f64), r2(inv_n as f64 * 100.0 / ws.tests.len() as f64));
    let rw = row("reads_wide", &mut w_ms, &format!("{files} files; 1 doc edit invalidates {inv_w}/{} ({pct_w:.1}%)", ws.tests.len()));
    let rn = row("reads_narrow", &mut n_ms, &format!("{files} files; 1 doc edit invalidates {inv_n}/{} ({pct_n:.1}%)", ws.tests.len()));
    (json!({"wide": rw, "narrow": rn, "files": files, "wide_invalidated": inv_w, "wide_invalidated_pct": pct_w, "narrow_invalidated": inv_n, "narrow_invalidated_pct": pct_n}), base_w, nc_w)
}

fn case_parts(ws: &ScaleRepo) -> Value {
    let mut ms: Vec<f64> = (0..25).map(|_| { let (ok, t) = run_parts(&ws.repo, ws.seed.commit.as_str()); assert!(ok, "parts script failed"); t }).collect();
    let ceil = (3_600_000.0 / (ms.iter().sum::<f64>() / ms.len() as f64).max(0.01)).round();
    json!({"stats": row("parts_at", &mut ms, &format!("sh+git-grep+awk serial ceiling {ceil:.0}/hr")), "serial_ceiling_per_hr": ceil})
}

fn case_merge(ws: &ScaleRepo, work: &Path) -> Value {
    let mut arms = Map::new();
    for &(label, with_parts, threads, total) in &[("pure_1t", false, 1usize, 24usize), ("pure_8t", false, 8, 48), ("pure_32t", false, 32, 64), ("parts_lock_32t", true, 32, 48)] {
        let arm = work.join(format!("m-{label}.git"));
        assert!(Command::new("git").args(["clone", "-q", "--bare", "--local", ws.repo.to_str().unwrap(), arm.to_str().unwrap()]).status().expect("clone").success());
        git(&arm, &["config", "gc.auto", "0"]);
        let mut s = String::new();
        for i in 0..total {
            let f = &ws.crate_files[i % CRATES.len()];
            let p = &f[(i * 7 + 1) % f.len()];
            let body = format!("pub const M_{i}: u64 = {i};\n");
            let _ = writeln!(s, "commit refs/scale/m{i:03}\nmark :{}\ncommitter toy <toy@example.invalid> {} +0000\ndata 4\nm{i:03}\nfrom {}\nM 100644 inline {p}\ndata {}\n{body}", i + 1, 1_700_000_000 + i, ws.seed.commit.as_str(), body.len());
        }
        for i in 0..total { let _ = writeln!(s, "get-mark :{}", i + 1); }
        let tips: Vec<Oid> = fast_import(&arm, &s).lines().map(oid).collect();
        let merger = Merger::new(Repo { store: arm.clone(), remote: Some(arm.display().to_string()), trunk: "main".into(), joins: BTreeMap::new(), name: "toy".into(), email: "toy@example.invalid".into(), swaps: 100, guard: None });
        let before = MergeCheck(with_parts.then(|| arm.clone()));
        let (next, landed, lost, lat) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicU64::new(0), Mutex::new(vec![]));
        let (g0, t0) = (loose_objects(&arm), Instant::now());
        std::thread::scope(|sc| {
            for _ in 0..threads {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= tips.len() { return; }
                    let t = Instant::now();
                    let w = merger.enter(&Take { tip: tips[i].clone(), over: None, joins_history: true, message: format!("m{i:03}") }, &before);
                    lat.lock().unwrap().push(t.elapsed().as_secs_f64() * 1000.0);
                    if let Went::In { lost: l, .. } = w { landed.fetch_add(1, Ordering::Relaxed); lost.fetch_add(l as u64, Ordering::Relaxed); }
                });
            }
        });
        let (wall_s, g1, ok) = (t0.elapsed().as_secs_f64(), loose_objects(&arm), landed.load(Ordering::Relaxed));
        let (ceil, added, kib) = ((ok as f64 / wall_s * 3600.0).round(), g1.0.saturating_sub(g0.0), g1.1.saturating_sub(g0.1));
        let per_land = r2(added as f64 / ok.max(1) as f64);
        let r = row(&format!("merge_{label}"), &mut lat.into_inner().unwrap(), &format!("{ok}/{total} ceil={ceil:.0}/hr lost={} +loose={added} ({per_land}/land, +{kib}KiB, ~{:.0}k/hr@10k)", lost.load(Ordering::Relaxed), per_land * 10.0));
        arms.insert(label.into(), json!({"stats": r, "threads": threads, "with_parts_lock": with_parts, "landed": ok, "total": total, "ceiling_per_hr": ceil, "lost_swaps": lost.load(Ordering::Relaxed), "loose_added": added, "loose_per_landing": per_land, "loose_kib_added": kib}));
        let _ = fs::remove_dir_all(&arm);
    }
    Value::Object(arms)
}

fn case_log(ws: &ScaleRepo, work: &Path, fs_ty: &str, base_w: &[String], nc_w: &[String]) -> Value {
    let dir = work.join("log");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("land.jsonl");
    let seed = seed_entries(ws, base_w, 1_700_000_000_000);
    {
        let mut w = BufWriter::with_capacity(1 << 20, OpenOptions::new().create(true).write(true).truncate(true).open(&path).unwrap());
        for e in &seed { serde_json::to_writer(&mut w, e).unwrap(); w.write_all(b"\n").unwrap(); }
        w.flush().unwrap();
    }
    let t_open = Instant::now();
    let rows = Rows::open(&path).expect("Rows::open");
    let open_ms = r2(t_open.elapsed().as_secs_f64() * 1000.0);
    let touched = Touched { paths: [ws.crate_files[4][1].clone(), ws.non_crate[5].clone()].into(), parts: ["rust/crates/fleetd-seats".into(), ".".into()].into(), ..Touched::default() };
    let mut land_ms: Vec<f64> = (0..80).map(|i| { let t0 = Instant::now(); rows.append(1_700_000_000_000 + i, landed_ev(format!("c{i:04}"), &ws.seed, touched.clone(), ws.tests.iter().take(10).map(|t| t.id.clone()).collect(), 1_700_000_000_000)).unwrap(); t0.elapsed().as_secs_f64() * 1000.0 }).collect();
    let mut ans_ms: Vec<f64> = (0..160).map(|i| { let t = &ws.tests[i % ws.tests.len()]; let t0 = Instant::now(); rows.append(1_700_000_000_200 + i as u64, Event::Answered(proof(Check::Test(t.id.clone()), &ws.seed, Some(base_w[t.crate_idx].clone()), 1, t.core_ms))).unwrap(); t0.elapsed().as_secs_f64() * 1000.0 }).collect();
    let append_listed = |count: usize, base_at: u64| -> (Vec<f64>, f64) {
        let reads: Vec<_> = ws.tests.iter().take(count).map(|t| (t.id.clone(), Some(nc_w[t.crate_idx].clone().into()))).collect();
        let mut bytes = 0u64;
        let ms = (0..6).map(|i| {
            let b0 = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let t0 = Instant::now();
            rows.append(base_at + i, Event::Listed { place: ws.seed.clone(), reads: reads.clone(), guards: vec![], gone: vec![] }).unwrap();
            bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0).saturating_sub(b0);
            t0.elapsed().as_secs_f64() * 1000.0
        }).collect();
        (ms, r2(bytes as f64 / 1_048_576.0))
    };
    let ((mut lw_ms, w_mb), (mut ln_ms, n_mb)) = (append_listed(ws.tests.len(), 1_700_000_001_000), append_listed(500, 1_700_000_002_000));
    let mut af_ms: Vec<f64> = (0..8).map(|_| { let t0 = Instant::now(); std::hint::black_box(rows.after(0, usize::MAX).unwrap().len()); t0.elapsed().as_secs_f64() * 1000.0 }).collect();
    let (log_mb, (rss, hwm)) = (r2(fs::metadata(&path).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0)), rss_mb());
    let (land_fs, ans_fs) = ((1000.0 / stats(&mut land_ms).0.max(0.01)).round(), (1000.0 / stats(&mut ans_ms).0.max(0.01)).round());
    let rl = row("log_sync_landed", &mut land_ms, &format!("sync_data ceiling {land_fs:.0} ops/s (fs={fs_ty}); open={open_ms:.1}ms ({} seed rows)", seed.len()));
    let ra = row("log_sync_answered", &mut ans_ms, &format!("sync_data ceiling {ans_fs:.0} ops/s (fs={fs_ty}); final log {log_mb:.1}MB"));
    let rlw = row("log_listed_wide", &mut lw_ms, &format!("17,407 reads {w_mb:.2}MB/row"));
    let rln = row("log_listed_narrow", &mut ln_ms, &format!("500 reads {n_mb:.2}MB/row"));
    let raf = row("log_after_full", &mut af_ms, &format!("clones all rows + 7 wide Listed; rss={rss:.1}MB hwm={hwm:.1}MB"));
    let _ = fs::remove_dir_all(&dir);
    json!({"fs": fs_ty, "seed_rows": seed.len(), "open_ms": open_ms, "log_mb": log_mb, "rss_mb": rss, "hwm_mb": hwm, "landed": rl, "answered": ra, "listed_wide": rlw, "listed_wide_mb": w_mb, "listed_narrow": rln, "listed_narrow_mb": n_mb, "after_full": raf, "max_fsync_per_s": ans_fs})
}

fn case_choose(ws: &ScaleRepo) -> Value {
    let known: Vec<ChooseKnown> = ws.tests.iter().map(|t| ChooseKnown { test: t.id.clone() }).collect();
    let reds: Vec<PastRed> = (0..200).map(|i| { let t = &ws.tests[(i * 83) % ws.tests.len()]; PastRed { test: t.id.clone(), paths: t.reads.iter().cloned().collect() } }).collect();
    let chooser = Chooser::new(ChooseRules::default(), &known, &reds);
    let touched = Touched { paths: [ws.crate_files[4][1].clone(), ws.non_crate[5].clone()].into(), parts: ["rust/crates/fleetd-seats".into(), "rust/crates/fleetd-store".into(), ".".into()].into(), ..Touched::default() };
    let mut curve = Map::new();
    for &past in &[1_000usize, 17_407, 50_000, 100_000] {
        let proofs: Vec<Proof> = (0..past).map(|i| { let t = &ws.tests[i % ws.tests.len()]; proof(Check::Test(t.id.clone()), &ws.seed, None, 0, t.core_ms) }).collect();
        let mut folded = fleetd_land::seams::Past::default();
        for p in &proofs {
            if let Check::Test(t) = &p.check {
                folded.record(t, &p.place.commit, &p.answer, p.core_ms);
            }
        }
        let mut ms: Vec<f64> = (0..10).map(|_| { let t0 = Instant::now(); std::hint::black_box(chooser.choose(&ws.seed, &touched, &folded, 300_000)); t0.elapsed().as_secs_f64() * 1000.0 }).collect();
        let ((rss, hwm), ceil) = (rss_mb(), (3_600_000.0 / stats(&mut ms).0.max(0.01)).round());
        curve.insert(past.to_string(), row(&format!("choose_past_{past}"), &mut ms, &format!("1-core {ceil:.0}/hr (holds Door::book rdlock); rss={rss:.1}MB hwm={hwm:.1}MB")));
    }
    Value::Object(curve)
}

fn case_clocks(ws: &ScaleRepo, base_w: &[String]) -> Value {
    let mut out = Map::new();
    for &(cut, listed) in &[(33usize, 5usize), (100, 12)] {
        let mut rows = seed_entries(ws, base_w, 1000);
        let (mut seq, mut prev) = (rows.len() as u64, ws.seed.commit.clone());
        for c in 0..cut {
            let coid = oid(&format!("{:040x}", 0x1000_0000_0000u64 + cut as u64 * 1000 + c as u64));
            let place = Place { commit: coid.clone(), tree: oid(&format!("{:040x}", 0x2000_0000_0000u64 + cut as u64 * 1000 + c as u64)), parent: prev };
            prev = coid;
            let at = 2000 + c as u64 * 360;
            let mut push = |t: u64, event: Event| { seq += 1; rows.push(Entry::new(seq, t, event)); };
            push(at, landed_ev(format!("cut_{c:03}"), &place, Touched::default(), (0..10).map(|k| ws.tests[(c * 31 + k) % ws.tests.len()].id.clone()).collect(), at));
            push(at + 10, Event::Answered(proof(Check::Types(ws.all_parts.clone().into()), &place, None, at, 1000)));
            if c % (cut / listed).max(1) == 0 {
                let d = sha256_hex(format!("cut_{cut}_{c}").as_bytes());
                push(at + 20, Event::Listed { place: place.clone(), reads: ws.tests.iter().map(|t| (t.id.clone(), Some(d.clone().into()))).collect(), guards: vec![], gone: vec![] });
                for t in ws.tests.iter().filter(|t| t.danger) { push(at + 30, Event::Answered(proof(Check::Test(t.id.clone()), &place, Some(d.clone()), at + 25, t.core_ms))); }
            }
        }
        let t_clk = Instant::now(); Clocks::default().read(&rows); let clk_ms = r2(t_clk.elapsed().as_secs_f64() * 1000.0);
        let t_ptr = Instant::now(); let mut own = Bad::default(); own.read(&rows); let said = own.say(1_000_000).len(); let own_ms = r2(t_ptr.elapsed().as_secs_f64() * 1000.0);
        let last = Place { commit: prev, tree: ws.seed.tree.clone(), parent: ws.seed.commit.clone() };
        let mut inc: Vec<f64> = (0..20).map(|k| {
            seq += 1;
            let e = Entry::new(seq, 900_000 + k as u64, Event::Answered(proof(Check::Test(ws.tests[(k * 97) % ws.tests.len()].id.clone()), &last, Some(sha256_hex(format!("i{k}").as_bytes())), 900_000, 100)));
            let t0 = Instant::now(); own.read(std::slice::from_ref(&e)); t0.elapsed().as_secs_f64() * 1000.0
        }).collect();
        let r = row(&format!("clocks_bad_cut{cut}"), &mut inc, &format!("rows={} clocks={clk_ms:.1}ms bad={own_ms:.1}ms said={said}", rows.len()));
        out.insert(format!("cut_{cut}"), json!({"entries": rows.len(), "clocks_full_ms": clk_ms, "bad_full_ms": own_ms, "said": said, "bad_inc_1ans": r}));
    }
    Value::Object(out)
}

pub fn run(seed: u64, only: &[&str]) {
    let want: Vec<&str> = if only.is_empty() { ALL_CASES.to_vec() } else {
        for &c in only { assert!(ALL_CASES.contains(&c), "unknown scale case {c}: {ALL_CASES:?}"); }
        only.to_vec()
    };
    let has = |name: &str| want.contains(&name);
    let (work, fs_ty) = scale_root();
    let (t_seed, mut cases) = (Instant::now(), Map::new());
    let ws = seed_scale_repo(&work.join("base.git"), seed);
    let seed_s = r2(t_seed.elapsed().as_secs_f64());
    println!("| case | n | p50 ms | p95 ms | max ms | detail |\n|---|---:|---:|---:|---:|---|");
    let (base_w, nc_w) = if has("reads") {
        let (v, bw, nw) = case_reads(&ws); cases.insert("reads".into(), v); (bw, nw)
    } else if has("log") || has("clocks") {
        let (bw, _, _) = compute_reads(&ws, ws.seed.commit.as_str(), true); (bw.clone(), bw)
    } else { (vec![], vec![]) };
    if has("parts") { cases.insert("parts".into(), case_parts(&ws)); }
    if has("merge") { cases.insert("merge".into(), case_merge(&ws, &work)); }
    if has("log") { cases.insert("log".into(), case_log(&ws, &work, &fs_ty, &base_w, &nc_w)); }
    if has("choose") { cases.insert("choose".into(), case_choose(&ws)); }
    if has("clocks") { cases.insert("clocks".into(), case_clocks(&ws, &base_w)); }
    let _ = fs::remove_dir_all(&work);
    let (run_sha, is_run) = running();
    let out = json!({
        "at": SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        "commit": this_commit(), "running": run_sha, "is_running": is_run, "fs": fs_ty,
        "workspace": {"crates": CRATES.len(), "tracked_files": ws.tracked, "tests": ws.tests.len(), "guards": ws.tests.iter().filter(|t| t.danger).count(), "seed_s": seed_s},
        "cases": cases,
    });
    println!("SCALE {out}");
}
