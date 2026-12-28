//! A planted `/proc` tree and a planted cgroup unit, so a resident sampler is judged on files a test can read.

// Shared: each suite plants the rows it judges, leaving the other suite's helpers unused in its copy.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// The planted unit's name: the resident pattern the look reads, with its `*` filled by the test's tag, so the unit
/// is one `sample_residents` picks up whatever the shipped pattern says.
fn unit_name(tag: &str) -> String {
    fleetd_bones::stack_pass::look::LookSettings::defaults()
        .resident_units
        .first()
        .map(|p| p.replace('*', tag))
        .unwrap_or_else(|| format!("unit-{tag}"))
}

/// What one planted process reads and spends on one look. A field left `None` is one the kernel did not answer.
#[derive(Clone, Debug, Default)]
pub struct ProcRow {
    /// `/proc/<pid>/stat` field 22: the process's start ticks, the identity a reused pid is told apart by.
    pub start: u64,
    /// `/proc/<pid>/stat` fields 14 + 15 (`utime` + `stime`), the CPU the process has spent since its start.
    pub cpu_ticks: u64,
    pub read_bytes: Option<u64>,
    pub write_bytes: Option<u64>,
    /// `/proc/<pid>/cmdline` as the kernel writes it: argv joined with NUL bytes.
    pub cmdline: Option<String>,
}

impl ProcRow {
    /// A row that reads IO and nothing else: what `resident read rate` and `resident write rate` are judged on.
    pub fn io(start: u64, read_bytes: Option<u64>, write_bytes: Option<u64>) -> Self {
        Self { start, read_bytes, write_bytes, ..Self::default() }
    }

    /// A row that runs a script and spends CPU: what `children cpu` is judged on.
    pub fn script(cmdline: &str, start: u64, cpu_ticks: u64) -> Self {
        Self { start, cpu_ticks, cmdline: Some(cmdline.to_owned()), ..Self::default() }
    }
}

pub struct ProcTree {
    root: PathBuf,
    manager: PathBuf,
    proc: PathBuf,
    unit: PathBuf,
}

impl ProcTree {
    pub fn new(tag: &str) -> Self {
        let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("fleetd_bones_proc_{}_{}_{}", tag, std::process::id(), n));
        let _ = std::fs::remove_dir_all(&root);
        let manager = root.join("sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service");
        let unit = manager.join("fleet.slice").join(unit_name(tag));
        let proc = root.join("proc");
        std::fs::create_dir_all(&unit).unwrap();
        std::fs::create_dir_all(&proc).unwrap();
        Self { root, manager, proc, unit }
    }

    /// The unit's `cgroup.procs`: the pids one look of `sample_residents` reads.
    pub fn set_procs(&self, pids: &[u32]) {
        let body = pids.iter().map(|p| format!("{p}\n")).collect::<String>();
        std::fs::write(self.unit.join("cgroup.procs"), body).unwrap();
    }

    pub fn plant(&self, pid: u32, row: ProcRow) {
        let pdir = self.proc.join(pid.to_string());
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(pdir.join("stat"), stat_line(pid, row.start, row.cpu_ticks)).unwrap();
        std::fs::write(pdir.join("status"), "VmRSS:\t102400 kB\n").unwrap();
        std::fs::write(pdir.join("smaps_rollup"), "Rss:\t102400 kB\n").unwrap();
        let io_path = pdir.join("io");
        let _ = std::fs::remove_dir_all(&io_path);
        let _ = std::fs::remove_file(&io_path);
        let mut io = String::new();
        if let Some(r) = row.read_bytes {
            io.push_str(&format!("read_bytes: {r}\n"));
        }
        if let Some(w) = row.write_bytes {
            io.push_str(&format!("write_bytes: {w}\n"));
        }
        std::fs::write(&io_path, io).unwrap();
        if let Some(cmd) = &row.cmdline {
            std::fs::write(pdir.join("cmdline"), cmd).unwrap();
        }
    }

    pub fn remove_proc(&self, pid: u32) {
        let _ = std::fs::remove_dir_all(self.proc.join(pid.to_string()));
    }

    pub fn manager(&self) -> &Path {
        &self.manager
    }

    pub fn proc(&self) -> &Path {
        &self.proc
    }
}

impl Drop for ProcTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The stack item named `name` a resident state prints, or a panic naming what is missing.
pub fn find_item(
    st: &fleetd_bones::stack_pass::ResidentState,
    settings: &fleetd_bones::stack_pass::ResidentSettings,
    name: &str,
) -> fleetd_bones::stack_pass::StackItem {
    st.items(settings)
        .into_iter()
        .find(|i| i.item == name)
        .unwrap_or_else(|| panic!("missing item {name:?}"))
}

/// `/proc/<pid>/stat` as the kernel writes the fields a resident sampler reads: everything after the last `)` is
/// field 3 on, so `utime`+`stime` are fields 14 and 15 (index 11 and 12 here) and start ticks are field 22 (index 19).
pub fn stat_line(pid: u32, start: u64, cpu_ticks: u64) -> String {
    let mut f = vec!["0".to_string(); 22];
    f[0] = "S".into();
    f[1] = "1".into();
    f[11] = (cpu_ticks / 2).to_string();
    f[12] = (cpu_ticks - cpu_ticks / 2).to_string();
    f[19] = start.to_string();
    format!("{pid} (fleetd) {}", f.join(" "))
}