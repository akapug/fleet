//! What a computer is good for and which settings follow: one set of rules for every machine, from what lent_look.sh reads there.
//! "fab node add" says it before its yes and keeps the settings with the machine's row (crate::lent); "fab init-local" says it of the
//! computer Fleet itself runs on ("fabd fit"). The rules choose only settings fab had already: what a node keeps back
//! (reserve), its light profile (crate::light_node), and the folder in memory for warm Rust builds (ci.target_ram, <hot>/target-ram).
//!
//! Each number below names where it comes from.

use crate::lent::Facts;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Kept free on any machine: a tenth of its memory, 8 GB at most (placement.mem_floor_gb and crate::lent::memory_floor).
const FREE_MAX_GB: f64 = 8.0;
/// The least memory a machine that runs jobs has, 8 GB as sold (crate::lent refuses less): a job that names none is given 6.
pub(crate) const LEAST_KB: u64 = 7_500_000;
/// What a job is given until fab has measured its kind. 30 h: nine jobs in ten took 5.7 GB or less, half of them 1.7.
const JOB_GB: f64 = 6.0;
/// Threads a job keeps busy. 30 h: three jobs in four used 1.8 or less.
const JOB_THREADS: u32 = 2;
/// Memory all jobs of a machine hold together, for each real core. 30 h: on five of six machines 3.1 to 3.3 in 95 minutes of a
/// hundred, on the one with 64 cores 1.6. The first where memory is no question, the second as the least.
const JOBS_GB_PER_CORE: f64 = 3.25;
const JOBS_LEAST_GB_PER_CORE: f64 = 1.6;
/// The folder in memory takes this part of the memory. 16 of 100 did well on the 64-core machine and 26 on a
/// 16-core one; with 32, jobs waited for memory.
const RAM_SHARE: u64 = 4;
/// One warm build may grow to 24 GB there (ci.target_slot_max_gb) and 6 stay free: in less than 32 it could fill up in a build's middle.
const RAM_LEAST_GB: u64 = 32;
const RAM_MOST_GB: u64 = 40;
/// With this much left beside all jobs, the whole work folder lies in memory: five warm builds and their checkouts. Half the
/// memory at most, what Linux itself gives a folder in memory that names no size.
const RAM_WHOLE_LEAST_GB: f64 = 128.0;
/// Memory that must be free besides, or fab builds on the drive (node_runner _ct_target_ram_admit).
const RAM_FREE_BESIDE_GB: f64 = 16.0;
/// Fleet's own computer with 32 GB as sold holds Fleet, its page and a handful of agents.
const HUB_ENOUGH_GB: f64 = 30.0;
/// More than this share of its memory written out to the drive since its start is worth a word. That alone is no lack of memory:
/// a 182 GB machine wrote 1.4 TB in two days because too many jobs were booked on it, and none after that was cured.
const SWAPPED_SHARE: f64 = 0.1;
/// How ready a kernel is to write memory out before it drops cached files: as it ships, and on a build machine (measured on six;
/// one had written 1.08 TB of memory out in a day with 96 GB free). Any other value there is somebody's own choice and stays.
pub(crate) const SWAPPINESS_SHIPPED: u64 = 60;
pub(crate) const SWAPPINESS_BUILDS: u64 = 10;
/// Pages written out while the look ran, 64 MB: the machine is short of memory now.
const SWAPPING_PAGES: u64 = 16_384;
/// What else runs there may grow by half until its busiest hour; one look cannot see that hour.
const GROWS: f64 = 1.5;
/// A light helper leaves its person this much free at least (light_node::DEFAULT_MEMORY_FLOOR_GB).
const PERSON_FREE_GB: f64 = 3.0;
/// A small write that waits this long makes every build wait. Six machines: 1.4 to 13 ms, and 55 on the one whose drive is its wall.
const SLOW_WRITE_MS: f64 = 20.0;
/// Under this much free, a home folder is no place for builds when another drive has more: fab's own 10 GB, and one 30 GB build folder.
const TIGHT_DISK_GB: u64 = 40;
/// A drive with this much of its life used, or this few months left, gets a second one beside it named as the part to add.
const WORN_PCT: u64 = 20;
const FEW_MONTHS: u64 = 24;
/// Under this much of its life used, the whole percents a drive tells are too coarse to reckon with; over ten years, too far off.
const WORN_READS_PCT: u64 = 3;
const FAR_MONTHS: u64 = 120;
/// What a drive takes in the first hours after a start says little of its days.
const RATE_AFTER_S: u64 = 6 * 3600;
const GIB_KB: f64 = 1_048_576.0;

/// A computer as its look says it. What did not read is None, and no rule takes it for good or bad.
#[derive(Debug, Clone, Default)]
pub(crate) struct Computer {
    pub threads: u32, pub cores: u32,
    pub memory_gb: f64, pub free_gb: f64,
    /// What else runs there, at its busiest where somebody knows it; None: judged from what is in use now.
    pub others_gb: Option<f64>,
    /// Memory written out to the drive: GB since its start, and whether it does so now.
    pub swapped_gb: f64, pub swapping: bool, pub swappiness: Option<u64>,
    /// It may write memory out to a drive; whether that one turns.
    pub swap_turns: Option<bool>,
    pub disk_free_gb: u64, pub turns: Option<bool>, pub usb: bool, pub write_ms: Option<f64>, pub worn_pct: Option<u64>,
    /// TB the drive has taken in its life, and TB a day since the machine's start (None in its first hours).
    pub written_tb: Option<f64>, pub tb_a_day: Option<f64>,
    /// The builds lie on a file system that is a file on another one; the package store lies on another one than the builds.
    pub inside_a_file: bool, pub packages_apart: bool,
    /// Other places this login may write: free GB, whether the drive turns, the folder.
    pub places: Vec<(u64, bool, String)>,
    /// The largest graphics card's memory; Some(0): a card is there and its memory does not read.
    pub card_gb: Option<u64>,
    pub core_ms: Option<u64>,
    pub virtual_machine: bool, pub steal_pm: u64, pub up_days: u64, pub wifi: bool,
    /// Somebody works at it, and it runs on a battery.
    pub person: bool, pub battery: bool,
    /// Who can mount a folder in memory: "self", "sudo", or "" for its administrator.
    pub root: String,
}

impl Computer {
    pub(crate) fn read(f: &Facts) -> Self {
        let opt = |key: &str| f.one(key).split_whitespace().next().and_then(|w| w.parse::<u64>().ok());
        let total = opt("memory_kb").unwrap_or(0) as f64 / GIB_KB;
        // A container's own limit, in bytes; "max" is none.
        let memory_gb = opt("memory_limit").map(|b| b as f64 / GIB_KB / 1024.0).filter(|l| *l > 0.0).map_or(total, |l| l.min(total));
        // A shell held to a few processors counts only those; the whole computer is meant, but in a container its share is all there is.
        let threads = opt(if f.one("virtual") == "none" && opt("all_threads").is_some() { "all_threads" } else { "cores" }).and_then(|n| u32::try_from(n).ok()).unwrap_or(1).max(1);
        let cores = opt("real_cores").and_then(|n| u32::try_from(n).ok()).filter(|n| (1..=threads).contains(n)).unwrap_or(threads);
        let drive: Vec<&str> = f.one("drive").split_whitespace().collect();
        let virtual_machine = !matches!(f.one("virtual"), "none" | "");
        // A virtual disk says of itself what its maker wrote there, not what lies under it.
        let turns = drive.get(1).filter(|_| !virtual_machine).map(|r| *r == "1");
        let person = f.all("person");
        Self {
            threads, cores, memory_gb, free_gb: (opt("memory_free_kb").unwrap_or(0) as f64 / GIB_KB).min(memory_gb), others_gb: None,
            swapped_gb: opt("swapped_pages").unwrap_or(0) as f64 * 4.0 / GIB_KB, swapping: opt("swapping").is_some_and(|pages| pages >= SWAPPING_PAGES), swappiness: opt("swappiness"),
            swap_turns: f.one("swap").split_whitespace().nth(1).map(|r| r == "1"),
            disk_free_gb: f.num("disk_kb", 1) >> 20, turns, usb: drive.get(2) == Some(&"usb"),
            write_ms: opt("write_us").filter(|us| *us > 0).map(|us| us as f64 / 1000.0), worn_pct: opt("worn"),
            written_tb: f.one("worn").split_whitespace().nth(1).and_then(|w| w.parse::<f64>().ok()).filter(|b| *b > 0.0).map(|b| b / 1e12),
            tb_a_day: opt("wrote").zip(opt("up_s").filter(|s| *s >= RATE_AFTER_S)).map(|(bytes, up)| bytes as f64 / 1e12 * 86_400.0 / up as f64),
            inside_a_file: !f.one("inside").is_empty(), packages_apart: f.one("package_store") == "apart",
            places: f.all("place").iter().filter_map(|p| {
                let w: Vec<&str> = p.splitn(5, ' ').collect();
                let [free, _, turns, by, at] = w[..] else { return None };
                Some((free.parse::<u64>().ok()? >> 20, turns == "1" || by == "usb", at.to_owned())).filter(|(_, _, at)| at.starts_with('/'))
            }).collect(),
            card_gb: f.all("card").iter().filter(|c| ["0x10de", "0x1002", "0x8086"].iter().any(|v| c.starts_with(v)))
                .map(|c| (c.split_whitespace().nth(1).and_then(|m| m.parse::<u64>().ok()).unwrap_or(0) + 512) >> 10).max(),
            core_ms: opt("core_ms").filter(|ms| *ms > 0), virtual_machine, steal_pm: opt("steal").unwrap_or(0), up_days: opt("up_s").unwrap_or(0) / 86_400,
            wifi: f.one("net") == "wifi", person: !person.is_empty(), battery: person.iter().any(|p| p == "laptop"), root: f.one("root").to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    /// Too small to run jobs: a screen for a Fleet that runs elsewhere.
    ThinClient,
    /// A person works there: small tests only, and all of it back when they need it.
    LightHelper,
    BuildMachine,
    /// Fleet itself and its agents run there.
    AgentHub,
}

/// What a machine's row keeps of its plan, and fab holds it to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Settings {
    pub role: Role,
    pub reserve_threads: u32,
    pub reserve_ram_gb: u64,
    /// The folder in memory, inside reserve_ram_gb; 0: none. It holds warm Rust builds, or the whole work folder.
    pub ram_folder_gb: u64,
    #[serde(default)] pub whole_in_ram: bool,
    /// Its kernel drops cached files before it writes memory out: vm.swappiness, which its setup sets and its leave puts back.
    #[serde(default)] pub swap_last: bool,
    /// capabilities.light, for a light helper.
    #[serde(default)] pub light: Option<Value>,
    /// The other drive its work folder lies on.
    #[serde(default)] pub work_at: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Plan { pub settings: Settings, pub free_gb: u64, pub jobs: u32, pub lines: Vec<String> }

impl Plan {
    pub(crate) fn doc(&self) -> Value {
        json!({ "settings": self.settings, "keeps_free_gb": self.free_gb, "jobs_at_once": self.jobs, "lines": self.lines })
    }
}

fn gb(v: f64) -> u64 { v.max(0.0).round() as u64 }
/// Memory as it is sold: 15.6 reads as 16.
fn sold(v: f64) -> u64 { let v = v.max(0.0); let step = if v < 12.0 { 1.0 } else if v < 64.0 { 4.0 } else { 16.0 }; ((v / step).ceil() * step) as u64 }
fn floor_gb(memory_gb: f64) -> f64 { (memory_gb / 10.0).min(FREE_MAX_GB) }
/// Threads kept back for the machine's own work: one for each 24, four at most, none where there are four or fewer.
fn kept_threads(threads: u32) -> u32 { if threads <= 4 { 0 } else { threads.div_ceil(24).min(4) } }

/// The rules. "hub": Fleet itself runs on it.
pub(crate) fn plan(c: &Computer, hub: bool) -> Plan {
    let others = c.others_gb.unwrap_or((c.memory_gb - c.free_gb).max(0.0) * GROWS);
    let slow_drive = c.turns == Some(true) || c.usb || c.write_ms.is_some_and(|ms| ms >= SLOW_WRITE_MS);
    let role = if hub { Role::AgentHub } else if c.memory_gb * GIB_KB < LEAST_KB as f64 { Role::ThinClient } else if c.person { Role::LightHelper } else { Role::BuildMachine };
    let mut s = Settings { role, reserve_threads: kept_threads(c.threads), reserve_ram_gb: 0, ram_folder_gb: 0, whole_in_ram: false, swap_last: false, light: None, work_at: None };
    let mut free = floor_gb(c.memory_gb);
    let mut lines = vec![looks(c)];

    if role == Role::ThinClient {
        lines.push(format!("Good for: a thin client. It is too small to run jobs or agents ({} GB of memory; the least is 8), and just right as the screen for them: Fleet's page in a browser and one terminal, with everything running on another computer (docs/thin-client-and-box.md).", gb(c.memory_gb)));
        lines.push(part(c, 0, 0, slow_drive, None));
        return Plan { settings: s, free_gb: gb(free), jobs: 0, lines };
    }
    if role == Role::AgentHub {
        // A person's desktop, the agents and Fleet itself all grow over the day: 15 in a hundred, 3 GB at least.
        free = (c.memory_gb * 0.15).clamp(PERSON_FREE_GB, FREE_MAX_GB).ceil();
        s.reserve_threads = if c.threads <= 4 { 1 } else if c.person { c.threads / 4 } else { kept_threads(c.threads).max(1) };
        let small = c.memory_gb < 15.0;
        lines.push(format!("Good for: Fleet itself and its agents{}{}.", if small { ", a few at a time: its memory is small" } else { "" },
            if c.battery { ". It sleeps when you close it, and the agents stop with it: a computer that stays on is the better home" } else { "" }));
    }
    let threads = c.threads.saturating_sub(s.reserve_threads).max(1);

    let mut why_no_folder = None;
    match role {
        Role::BuildMachine => {
            let left = |a_core: f64| (c.memory_gb - free - others - a_core * f64::from(c.cores)).max(0.0);
            let whole = left(JOBS_GB_PER_CORE).min(c.memory_gb / 2.0).min(c.free_gb - RAM_FREE_BESIDE_GB);
            // Laid over a work folder in use it would hide what lies there, so only the setup itself makes it, and its administrator never later.
            s.whole_in_ram = whole >= RAM_WHOLE_LEAST_GB && !c.root.is_empty();
            let folder = if s.whole_in_ram { whole as u64 } else { (left(JOBS_LEAST_GB_PER_CORE) as u64).min(sold(c.memory_gb) / RAM_SHARE).min(RAM_MOST_GB) } / 8 * 8;
            why_no_folder = if c.swapping { Some("it is short of memory now and writes it out to its drive".to_owned()) }
                else if sold(c.memory_gb) / RAM_SHARE < RAM_LEAST_GB { Some(format!("that pays from {} GB of memory on", RAM_LEAST_GB * RAM_SHARE)) }
                else if folder < RAM_LEAST_GB { Some("its jobs need the memory themselves".to_owned()) }
                else if c.free_gb < folder as f64 + RAM_FREE_BESIDE_GB { Some(format!("only {} GB are free now", gb(c.free_gb))) }
                else { None };
            if why_no_folder.is_none() { s.ram_folder_gb = folder; } else { s.whole_in_ram = false; }
            s.swap_last = c.swap_turns.is_some() && c.swappiness == Some(SWAPPINESS_SHIPPED);
            // Kept back for a folder that is there. One its administrator has yet to make is seen as used memory once it fills.
            s.reserve_ram_gb = others.ceil() as u64 + if c.root.is_empty() { 0 } else { s.ram_folder_gb };
        }
        Role::LightHelper => {
            free = free.max(PERSON_FREE_GB);
            s.reserve_threads = c.threads / 2;
            s.reserve_ram_gb = gb(free) + 1;
            let job_gb = ((c.memory_gb - others - free) / 2.0).clamp(1.0, 4.0) as u64;
            s.light = Some(json!({ "job_cores_max": (c.threads / 2).clamp(1, 4), "job_memory_gb_max": job_gb, "memory_floor_gb": gb(free), "ac_only": c.battery, "kinds": ["TEST"] }));
        }
        Role::AgentHub | Role::ThinClient => {}
    }

    let room = (c.memory_gb - free - others - s.ram_folder_gb as f64).max(0.0);
    let by_threads = (threads / JOB_THREADS).max(1);
    let by_memory = ((room / JOB_GB) as u32).max(1);
    let jobs = if role == Role::LightHelper { (c.threads / 2 / JOB_THREADS).clamp(1, 2) } else { by_threads.min(by_memory) };
    let mut also = Vec::new();
    match c.card_gb {
        Some(m) if m >= 15 => also.push(format!("a local model for your agents (its card has {m} GB)")),
        Some(m) if m >= 8 => also.push(format!("a small local model, such as speech or search (its card has {m} GB)")),
        _ => {}
    }
    match role {
        Role::BuildMachine => {
            if !c.virtual_machine && c.memory_gb >= 15.0 && c.cores >= 4 && !slow_drive { also.push("the home of Fleet and its agents, if it stays on".to_owned()); }
            lines.push(format!("Good for: builds and tests{}.", if also.is_empty() { String::new() } else { format!("; also {}", also.join(", and ")) }));
            lines.push(format!("Jobs: about {jobs} at once ({} limits it), until Fab has measured yours. It keeps {} GB of memory free{}{}.", if by_memory < by_threads { "memory" } else { "the processor" }, gb(free).max(1),
                if s.reserve_threads > 0 { format!(" and {} of {} threads", s.reserve_threads, c.threads) } else { String::new() },
                if s.swap_last { format!(", and{} drops cached files before it writes memory to {} (vm.swappiness {SWAPPINESS_BUILDS}, now {SWAPPINESS_SHIPPED})", if c.root.is_empty() { ", once its administrator has set that," } else { "" }, if c.swap_turns == Some(false) && !c.virtual_machine { "the SSD" } else { "the drive" }) } else { String::new() }));
            lines.push(match &why_no_folder {
                None if s.whole_in_ram => format!("Work folder in memory: all of it, up to {} GB, so its jobs hardly touch the drive. A power cut or restart empties it: it holds only what can be built or fetched again.", s.ram_folder_gb),
                None => format!("Rust builds in memory: a folder of {} GB, which spares the drive. A power cut or restart empties it: it holds only what can be built again.", s.ram_folder_gb),
                Some(why) => format!("Rust builds in memory: no, {why}. Builds stay on the drive."),
            });
        }
        Role::LightHelper => {
            lines.push(format!("Good for: small tests while you do not need it{}. Somebody works at it, so it gets no builds, and a test stops when you need the computer.", if also.is_empty() { String::new() } else { format!("; also {}", also.join(", and ")) }));
            lines.push(format!("Jobs: at most {jobs} at once, half of its {} threads at most, {} GB of memory always free for you{}.", c.threads, gb(free), if c.battery { ", and none on battery" } else { "" }));
        }
        Role::AgentHub => {
            lines.push(format!("Tests here: about {jobs} at once. Fab starts none that would leave under {} GB of memory free, and keeps {} of {} threads for you and the agents.", gb(free), s.reserve_threads, c.threads));
            lines.push("Heavy builds: better on a second computer, an old one or one rented by the hour: fab node add --help.".to_owned());
        }
        Role::ThinClient => {}
    }
    if role != Role::AgentHub && !s.whole_in_ram {
        if c.turns == Some(true) || c.disk_free_gb < TIGHT_DISK_GB {
            let better = c.places.iter().filter(|(free, turns, _)| !turns && *free >= TIGHT_DISK_GB && (c.turns == Some(true) || *free >= 3 * c.disk_free_gb)).max_by_key(|(free, ..)| *free);
            if let Some((free, _, at)) = better {
                s.work_at = Some(at.clone());
                lines.push(format!("Work folder: on the drive at {at}, with {free} GB free; its home folder's drive is {}.", if c.turns == Some(true) { "a slow turning one" } else { "nearly full" }));
            }
        }
    }
    lines.extend(drive_says(c, s.swap_last));
    lines.push(part(c, by_memory, by_threads, slow_drive && s.work_at.is_none() && !s.whole_in_ram, Some((free + others + s.ram_folder_gb as f64, role))));
    Plan { settings: s, free_gb: gb(free).max(1), jobs, lines }
}

/// The computer in one line, as its look found it.
fn looks(c: &Computer) -> String {
    let speed = match c.core_ms { Some(ms) if ms <= 60 => " fast", Some(ms) if ms > 150 => " slow", _ => "" };
    let drive = match (c.turns, c.usb) {
        (_, true) => "a USB drive", (Some(true), _) => "a turning drive", (Some(false), _) => "an SSD", _ => "its drive",
    };
    let mut said = format!("{} cores ({} threads){speed}, {} GB of memory with {} free, {} GB free on {drive}", c.cores, c.threads, gb(c.memory_gb), gb(c.free_gb), c.disk_free_gb);
    if c.virtual_machine { said.push_str("; a virtual machine, so likely a rented one"); }
    if c.steal_pm >= 20 { said.push_str(&format!(", whose processors others use too ({} % of the time)", c.steal_pm / 10)); }
    if c.up_days >= 7 { said.push_str(&format!("; on for {} days", c.up_days)); }
    said.push('.');
    said
}

/// Months until the drive has taken what its maker rates it for, at the rate since the machine's start.
fn months_left(c: &Computer) -> Option<u64> {
    let worn = c.worn_pct.filter(|w| *w >= WORN_READS_PCT)? as f64;
    let rate = c.tb_a_day.filter(|r| *r > 0.0)?;
    Some(((100.0 - worn).max(0.0) / worn * c.written_tb? / rate / 30.4) as u64)
}

/// What wears its drive or slows it, in one line; None when nothing does or nothing reads.
fn drive_says(c: &Computer, swap_last: bool) -> Option<String> {
    let mut said = Vec::new();
    match (c.worn_pct.filter(|_| !c.virtual_machine), months_left(c)) {
        (Some(w), Some(n)) if n < FAR_MONTHS => said.push(format!("Its drive lasts about {n} months at this rate: {w} % of its life is used, and it takes {:.1} TB a day.", c.tb_a_day.unwrap_or_default())),
        (Some(w), _) if w >= WORN_PCT => said.push(format!("{w} % of its drive's life is used.")),
        _ => {}
    }
    if c.inside_a_file { said.push("The builds lie on a file system inside a file, and each write is kept account of twice: a partition of their own is better.".to_owned()); }
    if c.packages_apart { said.push("The package store lies on another file system than the builds, so packages are copied and not linked: keep both on one.".to_owned()); }
    if c.swapped_gb > c.memory_gb * SWAPPED_SHARE {
        // On a computer somebody works at, a slow window is worse than a few writes.
        let rare = !swap_last && !c.person && c.swappiness.is_none_or(|s| s > SWAPPINESS_BUILDS);
        said.push(format!("It has written {} GB of memory out to the drive since its start{}.", gb(c.swapped_gb),
            if rare { format!("; its administrator can make that rare: sudo sysctl vm.swappiness={SWAPPINESS_BUILDS}") } else { String::new() }));
    }
    (!said.is_empty()).then(|| said.join(" "))
}

/// The one cheap change that would help most.
fn part(c: &Computer, by_memory: u32, by_threads: u32, slow_drive: bool, used: Option<(f64, Role)>) -> String {
    // A few jobs more are no reason to buy, and Fleet's own computer sends its heavy jobs elsewhere.
    let short_of_memory = by_memory * 4 < by_threads * 3 && !(c.memory_gb >= HUB_ENOUGH_GB && matches!(used, Some((_, Role::AgentHub))));
    let wants = used.map(|(gone, _)| sold(gone + f64::from(by_threads) * JOB_GB));
    if c.virtual_machine {
        return match wants.filter(|_| short_of_memory) {
            Some(gb) => format!("To run more at once: rent the size with {gb} GB of memory, for about {by_threads} jobs."),
            None => "It is rented as it is: nothing in it holds the others back.".to_owned(),
        };
    }
    let what = if used.is_none() { format!("more memory: from 8 GB on it can run jobs too (it has {})", gb(c.memory_gb)) }
        else if c.worn_pct.is_some_and(|w| w >= WORN_PCT) || months_left(c).is_some_and(|n| n < FEW_MONTHS) { "a second drive for the builds, before this one is worn out".to_owned() }
        else if slow_drive { "an SSD for its system and builds: now every job waits for the drive".to_owned() }
        else if short_of_memory { format!("more memory: with {} GB it runs about {by_threads} jobs at once instead of {by_memory}", wants.unwrap_or_default()) }
        else if c.wifi { "a network cable: over Wi-Fi each job waits longer for its files".to_owned() }
        else { return "One cheap part: none needed, nothing in it holds the others back.".to_owned() };
    format!("One cheap part that would help: {what}.")
}

/// The settings a plan for Fleet's own computer sets in fabd.json, where its next start reads them.
fn own_settings(plan: &Plan) -> [(&'static str, Value); 2] {
    [("placement.mem_floor_gb", json!(plan.free_gb)), ("placement.local_reserve_threads", json!(plan.settings.reserve_threads))]
}

const USAGE: &str = "usage: fabd fit [--state-root DIR --apply] : looks at this computer and prints its plan as JSON; --apply writes the plan's settings into DIR/fabd.json, for fabd's next start";

/// "fabd fit": the look and the plan for the computer it runs on, for "fab init-local". A setting somebody made there stays.
pub(crate) fn cmd(args: &[String]) -> i32 {
    let (mut root, mut apply, mut it) = (None, false, args.iter());
    while let Some(a) = it.next() {
        match a.as_str() {
            "--apply" => apply = true,
            "--state-root" => root = it.next().cloned(),
            _ => { eprintln!("{USAGE}"); return if matches!(a.as_str(), "--help" | "-h") { 0 } else { 2 }; }
        }
    }
    match own(root.filter(|_| apply).as_deref(), apply) {
        Ok(doc) => { println!("{doc}"); 0 }
        Err(e) => { eprintln!("fabd: fit: {e}"); 1 }
    }
}

fn own(root: Option<&str>, apply: bool) -> Result<Value, String> {
    let mut sh = std::process::Command::new("sh");
    let script = format!("FOLDER=fab-lent-none\n{}", crate::lent::LOOK_SH);
    let out = fleetd_infra::child::capped(sh.arg("-s"), Some(script.as_bytes()), std::time::Duration::from_secs(90), 64 << 10).map_err(|e| format!("sh did not start: {e}"))?;
    let facts = Facts::read(&out.out_text());
    if facts.one("os") != "Linux" || facts.num("memory_kb", 0) == 0 { return Err(format!("it reads no {} computer yet, only Linux ones", facts.one("os"))); }
    let plan = plan(&Computer::read(&facts), true);
    let mut doc = plan.doc();
    let set = own_settings(&plan);
    doc["sets"] = Value::Object(set.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect());
    if apply {
        let root = root.ok_or(USAGE)?;
        let cfg = crate::daemon::load_fab_config(std::path::Path::new(root), None, None)?;
        for (key, value) in set {
            if cfg.extra.contains_key(key) { doc["sets"].as_object_mut().map(|m| m.remove(key)); continue; }
            crate::policy_file::write(&cfg, key, Some(&value), "fab init-local", "the plan for this computer (fabd fit)", None).map_err(|e| e.message)?;
        }
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine nobody sits at, with an SSD that writes well.
    fn machine(cores: u32, threads: u32, memory_gb: f64, others: f64) -> Computer {
        Computer { threads, cores, memory_gb, free_gb: memory_gb - others, others_gb: Some(others), disk_free_gb: 200, turns: Some(false), write_ms: Some(4.0), ..Computer::default() }
    }
    fn settings(c: &Computer) -> (Role, u32, u64) { let s = plan(c, false).settings; (s.role, s.reserve_threads, s.ram_folder_gb) }

    /// danger: refusal: a rule that no longer refuses a folder in memory fills a stranger's computer. The rules are judged on
    /// machines that run builds every day, each with what else it carries at its busiest hour.
    #[test]
    fn the_rules_give_what_stands_on_machines_that_work_all_day() {
        use Role::BuildMachine as B;
        // Memory, what else runs there, and the threads and the folder a person had arrived at by hand.
        assert_eq!(settings(&machine(4, 8, 31.0, 2.0)), (B, 1, 0), "an office PC with 32 GB: by hand 1 and none");
        assert_eq!(settings(&machine(24, 48, 247.0, 72.0)), (B, 2, 40), "a workstation that also serves models: by hand none yet, 40 planned");
        assert_eq!(settings(&machine(64, 128, 251.0, 24.0)), (B, 4, 40), "64 cores on 251 GB: by hand 4 and 40");
        let whole = |c: Computer| { let s = plan(&Computer { root: "sudo".to_owned(), ..c }, false).settings; (s.whole_in_ram, s.ram_folder_gb) };
        assert_eq!(whole(machine(20, 40, 413.0, 80.0)), (true, 200), "two sockets, 413 GB: by hand the whole work folder in memory, 225");
        assert_eq!(whole(machine(24, 48, 1002.0, 244.0)), (true, 496), "two sockets, 1 TB: by hand the whole work folder in memory, 548");
        assert_eq!(whole(machine(24, 48, 247.0, 72.0)), (false, 40));
        assert_eq!(settings(&machine(20, 40, 413.0, 80.0)), (B, 2, 40), "its administrator can add the small folder at any time, the whole one never");
        // A quarter of its drive's life is used, and it wrote 1.4 TB of memory out because too much was booked there: by hand 2 and 48.
        let worn = Computer { swapped_gb: 1382.0, worn_pct: Some(25), written_tb: Some(369.8), tb_a_day: Some(7.5), ..machine(16, 32, 182.0, 72.0) };
        assert_eq!(settings(&worn), (B, 2, 40));
        let lines = plan(&worn, false).lines.join("\n");
        assert!(lines.contains("lasts about 4 months at this rate") && lines.contains("vm.swappiness=10") && lines.contains("a second drive"), "{lines}");
        assert_eq!(settings(&Computer { swapping: true, ..worn }), (B, 2, 0), "short of memory at this moment");
    }

    /// danger: refusal: a kernel setting is changed on a computer that is somebody's own, or over its owner's choice.
    #[test]
    fn only_a_build_machine_as_it_shipped_is_told_to_drop_cached_files_first() {
        let c = Computer { swappiness: Some(60), swap_turns: Some(false), swapped_gb: 90.0, ..machine(8, 16, 62.0, 4.0) };
        let of = |c: Computer, hub| { let p = plan(&c, hub); (p.settings.swap_last, p.lines.join("\n")) };
        let (set, said) = of(c.clone(), false);
        assert!(set && said.contains("to the SSD (vm.swappiness 10, now 60)") && !said.contains("sudo sysctl"), "{said}");
        for (other, why) in [(Computer { swappiness: Some(30), ..c.clone() }, "its owner chose"), (Computer { swappiness: Some(10), ..c.clone() }, "it is so already"),
            (Computer { swap_turns: None, ..c.clone() }, "it has no swap on a drive"), (Computer { swappiness: None, ..c.clone() }, "not read"), (Computer { person: true, ..c.clone() }, "somebody works at it")] {
            assert!(!of(other, false).0, "{why}");
        }
        assert!(!of(Computer { person: true, ..c.clone() }, false).1.contains("vm.swappiness"), "nor is it advised there");
        assert!(!of(c, true).0, "Fleet's own computer");
    }

    #[test]
    fn a_machine_too_small_is_told_what_it_is_good_for() {
        let p = plan(&machine(2, 4, 3.8, 0.5), false);
        assert_eq!((p.settings.role, p.jobs, p.settings.ram_folder_gb), (Role::ThinClient, 0, 0));
        assert!(p.lines[1].contains("thin client") && p.lines.iter().any(|l| l.contains("more memory")), "{:?}", p.lines);
    }

    /// danger: refusal: a computer somebody works at is filled with builds, or runs its battery down for them.
    #[test]
    fn a_computer_a_person_works_at_lends_little_and_takes_it_back() {
        let c = Computer { person: true, battery: true, ..machine(12, 24, 21.0, 9.0) };
        let p = plan(&c, false);
        assert_eq!((p.settings.role, p.settings.reserve_threads, p.settings.reserve_ram_gb, p.settings.ram_folder_gb), (Role::LightHelper, 12, 4, 0));
        assert_eq!(p.settings.light.unwrap(), json!({ "job_cores_max": 4, "job_memory_gb_max": 4, "memory_floor_gb": 3, "ac_only": true, "kinds": ["TEST"] }));
        let big = plan(&Computer { person: true, ..machine(32, 64, 251.0, 20.0) }, false).settings;
        assert_eq!((big.role, big.ram_folder_gb), (Role::LightHelper, 0), "much memory makes no build machine of it");
    }

    #[test]
    fn what_does_not_read_or_is_unsure_gives_no_folder_in_memory() {
        let big = machine(16, 32, 251.0, 10.0);
        assert_eq!(settings(&big).2, 40);
        assert_eq!(settings(&Computer { free_gb: 50.0, ..big.clone() }).2, 0, "little is free now");
        assert_eq!(settings(&Computer { others_gb: None, free_gb: 120.0, ..big.clone() }).2, 0, "what runs there may grow");
        assert_eq!(settings(&machine(8, 16, 125.0, 4.0)).2, 32, "128 GB as sold");
        // Its administrator has yet to make the folder, so nothing is kept back for it.
        assert_eq!((plan(&big, false).settings.reserve_ram_gb, plan(&Computer { root: "self".into(), ..big }, false).settings.reserve_ram_gb), (10, 50));
        assert_eq!(plan(&Computer { threads: 1, cores: 1, ..Computer::default() }, false).settings.role, Role::ThinClient, "nothing read");
    }

    #[test]
    fn a_plan_is_at_most_eight_lines_and_names_no_part_for_a_rented_machine() {
        let place = vec![(500, false, "/data".to_owned()), (900, true, "/old".to_owned())];
        for c in [machine(2, 2, 7.6, 1.0), machine(8, 16, 62.0, 2.0), Computer { turns: Some(true), places: place.clone(), card_gb: Some(24), wifi: true, ..machine(4, 8, 31.0, 1.0) },
            Computer { virtual_machine: true, turns: None, steal_pm: 60, ..machine(8, 8, 15.6, 1.0) }, Computer { disk_free_gb: 12, places: place, person: true, ..machine(4, 8, 15.6, 5.0) }] {
            for hub in [false, true] {
                let p = plan(&c, hub);
                assert!(p.lines.len() <= 7, "one line is left for the yes: {:?}", p.lines);
                assert!(!c.virtual_machine || !p.lines.iter().any(|l| l.contains("One cheap part")), "{:?}", p.lines);
                if !hub { assert_eq!(p.settings.work_at.as_deref(), (c.turns == Some(true) || c.disk_free_gb < 40).then_some("/data")); }
            }
        }
    }

    #[test]
    fn the_look_reads_into_a_computer() {
        let f = Facts::read("cores=2\nall_threads=8\nreal_cores=4\nmemory_kb=32505856\nmemory_free_kb=20971520\nmemory_limit=max\nswapped_pages=3000000\nswapping=20000\nup_s=172800\nwrote=15000000000000\nworn=25 369770429440000\ninside=/data/work.img\npackages=apt-get\npackage_store=apart\nswappiness=60\nswap=nvme0n1 0 nvme\ndisk_kb=1 104857600\nvirtual=none\ndrive=sda 1 sata\nplace=209715200 nvme1n1 0 nvme /my data\nplace=1 \ncard=0x1a03 0\ncard=0x10de 0\ncard=0x10de 11264\nperson=laptop\nwrite_us=9000\n");
        let c = Computer::read(&f);
        assert_eq!((c.threads, c.cores, gb(c.memory_gb), gb(c.free_gb), c.disk_free_gb, gb(c.swapped_gb), c.swapping), (8, 4, 31, 20, 100, 11, true));
        assert_eq!((c.swappiness, c.swap_turns), (Some(60), Some(false)));
        assert_eq!((c.inside_a_file, c.packages_apart, c.worn_pct, c.tb_a_day, months_left(&c)), (true, true, Some(25), Some(7.5), Some(4)));
        assert_eq!((c.turns, c.card_gb, c.person, c.battery, c.places), (Some(true), Some(11), true, true, vec![(200, false, "/my data".to_owned())]));
        assert_eq!(Computer::read(&Facts::read("memory_kb=32505856\nmemory_limit=8589934592\n")).memory_gb, 8.0);
    }
}
