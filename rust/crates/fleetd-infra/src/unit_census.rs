//! Shared user-unit file census for release and worktree custody. Read files, never run them; the one exception is
//! [`user_units`], the user manager's live unit list, which the estate doctor and the seat-exemption review both read.
use crate::filecache;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

pub const MAX_CENSUS_BYTES: u64 = 8 << 20;
const UNIT_SUFFIXES: [&str; 6] = [".service", ".timer", ".socket", ".path", ".target", ".mount"];

fn absent(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

pub fn text(path: &Path) -> io::Result<Option<String>> {
    Ok(source(path)?.map(|(_, body)| body))
}

/// Keep the file's own location distinct from the references parsed from its contents.
pub fn source(path: &Path) -> io::Result<Option<(PathBuf, String)>> {
    let real = match fs::canonicalize(path) {
        Ok(r) => r,
        Err(e) if absent(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    // A masked unit (systemctl mask) is an empty reference set, not an unreadable device.
    if real == Path::new("/dev/null") {
        return Ok(Some((real, String::new())));
    }
    match filecache::read_bounded(&real, MAX_CENSUS_BYTES) {
        Ok(bytes) => Ok(Some((real, String::from_utf8_lossy(&bytes).into_owned()))),
        Err(e) if absent(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Include dormant units, drop-ins and enabled links to out-of-tree units. Deduplicate by target.
pub fn blobs(dir: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let names = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let is_unit = |name: &str| UNIT_SUFFIXES.iter().any(|s| name.ends_with(s));
    let mut paths = BTreeSet::new();
    let mut add = |path: PathBuf| -> io::Result<()> {
        match fs::canonicalize(path) {
            Ok(real) => { paths.insert(real); }
            Err(e) if absent(&e) => (), // dangling enablement link
            Err(e) => return Err(e),
        }
        Ok(())
    };
    for entry in names {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_unit(&name) {
            add(entry.path())?;
            continue;
        }
        let drop_in = name.strip_suffix(".d").is_some_and(is_unit);
        if drop_in || name.ends_with(".wants") || name.ends_with(".requires") {
            for leaf in fs::read_dir(entry.path())? {
                let leaf = leaf?;
                let n = leaf.file_name();
                let n = n.to_string_lossy();
                if if drop_in { n.ends_with(".conf") } else { is_unit(&n) } {
                    add(leaf.path())?;
                }
            }
        }
    }
    let mut out = Vec::new();
    for path in paths {
        if let Some((real, raw)) = source(&path)? {
            let joined = raw.lines().filter(|l| {
                let t = l.trim_start();
                !t.starts_with('#') && !t.starts_with(';')
            }).collect::<Vec<_>>().join("\n");
            out.push((real, joined));
        }
    }
    Ok(out)
}

pub type Units = Result<BTreeMap<String, (String, String, String)>, String>;

pub const LIVE_UNIT: [&str; 3] = ["active", "activating", "reloading"];

pub fn io_class(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::IsADirectory => "IsADirectoryError",
        io::ErrorKind::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
}

/// Why the census is empty where there is none to take: systemd is not installed, or not what this machine booted (a
/// container, macOS). A reader that finds this word failed to read nothing.
pub const NO_USER_MANAGER: &str = "no systemd user manager runs here";

// -- the shared systemd census (goal/12) -------------------------------------------------------------------------
//
// Every pass and CLI read used to spawn its own `systemctl` probe per call site (~150-500/hr fleet-wide:
// the incidents pass alone ran list-units, is-enabled, a service `show`, and `fleet jobs`' own two reads).
// The census below is the ONE memoized reader: at most one `systemctl --user` spawn per probe per
// [`CENSUS_TTL_NS`] window, shared by every consumer in this process. A pass longer than the window may
// see a refresh — every answer here is advisory, so a per-window snapshot is the accepted semantics
// (systemctl output can move mid-pass anyway). Errors are held for the same window: a broken user manager
// must not draw a spawn per call site either.

/// How long one census answer serves every reader: 60 s — under the 300 s incidents cadence, so each
/// incidents pass still takes its own snapshot, while `fleet jobs` bursts, doctor/board reads and the
/// 30 s stack look's dead-trigger listing share one.
pub const CENSUS_TTL_NS: i128 = 60_000_000_000;

/// Entries kept per memoized `show` key before the stalest are dropped (each block map is ~50-150 KiB).
const SHOW_MEMO_CAP: usize = 32;
const SHOW_CHUNK: usize = 200;
/// Bound on every census spawn, the same 20 s `user_units` already used.
const CENSUS_TIMEOUT: Duration = Duration::from_secs(20);

fn census_now() -> Option<i128> {
    crate::time::unix_now_ns()
}

fn census_fresh(at: i128, now: i128) -> bool {
    now >= at && now - at < CENSUS_TTL_NS
}

/// The memo behind [`user_units`]/[`user_trigger_files`]: the cached value while it is inside the window,
/// else one fresh read. A clock that cannot be read bypasses the cache rather than serving stale answers.
fn memo<T: Clone>(slot: &mut Option<(i128, T)>, read: impl FnOnce() -> T) -> T {
    let now = census_now();
    if let (Some(now), Some((at, v))) = (now, slot.as_ref()) {
        if census_fresh(*at, now) {
            return v.clone();
        }
    }
    let v = read();
    if let Some(now) = now {
        *slot = Some((now, v.clone()));
    }
    v
}

/// The memo behind the `show` readers: one entry per probe key, refreshed inside the same window.
fn memo_show<V: Clone>(map: &mut BTreeMap<String, (i128, V)>, key: &str, read: impl FnOnce() -> V) -> V {
    let now = census_now();
    if let (Some(now), Some((at, v))) = (now, map.get(key)) {
        if census_fresh(*at, now) {
            return v.clone();
        }
    }
    let v = read();
    if let Some(now) = now {
        if map.len() >= SHOW_MEMO_CAP {
            map.retain(|_, (at, _)| census_fresh(*at, now));
        }
        if map.len() >= SHOW_MEMO_CAP {
            map.clear();
        }
        map.insert(key.to_owned(), (now, v.clone()));
    }
    v
}

/// One memoized `list-units`/`list-unit-files` answer: when it was read and what it said (errors included).
type Memo<T> = Mutex<Option<(i128, T)>>;
/// One memoized `show` answer per probe key.
type ShowMemo = Mutex<BTreeMap<String, (i128, ShowAnswer)>>;
type ShowAnswer = Result<BTreeMap<String, String>, String>;

static UNITS_MEMO: LazyLock<Memo<Units>> = LazyLock::new(|| Mutex::new(None));
static FILES_MEMO: LazyLock<Memo<Result<String, String>>> = LazyLock::new(|| Mutex::new(None));
static SHOW_MEMO: LazyLock<ShowMemo> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn user_units() -> Units {
    memo(&mut lock(&UNITS_MEMO), read_user_units)
}

/// The spawn half of [`user_units`], kept separate so the memo wraps exactly one read.
fn read_user_units() -> Units {
    let argv = ["--user", "list-units", "--all", "--plain", "--no-legend", "--no-pager"];
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(argv);
    let got = match crate::child::bounded(&mut cmd, None, CENSUS_TIMEOUT) {
        Ok(got) => got,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(NO_USER_MANAGER.into()),
        Err(e) => return Err(format!("the user manager did not answer ({})", io_class(&e))),
    };
    let Some(status) = got.status else { return Err("the user manager did not answer (TimeoutExpired)".into()) };
    let code = status.code().unwrap_or(-1);
    // sd_booted(3): the folder systemd makes when it is the init this machine runs.
    if code != 0 && std::fs::symlink_metadata("/run/systemd/system").is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Err(NO_USER_MANAGER.into());
    }
    if code != 0 {
        return Err(format!("systemctl --user list-units exited {code}"));
    }
    let mut units = BTreeMap::new();
    for line in String::from_utf8_lossy(&got.out).lines() {
        let fields: Vec<&str> = line.split_whitespace().take(4).collect();
        if fields.len() >= 4 {
            let name = fields[0].trim_start_matches(['\u{25cf}', '*', ' ']);
            units.insert(name.to_string(), (fields[1].into(), fields[2].into(), fields[3].into()));
        }
    }
    Ok(units)
}

/// One bounded `systemctl --user` read returning stdout, or why it did not answer. `op` words the
/// failure the way the caller names its probe ("the unit listing", "systemctl show"), so a refused
/// read still says which question went unanswered; consumers append their own UNKNOWN suffix.
fn read_user_manager(op: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(args);
    let got = crate::child::bounded(&mut cmd, None, timeout)
        .map_err(|e| format!("{op} did not read ({e})"))?;
    let Some(status) = got.status else {
        return Err(format!("{op} did not answer in time"));
    };
    if !status.success() {
        return Err(format!("{op} refused ({status})"));
    }
    Ok(String::from_utf8_lossy(&got.out).into_owned())
}

/// The dead-trigger guard's enablement census: the raw `systemctl --user list-unit-files
/// --type=path,timer --no-legend --no-pager` listing, memoized per window (the listing alone costs
/// ~2 s — the pass's biggest single read).
pub fn user_trigger_files() -> Result<String, String> {
    memo(&mut lock(&FILES_MEMO), || {
        read_user_manager(
            "the unit listing",
            &["--user", "list-unit-files", "--type=path,timer", "--no-legend", "--no-pager"],
            CENSUS_TIMEOUT,
        )
    })
}

/// `systemctl --user show --all --type=<kind>` property blocks keyed by `Id=` (canonical names only —
/// alias keys would let one unit count twice), memoized per (kind, props) per window. `props` is a
/// comma list normalized before keying and passing on.
pub fn user_unit_show_all(kind: &str, props: &str, timeout: Duration) -> ShowAnswer {
    let props = normalize_props(props);
    let key = format!("all\n{kind}\n{props}");
    memo_show(&mut lock(&SHOW_MEMO), &key, || {
        let prop_arg = format!("--property={props}");
        let type_arg = format!("--type={kind}");
        read_user_manager(
            "systemctl show",
            &["--user", "show", "--all", &type_arg, &prop_arg, "--timestamp=unix", "--no-pager"],
            timeout,
        )
        .map(|out| parse_show_ids(&out))
    })
}

/// `systemctl --user show --property=<props>` for exactly `units` — sorted, deduplicated and chunked
/// at [`SHOW_CHUNK`] so argv stays far below `ARG_MAX` — blocks keyed by `Id=` and every `Names=`
/// alias, memoized per (props, unit set) per window. The guard's trigger/target sets are stable
/// across looks, so its two batched shows become one read per window.
pub fn user_unit_show_named(units: &[String], props: &str, timeout: Duration) -> ShowAnswer {
    let mut sorted: Vec<String> = units.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let props = normalize_props(props);
    let key = format!("named\n{props}\n{}", sorted.join("\n"));
    memo_show(&mut lock(&SHOW_MEMO), &key, || {
        let prop_arg = format!("--property={props}");
        let mut all = BTreeMap::new();
        for chunk in sorted.chunks(SHOW_CHUNK) {
            let argv: Vec<&str> = ["--user", "show", prop_arg.as_str(), "--timestamp=unix", "--no-pager", "--"]
                .into_iter()
                .chain(chunk.iter().map(String::as_str))
                .collect();
            let out = read_user_manager("systemctl show", &argv, timeout)?;
            all.extend(parse_show_blocks(&out));
        }
        Ok(all)
    })
}

/// `systemctl --user is-enabled` for exactly `units` — sorted, deduplicated — one state line per unit in
/// argument order, `not-found` units absent from the map, output past `output_max_bytes` refused. A nonzero
/// exit still parses (is-enabled exits 1/4 on ordinary disabled or missing units): only a spawn failure or
/// a line count that is not the unit count is an error. Memoized per (unit set, bound) per window like the
/// `show` readers; `timeout` bounds a cold read only.
pub fn user_unit_is_enabled(
    units: &[String],
    output_max_bytes: usize,
    timeout: Duration,
) -> Result<BTreeMap<String, String>, String> {
    let mut sorted: Vec<String> = units.to_vec();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() {
        return Ok(BTreeMap::new());
    }
    let key = format!("is-enabled\n{output_max_bytes}\n{}", sorted.join("\n"));
    memo_show(&mut lock(&SHOW_MEMO), &key, || {
        read_user_is_enabled(&sorted, output_max_bytes, timeout)
    })
}

/// The spawn half of [`user_unit_is_enabled`]: `systemctl --user is-enabled <units>` with no status check —
/// the probe's own contract is the per-unit line count, exactly as the incidents probes read it before the
/// census (goal/12).
fn read_user_is_enabled(
    units: &[String],
    output_max_bytes: usize,
    timeout: Duration,
) -> Result<BTreeMap<String, String>, String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.arg("--user").arg("is-enabled");
    for u in units {
        cmd.arg(u);
    }
    let got = crate::child::bounded(&mut cmd, None, timeout)
        .map_err(|e| format!("systemctl is-enabled did not read ({e})"))?;
    if got.out.len() > output_max_bytes {
        return Err(format!(
            "systemctl is-enabled output exceeds the {output_max_bytes} byte bound"
        ));
    }
    let stdout = String::from_utf8_lossy(&got.out);
    let lines: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // `systemctl is-enabled` prints exactly one status line per unit in argument order; a count that
    // differs means the read is not the census it claims to be.
    if lines.len() != units.len() {
        return Err(format!(
            "systemctl is-enabled answered {} line(s) for {} unit(s)",
            lines.len(),
            units.len()
        ));
    }
    let mut map = BTreeMap::new();
    for (unit, state) in units.iter().zip(lines) {
        if state != "not-found" {
            map.insert(unit.clone(), state.to_string());
        }
    }
    Ok(map)
}

/// A `--property=` list as systemd takes it: trimmed, deduplicated, sorted — so two spellings of the
/// same question share one memo entry and one argv.
fn normalize_props(props: &str) -> String {
    let mut names: Vec<&str> = props.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
    names.sort_unstable();
    names.dedup();
    names.join(",")
}

/// One property out of a `systemctl show` block (`Key=value`), the last line winning as systemd prints it.
fn show_prop(show: &str, key: &str) -> Option<String> {
    let want = format!("{key}=");
    show.lines().filter_map(|l| l.strip_prefix(&want)).next_back().map(|v| v.trim().to_owned())
}

/// `systemctl show` output (blocks separated by blank lines) keyed by `Id=` only: the canonical unit
/// name, so each unit counts once no matter how many `Names=` aliases it answers to.
pub fn parse_show_ids(out: &str) -> BTreeMap<String, String> {
    let mut blocks = BTreeMap::new();
    let mut cur = String::new();
    let mut flush = |block: &mut String| {
        if let Some(id) = show_prop(block, "Id").filter(|s| !s.is_empty()) {
            blocks.insert(id, block.clone());
        }
        block.clear();
    };
    for line in out.lines() {
        if line.trim().is_empty() {
            flush(&mut cur);
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    flush(&mut cur);
    blocks
}

/// `systemctl show` output (blocks separated by blank lines) keyed by `Id=` and every alias token in
/// `Names=` — moved here from `fleetd-bones`' dead-trigger guard so the named-units census and the
/// guard index a block the same way.
pub fn parse_show_blocks(out: &str) -> BTreeMap<String, String> {
    let mut blocks = BTreeMap::new();
    let mut cur = String::new();
    let mut flush = |block: &mut String| {
        if block.trim().is_empty() {
            block.clear();
            return;
        }
        if let Some(id) = show_prop(block, "Id").filter(|s| !s.is_empty()) {
            blocks.insert(id, block.clone());
        }
        if let Some(names) = show_prop(block, "Names") {
            for name in names.split_whitespace() {
                if !name.is_empty() {
                    blocks.entry(name.to_owned()).or_insert_with(|| block.clone());
                }
            }
        }
        block.clear();
    };
    for line in out.lines() {
        if line.trim().is_empty() {
            flush(&mut cur);
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    flush(&mut cur);
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// danger: stuck: repeat unit_census::blobs calls during work-gc per-room rechecks re-read every systemd unit file off disk
    #[test]
    fn unit_census_blobs_reuses_stat_cache_on_repeat_calls() {
        let dir = std::env::temp_dir().join(format!("unit-census-cache-{}-{}", std::process::id(), crate::time::unix_now_ns().unwrap_or(0)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pad = "X".repeat(3800);
        for i in 0..40 {
            fs::write(dir.join(format!("u{i:02}.service")), format!("[Service]\nExecStart=/bin/true {pad}\n")).unwrap();
        }
        let _clk = crate::time::advance_test_clock(Duration::from_secs(3));
        let warm = blobs(&dir).unwrap();
        assert_eq!(warm.len(), 40);
        let mark = crate::proc::thread_read_mark();
        for _ in 0..10 {
            assert_eq!(blobs(&dir).unwrap().len(), 40);
        }
        let delta = crate::proc::thread_read_delta(mark).unwrap_or(0);
        // Edit one unit and ensure the updated content is observed immediately.
        fs::write(dir.join("u00.service"), "[Service]\nExecStart=/bin/echo updated-marker\n").unwrap();
        let after = blobs(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(after.iter().any(|(_, body)| body.contains("updated-marker")), "edited unit must invalidate");
        assert!(delta < 32 * 1024, "10 warm unit_census::blobs passes should hit filecache (< 32 KiB, got {delta} B)");
    }

    /// goal/12: the census is ONE `systemctl` spawn per probe per [`CENSUS_TTL_NS`] window — repeated
    /// `user_units` reads inside the window add no reap; a read past the window (the thread's test clock
    /// steps `unix_now_ns`) takes a fresh census. Spawn counting rides the crate's own reap tally.
    #[test]
    fn user_units_reads_share_one_systemctl_spawn_per_ttl_window() {
        fn systemctl_reaps() -> u64 {
            crate::child::reaped_children()
                .iter()
                .filter(|(program, _, _, _, _)| program == "systemctl")
                .map(|(_, _, n, _, _)| *n)
                .sum()
        }
        let _clk = crate::time::advance_test_clock(Duration::from_secs(1));
        let before = systemctl_reaps();
        let _ = user_units();
        let first = systemctl_reaps();
        assert!(first <= before + 1, "one census read spawns at most one systemctl (reaps {before} -> {first})");
        let _ = user_units();
        assert_eq!(systemctl_reaps(), first, "a second user_units inside the TTL window must not respawn systemctl");
        if first > before {
            // Past the window the memo refreshes; skipped only where no systemctl binary exists to reap.
            let _later = crate::time::advance_test_clock(Duration::from_secs(61));
            let _ = user_units();
            assert!(systemctl_reaps() > first, "a read past CENSUS_TTL_NS takes a fresh census");
        }
    }
}
