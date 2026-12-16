//! `fleetd/mcpuse.py` ported: the resident MCP-use counters, observed at the native PreToolUse boundary.
//!
//! One compact row per seat/server in `<global>/.state/mcp-use/uses.sqlite3`, never a transcript or per-call history.
//! Reads use memory; each MCP observation upserts one row. Counts are LIFETIME observed calls, explicitly not window
//! counts. A restart, a failure or a clock discontinuity resets COVERAGE (`since`), never the uses: absence (`unknown`)
//! becomes measured only after a whole uninterrupted observation window.
//!
//! THE PRODUCER RECORDS INTENT, NOT VERDICT: gen3 opens the db before it checks the tool, so a real MCP call
//! `mcp__<server>__<tool>` is counted whatever the later policy verdict is. A tool that is not MCP records nothing, and
//! an AMBIGUOUS wire spelling (`mcp__a__b__c`: server or tool contained `__`) is a GAP, never a guessed server.
//!
//! THE LAUNCH PROJECTION (the consumer) reads `evidence`: a `measured` window only after full coverage, otherwise
//! `unknown` with the coverage start, and a caller that prunes MCP config on it must keep everything when it is unknown.

use rusqlite::{Connection, OpenFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// One server's use of one seat: the last observation and the lifetime count.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerUse {
    pub last_use: f64,
    pub observed_calls: i64,
}

/// `evidence(seat, now, days)`: whether the window is fully covered, and the uses inside it.
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// "measured" only when coverage reaches back past the window's start; else "unknown".
    pub status: &'static str,
    pub reason: &'static str,
    pub coverage_since: Option<f64>,
    pub uses: BTreeMap<String, ServerUse>,
}

fn valid_seat(seat: &str) -> bool {
    !seat.is_empty() && !matches!(seat, "." | "..") && !seat.contains('/')
}

/// `TOOL = re.compile(r'\Amcp__([A-Za-z0-9_.-]+)__.+\Z')`: the server name of an MCP tool, or None.
pub fn server_of(tool: &str) -> Option<&str> {
    let (server, called) = tool.strip_prefix("mcp__")?.split_once("__")?;
    let ok = !server.is_empty()
        && !called.is_empty()
        && server.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    ok.then_some(server)
}

/// The resident counters for one state root (`Usage`).
pub struct Usage {
    root: PathBuf,
    db: Option<Connection>,
    uses: BTreeMap<String, BTreeMap<String, ServerUse>>,
    since: BTreeMap<String, f64>,
    wall: f64,
    tick: f64,
    loaded: bool,
    /// The clocks, injectable as gen3's `Usage(root, clock=, monotonic=)` are: tests drive them, the
    /// resident uses the real ones.
    clock: fn() -> f64,
    monotonic: fn() -> f64,
}

impl Usage {
    /// `Usage(root)` with the real clock (`mcpuse.py:34`: `self.wall, self.tick = clock(), monotonic()`).
    pub fn new(root: &Path) -> Usage {
        Usage {
            root: root.to_path_buf(), db: None, uses: BTreeMap::new(), since: BTreeMap::new(),
            wall: now(), tick: monotonic_now(), loaded: false, clock: now, monotonic: monotonic_now,
        }
    }

    /// `_load`: open the private db once, create the table, and read every row, refusing a malformed one.
    fn load(&mut self) -> Result<(), String> {
        if self.loaded { return Ok(()); }
        let directory = self.root.join(".state").join("mcp-use");
        crate::home::create_private_dir(&directory).map_err(|err| err.to_string())?;
        let path = directory.join("uses.sqlite3");
        // O_RDWR|O_CREAT|O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC, mode 0600, then the file must be a private owned regular one.
        // rusqlite CREATES the file itself, so the mode is set at creation here, as gen3's os.open(..., 0o600) does:
        // sqlite's own default would take the umask's bits (0644 under this node's umask 022), and the verification
        // below would then refuse every use, leaving windows permanently UNKNOWN and a projection permanently whole.
        // The verification below stays, as the belt to this brace.
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false).mode(0o600);
        // O_NOFOLLOW through the infra primitive, not a raw std::fs open: a link planted at
        // the use path must refuse here, and the class-level gate refuses a raw open outside
        // fleetd-infra for exactly that reason.
        fleetd_infra::fs::open_no_follow(&path, &mut options, false)
            .map_err(|err| format!("MCP use state could not be opened: {err}"))?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = Connection::open_with_flags(&path, flags).map_err(|err| err.to_string())?;
        let meta = std::fs::symlink_metadata(&path).map_err(|err| err.to_string())?;
        if !meta.file_type().is_file() || crate::home::effective_uid() != Some(meta.uid()) || meta.mode() & 0o077 != 0 {
            return Err("MCP use state is not a private owned regular file".to_owned());
        }
        db.execute(
            "CREATE TABLE IF NOT EXISTS uses (seat TEXT, server TEXT, last REAL, calls INTEGER, PRIMARY KEY(seat,server))",
            [],
        ).map_err(|err| err.to_string())?;
        let mut uses: BTreeMap<String, BTreeMap<String, ServerUse>> = BTreeMap::new();
        {
            let mut stmt = db.prepare("SELECT seat,server,last,calls FROM uses").map_err(|err| err.to_string())?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, f64>(2)?, row.get::<_, i64>(3)?))
                })
                .map_err(|err| err.to_string())?;
            for row in rows {
                let (seat, server, last, calls) = row.map_err(|err| err.to_string())?;
                if !valid_seat(&seat) || server_of(&format!("mcp__{server}__call")).is_none() || !last.is_finite() || calls < 1 {
                    return Err("MCP use state row is malformed".to_owned());
                }
                uses.entry(seat).or_default().insert(server, ServerUse { last_use: last, observed_calls: calls });
            }
        }
        self.db = Some(db);
        self.uses = uses;
        self.loaded = true;
        Ok(())
    }

    /// Use the given clocks (gen3 `Usage(root, clock=, monotonic=)`), for a deterministic test.
    pub fn with_clocks(mut self, clock: fn() -> f64, monotonic: fn() -> f64) -> Usage {
        self.clock = clock;
        self.monotonic = monotonic;
        self.wall = (clock)();
        self.tick = (monotonic)();
        self
    }

    /// `_time(at)`: coverage is contiguous process lifetime, so a wall-clock step clears `since`.
    fn time(&mut self, at: f64) {
        let tick = (self.monotonic)();
        if !at.is_finite() || !tick.is_finite() { self.since.clear(); return; }
        if at < self.wall || ((at - self.wall) - (tick - self.tick)).abs() > 1.0 { self.since.clear(); }
        self.wall = at;
        self.tick = tick;
    }

    /// Arm coverage for `seat` at `at` (a test drives the window's start; the resident only gets it from a note).
    pub fn since_for_test(&mut self, seat: &str, at: f64) { self.since.insert(seat.to_owned(), at); }

    /// `gap`: a discontinuity in what could be observed resets coverage.
    pub fn gap(&mut self) { self.since.clear(); }

    /// `note(seat, tool)`: record one MCP tool observation. Never fails the caller: an unusable state is a gap.
    pub fn note(&mut self, seat: &str, tool: &str, at: Option<f64>) {
        if !valid_seat(seat) { self.gap(); return; }
        let at = at.unwrap_or_else(self.clock);
        if !at.is_finite() { self.gap(); return; }
        self.time(at);
        if self.load().is_err() { self.gap(); return; }
        self.since.entry(seat.to_owned()).or_insert(at);
        if tool.is_empty() || (tool.starts_with("mcp__") && tool.split("__").count() != 3) {
            self.gap();
            return;
        }
        let Some(server) = server_of(tool) else {
            if tool.starts_with("mcp__") { self.gap(); }
            return;
        };
        let calls = self.uses.get(seat).and_then(|s| s.get(server)).map_or(0i64, |o| o.observed_calls).saturating_add(1);
        let row = ServerUse { last_use: at, observed_calls: calls };
        let written = self.db.as_ref().ok_or(rusqlite::Error::InvalidQuery).and_then(|db| {
            db.execute(
                "INSERT INTO uses VALUES (?,?,?,?) ON CONFLICT(seat,server) DO UPDATE SET last=excluded.last,calls=excluded.calls",
                rusqlite::params![seat, server, at, row.observed_calls],
            )
        });
        match written {
            Ok(_) => { self.uses.entry(seat.to_owned()).or_default().insert(server.to_owned(), row); }
            Err(_) => self.gap(),
        }
    }

    /// `evidence(seat, now, days)`: full-window coverage or unknown, and the uses inside the window.
    pub fn evidence(&mut self, seat: &str, at: f64, days: f64) -> Evidence {
        self.time(at);
        if self.load().is_err() { self.gap(); }
        let since = self.since.get(seat).copied();
        if !at.is_finite() || !days.is_finite() || days <= 0.0 {
            return Evidence {
                status: "unknown", reason: "native hook coverage incomplete",
                coverage_since: since, uses: BTreeMap::new(),
            };
        }
        let cutoff = at - days * 86400.0;
        let measured = cutoff.is_finite() && since.is_some_and(|s| s.is_finite() && s <= cutoff);
        let uses = self.uses.get(seat).map(|servers| {
            servers.iter()
                .filter(|(_, row)| cutoff <= row.last_use && row.last_use <= at)
                .map(|(name, row)| (name.clone(), row.clone()))
                .collect()
        }).unwrap_or_default();
        Evidence {
            status: if measured { "measured" } else { "unknown" },
            reason: if measured { "full-window native hook observation" } else { "native hook coverage incomplete" },
            coverage_since: since,
            uses,
        }
    }

    /// `close`: drop the db and the in-memory state.
    pub fn close(&mut self) {
        self.db = None;
        self.loaded = false;
        self.since.clear();
        self.uses.clear();
    }
}

/// The servers a launch projection keeps (`seats/mcp.py` `Projection.prepare`): at UNKNOWN every inventory server
/// is kept, at a measured window only the servers with a use inside it, plus the seat's `keep` overrides; a keep
/// that names no inventory server is refused, never silently dropped.
pub fn projection_included(inventory: &[String], evidence: &Evidence, keep: &[String]) -> Result<Vec<String>, String> {
    let available: BTreeSet<&str> = inventory.iter().map(String::as_str).collect();
    if keep.iter().any(|name| !available.contains(name.as_str())) {
        return Err("MCP keep override names an unavailable server".to_owned());
    }
    let mut included: BTreeSet<String> = if evidence.status == "unknown" {
        inventory.iter().cloned().collect()
    } else {
        evidence.uses.keys().chain(keep.iter()).cloned().collect()
    };
    included.retain(|name| available.contains(name.as_str()));
    Ok(included.into_iter().collect())
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn monotonic_now() -> f64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64()
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    fn fixed_clock() -> f64 {
        1000.0
    }

    fn fixed_mono() -> f64 {
        10.0
    }

    #[test]
    fn note_saturates_observed_calls_at_i64_max() {
        let root = std::env::temp_dir().join(format!("fleetd-seats-w3-mcpuse-sat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut usage = Usage::new(&root).with_clocks(fixed_clock, fixed_mono);
        usage.note("seat-a", "mcp__srv__tool", Some(1000.0));
        usage.close();
        let db = root.join(".state").join("mcp-use").join("uses.sqlite3");
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE uses SET calls = ?1", rusqlite::params![i64::MAX]).unwrap();
        drop(conn);
        let mut usage = Usage::new(&root).with_clocks(fixed_clock, fixed_mono);
        usage.note("seat-a", "mcp__srv__tool", Some(1000.0));
        let calls = usage.uses.get("seat-a").and_then(|m| m.get("srv")).map(|u| u.observed_calls);
        assert_eq!(calls, Some(i64::MAX));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn non_finite_clock_and_negative_days_fail_closed() {
        let root = std::env::temp_dir().join(format!("fleetd-seats-w3-mcpuse-nan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut usage = Usage::new(&root).with_clocks(fixed_clock, fixed_mono);
        usage.note("seat-a", "mcp__srv__tool", Some(1000.0));
        assert!(usage.since.contains_key("seat-a"));
        usage.note("seat-a", "mcp__srv__tool", Some(f64::NAN));
        assert!(usage.since.is_empty(), "NaN timestamp must clear coverage");
        usage.since_for_test("seat-a", 1000.0);
        assert_eq!(usage.evidence("seat-a", 1000.0, -10.0).status, "unknown");
        assert_eq!(usage.evidence("seat-a", f64::INFINITY, 7.0).status, "unknown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
