//! Planned restarts of the build boxes (`fab maint reboot`): a box that needs one, for an update, a kernel or a rebuilt card driver, restarts by itself in its own window, one box at a time, and takes work again only once a small job has passed on it.
//!
//! OFF until a box is named: `node.reboot_boxes` (the site sets `fabd_node.reboot_boxes`) lists the boxes that may restart by
//! themselves. A box in `node.reboot_auto` or `node.reboot_report` alone is read and reported and never restarted, and the box
//! fabd runs on never is.
//!
//! One round (`fabd-reboot`, its own thread, no store lock held across ssh) reads each listed box, begins at most one restart and
//! takes the one under way one step on:
//! - draining: a drain hold of its own kind (node_drain) lets running jobs finish. It kills none: past
//!   `node.reboot_drain_max_s` the hold ends and the box waits for another night.
//! - asked: after one more look at the box and at what listens on it. The record is on disk before the ask, so a fabd that
//!   starts in the middle verifies this restart and never asks a second.
//! - proving: a new boot id, then one job of the hold's own generation (its return canary); only its success ends the hold.
//!
//! A box that does not come back, or whose job fails, is paged once, keeps its hold, and no other box follows it.
//!
//! What cannot be read is a reason to wait, never a pass. fabd never power-cycles a box.

use crate::engine::JobEngine;
use crate::node_drain::{self, gen_of, holds_on, running_jobs};
use crate::node_runner::{NodeRunner, SshCallOpts};
use crate::store::{FabStore, JobState, NodeStatus, StoreSnapshot};
use crate::{now_ms, FabConfig, FabError};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::Zone;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

const ROUND_S: u64 = 30;
/// Well inside the time a stopping fabd gets, since it waits for the round's last call.
const SSH_S: u64 = 30;
const PAGE_S: u64 = 60;
/// A reading older than this is taken again before a restart begins.
const FRESH_S: i64 = 60;
/// After a drain that did not finish, or a service a restart would lose: the next night, not the next half hour.
const NEXT_NIGHT_S: i64 = 20 * 3600;
const PAGE_RETRY_S: i64 = 300;
/// `node_drain::KIND_KEY` of a restart's hold: autosleep takes over a hold of kind drain or maintain, never this one.
pub const HOLD_KIND: &str = "restart";

/// What defers a restart on the box itself: `--path P` (it exists), `--path P=WORD` (P holds WORD), `--proc PATTERN`, a package
/// install under way, and a person logged in at its screen. One DEFER line each; UNREAD for what could not be told.
const DEFER_SH: &str = r#"
export LC_ALL=C
H=; M=; C=()
defer() { H=1; printf 'DEFER %s\n' "$*"; }
unread() { H=1; printf 'UNREAD %s\n' "$*"; }
there() {
  E=$(stat -L -- "$1" 2>&1 >/dev/null) && return 0
  case "$E" in *'No such file'*|*'Not a directory'*) return 1;; esac
  unread "path $1"; return 1
}
for A in "$@"; do
  case "$A" in --mod|--path|--proc|--cmd|--boot) M=$A; continue;; esac
  case "$M" in
    --path) P=$A; case "$P" in "~/"*) P=$HOME/${P#"~/"};; esac
      if there "$P"; then defer "path $A"
      elif [ "$P" != "${P%=*}" ] && there "${P%=*}"; then
        if W=$(cat -- "${P%=*}" 2>/dev/null); then W=$(printf '%s' "$W" | tr -d '[:space:]'); [ "$W" = "${P##*=}" ] && defer "path $A"
        else unread "path ${P%=*}"; fi
      fi;;
    --proc) pgrep -f -- "$A" >/dev/null 2>&1; R=$?
      case $R in 0) defer "proc $A";; 1) ;; *) unread "proc $A";; esac;;
    --cmd) C+=("$A");;
    --boot) WANT=$A;;
  esac
done
pgrep -x 'dpkg|apt|apt-get' >/dev/null 2>&1 && defer "a package install is running"
if L=$(loginctl list-sessions --no-legend --no-pager 2>/dev/null); then
  for I in $(printf '%s\n' "$L" | awk '{print $1}'); do
    X=$(loginctl show-session "$I" -p Name -p Seat -p Class -p State 2>/dev/null) || {
      # Ended since the list was read, or not to be read.
      loginctl list-sessions --no-legend --no-pager 2>/dev/null | awk '{print $1}' | grep -qx "$I" && unread "login $I"
      continue
    }
    case "$X" in *Seat=seat*) ;; *) continue;; esac
    case "$X" in *State=closing*) continue;; esac
    case "$X" in *Class=user*) defer "$(printf '%s\n' "$X" | sed -n 's/^Name=//p') is logged in at its screen";; esac
  done
else unread logins; fi
"#;

/// The boot id, the running kernel, the restart flag, the boot menu with the images it can start, and the card drivers whose
/// module on disk is not the loaded one.
const NEEDS_SH: &str = r#"
B=$(cat /proc/sys/kernel/random/boot_id) && K=$(uname -r) || exit 1
printf 'BOOT %s\nKERNEL %s\nUPSINCE %s\n' "$B" "$K" "$(sed -n 's/^btime //p' /proc/stat)"
F=/run/reboot-required
if there "$F"; then
  P=; if there "$F.pkgs"; then P=$(sort -u "$F.pkgs" | tr '\n' ' ') || unread "$F.pkgs"; fi
  printf 'FLAG %s\n' "$P"
fi
G=/boot/grub
if ! sudo -n true 2>/dev/null; then unread 'the boot menu (no sudo)'
elif sudo -n test -e $G/grub.cfg; then
  if sudo -n test -e $G/grubenv; then
    E=$(sudo -n cat $G/grubenv | tr -d '\0') && [ -n "$E" ] || unread "$G/grubenv"
    printf '%s\n' "$E" | sed -nE 's/^((next|saved)_entry=)/ENV \1/p'
  fi
  T=$(sudo -n cat $G/grub.cfg; ! sudo -n test -e $G/custom.cfg || sudo -n cat $G/custom.cfg) && [ -n "$T" ] || unread "$G/grub.cfg"
  printf '%s\n' "$T" | grep -E '^[[:space:]]*(set default=|menuentry |submenu |linux[a-z0-9]*[[:space:]]|initrd[a-z0-9]*[[:space:]]|\}[[:space:]]*$)' | sed 's/^/MENU /'
  for I in /boot/vmlinuz-* /boot/initrd.img-*; do [ -s "$I" ] && printf 'IMAGE %s %s\n' "$(stat -Lc %Y "$I")" "${I##*/}"; done
else printf 'NOMENU\n'; fi
MI=$(command -v modinfo || echo /sbin/modinfo); M=
for A in "$@"; do
  case "$A" in --*) M=$A; continue;; esac
  [ "$M" = --mod ] && [ -r "/sys/module/$A/srcversion" ] || continue
  L=$(cat "/sys/module/$A/srcversion"); D=$("$MI" -F srcversion "$A" 2>/dev/null) || continue
  [ -n "$D" ] && [ "$L" != "$D" ] && printf 'MODULE %s\n' "$A"
done
printf 'END\n'
"#;

/// The ask: the box looks once more at what defers it, and at being the boot that was judged, in the same shell.
const ASK_SH: &str = r#"
[ -z "$H" ] || exit 4
[ "$(cat /proc/sys/kernel/random/boot_id)" = "$WANT" ] || exit 5
"${C[@]}" </dev/null >/dev/null 2>&1 || exit 3
printf 'ASKED\n'
"#;

const BOOT_SH: &str = "cat /proc/sys/kernel/random/boot_id\n";

/// Every listener with the unit and the program behind it, each transient unit, and each mount a restart empties.
const INVENTORY_SH: &str = r#"
set -u
S=
sudo -n true >/dev/null 2>&1 && S="sudo -n"
printf 'SUDO %s\n' "${S:+1}"
O=$($S ss -ltnupH 2>/dev/null) || exit 5
printf '%s\n' "$O" | sed -n 's/^./SS &/p'
for P in $(printf '%s\n' "$O" | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -un); do
  C=$($S cat "/proc/$P/cgroup" 2>/dev/null | sed -n 's/^0:://p' | head -n 1)
  printf 'CG %s %s\n' "$P" "${C:--}"
  E=$($S readlink "/proc/$P/exe" 2>/dev/null) && printf 'EXE %s %s\n' "$P" "$E"
  $S cat "/proc/$P/cmdline" 2>/dev/null | tr '\0' '\n' | head -n 2 | sed -n "s|^/|ARG $P /|p"
done
$S find /run/systemd/transient -mindepth 1 -maxdepth 1 ! -name '*.d' -printf 'TRANSIENT system %f\n' 2>/dev/null
$S find /run/user -mindepth 4 -maxdepth 4 -path '/run/user/*/systemd/transient/*' ! -name '*.d' -printf 'TRANSIENT %p\n' 2>/dev/null
$S find /run/systemd/system -mindepth 1 -maxdepth 1 -type f -printf 'RUNTIME system %f\n' 2>/dev/null
$S find /run/user -mindepth 4 -maxdepth 4 -path '/run/user/*/systemd/user/*' -type f -printf 'RUNTIME %p\n' 2>/dev/null
awk '$3 == "tmpfs" || $3 == "ramfs" { print "VOLATILE " $2 }' /proc/mounts
printf 'END\n'
"#;

/// One script of this module: what it reads, or `Ask`, the one that restarts the box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script { Needs, Listeners, Boot, Ask }

impl Script {
    pub fn text(self) -> String {
        match self {
            Script::Needs => format!("{DEFER_SH}{NEEDS_SH}"),
            Script::Ask => format!("{DEFER_SH}{ASK_SH}"),
            Script::Listeners => INVENTORY_SH.to_owned(),
            Script::Boot => BOOT_SH.to_owned(),
        }
    }
}

/// How the rounds reach a box and a person.
pub trait RebootTransport: Send + Sync {
    /// `script` on `host`: its exit code and stdout, or why no answer came.
    fn run(&self, host: &str, script: Script, args: &[String]) -> Result<(i32, String), String>;
    /// What `argv` (node.reboot_seats_argv) prints about the seats of one box, or why it did not answer.
    fn seats(&self, argv: &[String]) -> Result<String, String>;
    /// One line to the provider `argv`, on its stdin.
    fn tell(&self, argv: &[String], line: &str) -> Result<(), String>;
}

pub struct RunnerTransport { pub runner: Arc<NodeRunner> }

impl RebootTransport for RunnerTransport {
    fn run(&self, host: &str, script: Script, args: &[String]) -> Result<(i32, String), String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let opts = SshCallOpts { timeout: Some(Duration::from_secs(SSH_S)), ..SshCallOpts::default() };
        self.runner.ssh(host, &script.text(), &args, opts).map(|o| (o.rc, o.stdout)).map_err(|e| e.message)
    }
    fn seats(&self, argv: &[String]) -> Result<String, String> {
        let (program, rest) = argv.split_first().ok_or("not configured")?;
        let mut cmd = std::process::Command::new(program);
        cmd.args(rest);
        let out = fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(SSH_S), 65_536).map_err(|e| e.to_string())?;
        if out.ok() { Ok(out.out_text()) } else { Err(format!("{:?}: {}", out.status, out.err_text().trim().chars().take(160).collect::<String>())) }
    }
    fn tell(&self, argv: &[String], line: &str) -> Result<(), String> { crate::engine::provider(argv, line, Duration::from_secs(PAGE_S)) }
}

type Span = (u32, u32);

/// The restart settings, read at each round. A malformed one is an error: nothing restarts on a guess.
struct Policy {
    /// The boxes that may restart, each with the day it was last power-cycled from afar and came back.
    boxes: BTreeMap<String, String>, unproven: BTreeSet<String>, seats: Vec<String>, reported: BTreeSet<String>, only_reported: BTreeSet<String>, windows: Vec<(Option<String>, Span)>, zone: Zone, tz: String, drain_max_s: i64,
    back_wait_s: i64, back_waits: BTreeMap<String, i64>, paths: Vec<String>, procs: Vec<String>, modules: Vec<String>, command: Vec<String>,
    page: Vec<String>, intent: Vec<String>, check_s: i64, retry_s: i64, check_repo: String, own_host: String,
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.split_once(':').filter(|(h, m)| h.len() == 2 && m.len() == 2)?;
    let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn is_day(text: &str) -> bool { text.len() == 10 && fleetd_infra::time::parse_date(text).is_some() }

/// `[BOX=]HH:MM-HH:MM`.
fn parse_window(word: &str) -> Option<(Option<String>, Span)> {
    let (host, span) = word.split_once('=').map_or((None, word), |(h, s)| (Some(h.to_owned()), s));
    let (a, b) = span.split_once('-')?;
    (host.as_deref() != Some("")).then_some((host, (parse_hhmm(a)?, parse_hhmm(b)?)))
}

/// Whether the wall clock's `minute` of the day is in one of `spans`; one whose end is not after its start crosses midnight.
fn in_spans(spans: &[Span], minute: u32) -> bool {
    spans.iter().any(|&(a, b)| if a < b { a <= minute && minute < b } else { minute >= a || minute < b })
}

impl Policy {
    fn read(snap: &StoreSnapshot, config: &FabConfig) -> Result<Self, String> {
        let get = |key: &str| snap.settings.get(key).or_else(|| config.extra.get(key));
        let words = |key: &str, default: &[&str]| -> Result<Vec<String>, String> {
            let Some(v) = get(key) else { return Ok(default.iter().map(|w| (*w).to_owned()).collect()) };
            v.as_array().and_then(|a| a.iter().map(|w| w.as_str().filter(|w| !w.is_empty()).map(str::to_owned)).collect())
                .ok_or_else(|| format!("{key} must be a list of words"))
        };
        let secs = |key: &str, default: i64| -> Result<i64, String> {
            get(key).map_or(Ok(default), |v| v.as_i64().filter(|n| *n >= 1).ok_or_else(|| format!("{key} must be a whole number of seconds")))
        };
        let text = |key: &str, default: &str| -> Result<String, String> {
            get(key).map_or(Ok(default.to_owned()), |v| v.as_str().map(str::to_owned).ok_or_else(|| format!("{key} must be text")))
        };
        let windows = words("node.reboot_windows", &[])?.iter()
            .map(|w| parse_window(w).ok_or_else(|| format!("node.reboot_windows: {w} is not [BOX=]HH:MM-HH:MM"))).collect::<Result<_, _>>()?;
        let back_waits = words("node.reboot_back_waits", &[])?.iter()
            .map(|w| w.split_once('=').and_then(|(h, s)| Some((h.to_owned(), s.parse().ok().filter(|n| *n >= 10)?)))
                .ok_or_else(|| format!("node.reboot_back_waits: {w} is not BOX=SECONDS"))).collect::<Result<_, _>>()?;
        let tz = text("node.reboot_window_tz", "UTC")?;
        let zone = if tz == "UTC" { Zone::utc() } else { Zone::load(Path::new("/usr/share/zoneinfo"), &tz).map_err(|e| format!("node.reboot_window_tz: {e}"))? };
        let only_reported: BTreeSet<String> = words("node.reboot_report", &[])?.into_iter().collect();
        let reported = only_reported.iter().cloned().chain(words("node.reboot_auto", &[])?).collect();
        let (mut boxes, mut unproven) = (BTreeMap::new(), BTreeSet::new());
        for word in words("node.reboot_boxes", &[])? {
            let Some((host, day)) = word.split_once('=') else { unproven.insert(word); continue };
            if !is_day(day) { return Err(format!("node.reboot_boxes: {word} is not BOX=YYYY-MM-DD, the day it last came back from a power cycle from afar")); }
            boxes.insert(host.to_owned(), day.to_owned());
        }
        let command = words("node.reboot_command", &["sudo", "-n", "systemd-run", "--quiet", "--on-active=5", "/usr/bin/systemctl", "reboot"])?;
        if command.is_empty() { return Err("node.reboot_command is empty".to_owned()); }
        Ok(Self {
            boxes, unproven, seats: words("node.reboot_seats_argv", &[])?, reported, only_reported, windows, zone, tz, back_waits, command,
            drain_max_s: secs("node.reboot_drain_max_s", 3600)?, back_wait_s: secs("node.reboot_back_wait_s", 900)?,
            paths: words("node.reboot_defer_paths", &["/run/fab-reboot-hold", "~/.fab-reboot-hold"])?, procs: words("node.reboot_defer_procs", &[])?,
            modules: words("node.reboot_modules", &["nvidia", "xe", "i915", "amdgpu"])?,
            page: words("node.reboot_page_argv", &[])?, intent: words("node.reboot_intent_argv", &[])?,
            check_s: secs("node.reboot_check_s", 900)?, retry_s: secs("node.reboot_retry_s", 1800)?,
            check_repo: text("node.reboot_check_repo", "")?, own_host: text("node.scheduler_host", "")?,
        })
    }

    /// `auto`: may restart by itself. A box named to report only stays that, whatever else names it.
    fn mode(&self, host: &str) -> &'static str {
        if self.boxes.contains_key(host) && !self.only_reported.contains(host) { "auto" }
        else if self.reported.contains(host) || self.unproven.contains(host) { "report" } else { "off" }
    }

    fn listed(&self) -> BTreeSet<String> { self.boxes.keys().chain(&self.unproven).chain(&self.reported).cloned().collect() }

    /// Why the settings alone keep `host` from ever restarting.
    fn not_named(&self, host: &str) -> Option<String> {
        if self.mode(host) == "auto" { return None; }
        Some(if self.unproven.contains(host) { "its remote power is not proven (node.reboot_boxes takes BOX=YYYY-MM-DD, the day it last came back from a power cycle from afar)" }
            else { "report only (node.reboot_boxes does not name it)" }.to_owned())
    }

    /// Why `host` may not begin at `epoch` by its window. One is required: with none set, no time is a quiet time.
    fn window_refusal(&self, host: &str, epoch: i64) -> Option<String> {
        let of = |who: Option<&str>| self.windows.iter().filter(|(h, _)| h.as_deref() == who).map(|(_, s)| *s).collect::<Vec<Span>>();
        let mut spans = of(Some(host));
        if spans.is_empty() { spans = of(None); }
        if spans.is_empty() { return Some("it has no window (node.reboot_windows)".to_owned()); }
        let minute = epoch.saturating_add(self.zone.offset_at(epoch)).rem_euclid(86_400) / 60;
        let said = || spans.iter().map(|(a, b)| format!("{:02}:{:02}-{:02}:{:02}", a / 60, a % 60, b / 60, b % 60)).collect::<Vec<_>>().join(", ");
        (!in_spans(&spans, minute as u32)).then(|| format!("outside its window ({} {})", said(), self.zone.abbr_at(epoch)))
    }

    /// A pattern in the script's own arguments must not match the shell that carries it: `game` goes as `[g]ame`.
    fn defer_args(&self) -> Vec<String> {
        let bracket = |p: &String| p.chars().next().filter(char::is_ascii_alphanumeric).map_or_else(|| p.clone(), |c| format!("[{c}]{}", &p[1..]));
        flagged("--path", self.paths.iter().cloned()).chain(flagged("--proc", self.procs.iter().map(bracket))).collect()
    }
    fn needs_args(&self) -> Vec<String> { self.defer_args().into_iter().chain(flagged("--mod", self.modules.iter().cloned())).collect() }
    fn at(&self, epoch: i64) -> String { format!("{} {}", self.zone.day_clock(epoch, self.zone.date_at(now_s())), self.zone.abbr_at(epoch)) }
}

fn flagged(flag: &'static str, words: impl Iterator<Item = String>) -> impl Iterator<Item = String> { words.flat_map(move |w| [flag.to_owned(), w]) }

fn now_s() -> i64 { i64::try_from(now_ms() / 1000).unwrap_or(0) }
fn ms(epoch: i64) -> u64 { u64::try_from(epoch).unwrap_or(0).saturating_mul(1000) }

/// What one look at a box said.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading { pub boot: String, pub kernel: String, pub needs: Vec<String>, pub notes: Vec<String>, pub defers: Vec<String> }

#[derive(Default)]
struct MenuEntry { names: Vec<String>, sub: Vec<MenuEntry>, kernel: Option<String>, initrd: Option<String> }

fn quoted(text: &str) -> Option<&str> {
    let start = text.find(['"', '\''])?;
    let rest = &text[start + 1..];
    Some(&rest[..rest.find(text[start..].chars().next()?)?])
}

/// The entries up to the closing brace of the menu they are in. The whole file has none: at its `top` a brace closes a function.
fn parse_menu(lines: &mut std::slice::Iter<'_, &str>, top: bool) -> Vec<MenuEntry> {
    let mut out: Vec<MenuEntry> = Vec::new();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line == "}" { if top { continue; } return out; }
        if line.starts_with("menuentry ") || line.starts_with("submenu ") {
            let id = line.split_once("$menuentry_id_option").and_then(|(_, r)| quoted(r));
            let names = quoted(line).into_iter().chain(id).map(str::to_owned).collect();
            // An entry's own linux and initrd lines come back as one nameless child.
            let mut sub = parse_menu(lines, false);
            let own = sub.iter().position(|e| e.names.is_empty()).map(|i| sub.remove(i)).unwrap_or_default();
            out.push(MenuEntry { names, sub, ..own });
            continue;
        }
        let file = |skip: usize| line.split_whitespace().nth(skip).and_then(|p| p.rsplit('/').next()).map(str::to_owned);
        let slot = |out: &mut Vec<MenuEntry>| match out.iter().position(|e| e.names.is_empty()) { Some(i) => i, None => { out.push(MenuEntry::default()); out.len() - 1 } };
        if line.starts_with("linux") { let i = slot(&mut out); out[i].kernel = file(1); }
        else if line.starts_with("initrd") { let i = slot(&mut out); out[i].initrd = line.split_whitespace().last().and_then(|p| p.rsplit('/').next()).map(str::to_owned); }
    }
    out
}

/// The kernel the box's next boot starts, read as GRUB reads its menu: the default entry by index, title or id, `A>B` inside
/// a submenu, with its image files. An entry whose files are not there is an error: that boot would not come back.
fn next_kernel(menu: &[&str], env: &BTreeMap<&str, &str>, images: &BTreeMap<&str, i64>) -> Result<(String, Vec<String>), String> {
    if let Some(e) = env.get("next_entry").filter(|e| !e.is_empty()) { return Err(format!("its next boot is a one-time entry ({e})")); }
    let mut chosen = String::new();
    for word in menu.iter().filter_map(|l| l.trim().strip_prefix("set default=")).map(|w| w.trim_matches('"')).filter(|w| *w != "${next_entry}") {
        chosen = if word == "${saved_entry}" { env.get("saved_entry").filter(|e| !e.is_empty()).unwrap_or(&"0").to_string() } else { word.to_owned() };
    }
    let entries = parse_menu(&mut menu.iter(), true);
    let named: Vec<&MenuEntry> = entries.iter().filter(|e| !e.names.is_empty()).collect();
    let (mut level, mut found) = (named, None);
    for part in chosen.split('>') {
        let hit = level.iter().enumerate().find(|(i, e)| part == i.to_string() || e.names.iter().any(|n| n == part)).map(|(_, e)| *e);
        level = hit.map(|e| e.sub.iter().filter(|e| !e.names.is_empty()).collect()).unwrap_or_default();
        found = hit;
    }
    let entry = found.ok_or_else(|| format!("its boot menu has no entry {chosen}"))?;
    let kernel = entry.kernel.as_deref().ok_or_else(|| format!("its boot menu's entry {chosen} names no kernel"))?;
    let files: Vec<String> = [Some(kernel), entry.initrd.as_deref()].into_iter().flatten().map(str::to_owned).collect();
    for file in &files {
        if !images.contains_key(file.as_str()) { return Err(format!("its next boot starts {file}, which is not in /boot")); }
    }
    kernel.strip_prefix("vmlinuz-").map(|k| (k.to_owned(), files)).ok_or_else(|| format!("its next boot starts {kernel}, no kernel of this system"))
}

fn is_kernel_package(name: &str) -> bool {
    name.strip_prefix("linux-").and_then(|r| r.split('-').next())
        .is_some_and(|w| matches!(w, "image" | "modules" | "headers" | "generic" | "signed" | "hwe" | "virtual" | "kernel" | "objects" | "tools" | "base"))
}

/// The answer to `Script::Needs`, or what in it could not be read.
pub fn parse_reading(text: &str) -> Result<Reading, String> {
    let (mut r, mut flag, mut modules, mut menu, mut env, mut images) = (Reading::default(), None, Vec::new(), Vec::new(), BTreeMap::new(), BTreeMap::new());
    let (mut no_menu, mut ended, mut unread, mut up_since) = (false, false, Vec::new(), None);
    for line in text.lines() {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "BOOT" => r.boot = rest.trim().to_owned(),
            "KERNEL" => r.kernel = rest.trim().to_owned(),
            "FLAG" => flag = Some(rest.split_whitespace().collect::<Vec<_>>()),
            "ENV" => env.extend(rest.split_once('=').map(|(k, v)| (k.trim(), v.trim()))),
            "MENU" => menu.push(rest),
            "UPSINCE" => up_since = rest.trim().parse::<i64>().ok(),
            "IMAGE" => images.extend(rest.trim().split_once(' ').and_then(|(at, name)| Some((name, at.parse::<i64>().ok()?)))),
            "NOMENU" => no_menu = true,
            "MODULE" => modules.push(rest.trim()),
            "DEFER" => r.defers.push(rest.trim().to_owned()),
            "UNREAD" => unread.push(rest.trim()),
            "END" => ended = true,
            _ => {}
        }
    }
    if !ended || r.boot.is_empty() || r.kernel.is_empty() { return Err("its answer was cut short".to_owned()); }
    let up_since = up_since.ok_or("its boot time was not read")?;
    if !unread.is_empty() { return Err(format!("it could not read {}", unread.join(", "))); }
    let next = if no_menu { None } else { Some(next_kernel(&menu, &env, &images)?) };
    // What it boots next must have booted here before: the kernel that runs, from files no older boot could have missed.
    match &next {
        None => r.defers.push("what its next boot starts cannot be read (no boot menu)".to_owned()),
        Some((k, _)) if *k != r.kernel => r.defers.push(format!("its next boot starts {k}, never booted here: a person restarts it")),
        Some((_, files)) => r.defers.extend(files.iter().find(|f| images.get(f.as_str()).is_none_or(|at| *at > up_since))
            .map(|f| format!("its next boot starts {f}, rewritten since it came up and never booted: a person restarts it"))),
    }
    let next = next.map(|(k, _)| k);
    let changes = next.as_deref().is_some_and(|k| k != r.kernel);
    if let Some(pkgs) = flag {
        let words = if pkgs.is_empty() { "an update asks for a restart".to_owned() } else { format!("an update asks for a restart ({})", pkgs.join(" ")) };
        if !pkgs.is_empty() && pkgs.iter().all(|p| is_kernel_package(p)) && !changes {
            // A restart cannot take that kernel, so it would ask for the next one at once.
            r.notes.push(format!("{words}, but its next boot starts {}", next.as_deref().unwrap_or("a kernel it does not choose itself")));
        } else { r.needs.push(words); }
    }
    if let Some(k) = next.filter(|_| changes) { r.needs.push(format!("kernel {} runs, its next boot starts {k}", r.kernel)); }
    r.needs.extend(modules.iter().map(|m| format!("card driver {m} was rebuilt")));
    Ok(r)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase { #[default] Idle, Draining, Asked, Proving }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manual { pub at: i64, pub by: String, pub reason: String }

/// One box's record, `<state root>/reboot/<box>.json`: a file of its own, so it is on disk before the ask whatever the store
/// does, and the fabd that starts after a switch reads it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Row {
    pub phase: Phase, pub gen: String, pub since: i64, pub asked_at: i64, pub old_boot: String, pub back_at: i64,
    /// The proof job, and when it was asked.
    pub proof: String, pub proof_at: i64,
    /// Why the restart under way stands still, once a person was told.
    pub stuck: Option<String>,
    pub need: Vec<String>, pub notes: Vec<String>, pub defer: Vec<String>, pub kernel: String, pub boot: String, pub read_at: i64, pub error: Option<String>,
    /// The needs the last restart was for: one of them still there afterwards asks for no second.
    pub tried: Vec<String>,
    pub manual: Option<Manual>, pub retry_after: i64, pub last: Option<String>, pub last_at: i64,
    pub ack_drop: Vec<String>, pub refused: Vec<String>, pub inventory: Option<Value>, pub after_due: i64, pub missing: Vec<String>,
    /// Pages not yet delivered.
    pub pages: Vec<String>, pub page_at: i64,
}

impl Row {
    fn new_needs(&self) -> Vec<String> {
        self.need.iter().filter(|n| !self.tried.contains(n)).cloned()
            .chain(self.manual.as_ref().map(|m| format!("asked by {} ({})", m.by, m.reason))).collect()
    }
    fn close(&mut self, epoch: i64, last: String, retry_after: i64) {
        (self.phase, self.gen, self.stuck, self.proof) = (Phase::Idle, String::new(), None, String::new());
        (self.last, self.last_at, self.retry_after) = (Some(last), epoch, retry_after);
    }
}

type Store = Arc<Mutex<Box<dyn FabStore>>>;
type Rows = Result<BTreeMap<String, Row>, String>;

pub struct NodeReboot {
    config: FabConfig, store: Store, engine: Arc<JobEngine>, transport: Arc<dyn RebootTransport>, dir: PathBuf,
    /// This box's own boot id: the box that answers with it is the one fabd runs on.
    own_boot: Option<String>,
    /// Every box's record as it is on disk. One that cannot be read stops them all: it may be of a restart under way.
    rows: Mutex<Rows>,
    turn: Mutex<()>, stopped: AtomicBool,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for NodeReboot {
    fn drop(&mut self) { self.stop(); }
}

fn load(dir: &Path) -> Rows {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut rows = BTreeMap::new();
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let Some(host) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".json")) else { continue };
        let row = read_regular(&path).map_err(|e| e.to_string()).and_then(|raw| serde_json::from_slice(&raw).map_err(|e| e.to_string()));
        rows.insert(host.to_owned(), row.map_err(|e| format!("{}: {e}", path.display()))?);
    }
    Ok(rows)
}

fn plain_name(host: &str) -> bool {
    !host.is_empty() && !host.starts_with('.') && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

impl NodeReboot {
    pub fn new(config: &FabConfig, store: Store, engine: Arc<JobEngine>, transport: Arc<dyn RebootTransport>, own_boot: Option<String>) -> Self {
        let dir = config.data_dir.join("reboot");
        let rows = Mutex::new(load(&dir));
        Self { config: config.clone(), store, engine, transport, dir, own_boot, rows, turn: Mutex::new(()), stopped: AtomicBool::new(false), wake: Arc::new((Mutex::new(false), Condvar::new())) }
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut stopped) = self.wake.0.lock() {
            *stopped = true;
            self.wake.1.notify_all();
        }
    }

    pub fn spawn(this: &Arc<Self>) -> std::io::Result<std::thread::JoinHandle<()>> {
        let weak = Arc::downgrade(this);
        let wake = Arc::clone(&this.wake);
        std::thread::Builder::new().name("fabd-reboot".to_owned()).spawn(move || loop {
            let Ok(guard) = wake.0.lock() else { return };
            let Ok((stopped, _)) = wake.1.wait_timeout_while(guard, Duration::from_secs(ROUND_S), |s| !*s) else { return };
            if *stopped { return; }
            drop(stopped);
            let Some(owner) = weak.upgrade() else { return };
            if owner.stopped.load(Ordering::SeqCst) { return; }
            owner.round(now_s());
        })
    }

    fn store(&self) -> Result<MutexGuard<'_, Box<dyn FabStore>>, String> { self.store.lock().map_err(|_| "store lock poisoned".to_owned()) }
    fn rows(&self) -> Rows { self.rows.lock().map_err(|_| "reboot records lock poisoned".to_owned())?.clone() }
    fn row(&self, host: &str) -> Row { self.rows().ok().and_then(|mut r| r.remove(host)).unwrap_or_default() }

    /// Change `host`'s record, on disk first: what is not written did not happen.
    // writes: fleet's own
    fn update(&self, host: &str, change: impl FnOnce(&mut Row)) -> Result<Row, String> {
        let mut guard = self.rows.lock().map_err(|_| "reboot records lock poisoned".to_owned())?;
        let rows = guard.as_mut().map_err(|e| e.clone())?;
        let old = rows.get(host).cloned().unwrap_or_default();
        let mut row = old.clone();
        change(&mut row);
        if row != old {
            let path = self.dir.join(format!("{host}.json"));
            let bytes = serde_json::to_vec_pretty(&row).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
            replace_atomic(&path, &bytes, ReplaceOptions { mode: self.config.state_file_mode }).map_err(|e| format!("{}: {e}", path.display()))?;
            rows.insert(host.to_owned(), row.clone());
        }
        Ok(row)
    }

    /// fabd's log, and the site's intent log when it has one.
    fn say(&self, policy: &Policy, line: &str) {
        eprintln!("fabd: reboot: {line}");
        if policy.intent.is_empty() { return; }
        if let Err(e) = self.transport.tell(&policy.intent, &format!("{} fabd node-reboot: {line}", fleetd_infra::time::epoch_ts(now_s()))) {
            eprintln!("fabd: reboot: intent row undelivered: {e}");
        }
    }

    fn send_pages(&self, policy: &Policy, epoch: i64) {
        for (host, row) in self.rows().unwrap_or_default() {
            if row.pages.is_empty() || epoch < row.page_at { continue; }
            let mut sent = 0;
            for page in &row.pages {
                eprintln!("fabd: reboot: PAGE {page}");
                match if policy.page.is_empty() { Ok(()) } else { self.transport.tell(&policy.page, &format!("[ACT] fab maint reboot: {page}")) } {
                    Ok(()) => sent += 1,
                    Err(e) => { eprintln!("fabd: reboot: page undelivered: {e}"); break; }
                }
            }
            let _ = self.update(&host, |r| { r.pages.drain(..sent.min(r.pages.len())); r.page_at = if r.pages.is_empty() { 0 } else { epoch + PAGE_RETRY_S }; });
        }
    }

    /// One round at `epoch`: the restart under way one step on, else a look at each listed box and at most one restart begun.
    pub fn round(&self, epoch: i64) {
        let Ok(_turn) = self.turn.lock() else { return };
        let read = self.store().and_then(|g| Policy::read(g.snapshot(), &self.config).map(|p| (p, g.snapshot().nodes.keys().cloned().collect::<BTreeSet<String>>())));
        let (policy, nodes) = match read { Ok(read) => read, Err(e) => { eprintln!("fabd: reboot: nothing restarts: {e}"); return; } };
        let rows = match self.rows() {
            Ok(rows) => rows,
            Err(e) => { if !policy.boxes.is_empty() { eprintln!("fabd: reboot: nothing restarts, a record is unreadable: {e}"); } return; }
        };
        for host in rows.keys().filter(|h| !nodes.contains(*h)) { self.forget(host); }
        self.send_pages(&policy, epoch);
        let mut under_way = false;
        for (host, row) in rows.iter().filter(|(h, r)| nodes.contains(*h) && r.phase != Phase::Idle) {
            under_way = true;
            let done = match row.phase {
                Phase::Idle => Ok(()),
                Phase::Draining => self.drain_step(&policy, host, row, epoch),
                Phase::Asked => self.asked_step(&policy, host, row, epoch),
                Phase::Proving => self.proving_step(&policy, host, row, epoch),
            };
            if let Err(e) = done { eprintln!("fabd: reboot: {host}: {e}"); }
        }
        for host in policy.listed().into_iter().filter(|h| nodes.contains(h) && plain_name(h)) {
            if self.stopped.load(Ordering::SeqCst) { return; }
            let row = self.row(&host);
            if row.phase != Phase::Idle { continue; }
            if row.after_due > 0 && epoch >= row.after_due { self.after_step(&policy, &host, &row, epoch); }
            if epoch - row.read_at >= policy.check_s { self.look(&policy, &host, epoch); }
            if under_way || policy.mode(&host) != "auto" || !self.waits_for(&policy, &host, epoch).is_empty() { continue; }
            if self.row(&host).new_needs().is_empty() { continue; }
            if epoch - self.row(&host).read_at > FRESH_S && self.look(&policy, &host, epoch).is_none() { continue; }
            match self.begin(&policy, &host, epoch) {
                Ok(begun) => under_way |= begun,
                Err(e) => { under_way = true; eprintln!("fabd: reboot: {host}: {e}"); }
            }
        }
        self.send_pages(&policy, epoch);
    }

    // writes: fleet's own
    fn forget(&self, host: &str) {
        let Ok(mut guard) = self.rows.lock() else { return };
        if let Ok(rows) = guard.as_mut() { rows.remove(host); }
        let _ = std::fs::remove_file(self.dir.join(format!("{host}.json")));
    }

    /// Read `host` now. None: it could not be read, and its record says why.
    fn look(&self, policy: &Policy, host: &str, epoch: i64) -> Option<Reading> {
        let got = match self.transport.run(host, Script::Needs, &policy.needs_args()) {
            Ok((0, text)) => parse_reading(&text),
            Ok((rc, _)) => Err(format!("its look ended with exit {rc}")),
            Err(e) => Err(e),
        };
        let got = got.map(|mut r| { r.defers.extend(self.seats_on(policy, host)); r });
        let kept = self.update(host, |r| {
            r.read_at = epoch;
            match &got {
                Err(e) => r.error = Some(e.clone()),
                Ok(g) => {
                    r.error = None;
                    (r.boot, r.kernel, r.need, r.notes, r.defer) = (g.boot.clone(), g.kernel.clone(), g.needs.clone(), g.notes.clone(), g.defers.clone());
                    // Once a need has gone, the same words later are a new one; and a box still in its old boot tried nothing.
                    r.tried.retain(|t| g.boot != r.old_boot && g.needs.contains(t));
                }
            }
        });
        if let Err(e) = kept { eprintln!("fabd: reboot: {host}: {e}"); return None; }
        got.ok()
    }

    /// The seats that run on `host` or are served from it, or why that is not known: a restart would end their turns.
    fn seats_on(&self, policy: &Policy, host: &str) -> Vec<String> {
        if policy.seats.is_empty() { return vec!["nothing says whether a seat needs it (node.reboot_seats_argv)".to_owned()]; }
        let argv: Vec<String> = policy.seats.iter().map(|w| w.replace("{node}", host)).collect();
        match self.transport.seats(&argv) {
            Err(e) => vec![format!("its seats were not read: {e}")],
            Ok(text) if text.lines().any(|l| l.trim() == format!("no live seat runs on {host} or is served from it")) => Vec::new(),
            Ok(text) => {
                let named: Vec<&str> = text.lines().filter(|l| l.starts_with("  ")).filter_map(|l| l.split_whitespace().next()).take(4).collect();
                vec![if named.is_empty() { "its seats were not read: no answer about them".to_owned() } else { format!("seats need it: {}", named.join(", ")) }]
            }
        }
    }

    fn own_box(&self, policy: &Policy, host: &str, row: &Row) -> Option<String> {
        if host == "local" || host == policy.own_host { return Some("fabd runs on it: never by itself".to_owned()); }
        match &self.own_boot {
            None => Some("fabd cannot tell its own box (no boot id)".to_owned()),
            Some(own) if *own == row.boot => Some("fabd runs on it: never by itself".to_owned()),
            Some(_) => None,
        }
    }

    /// Every reason `host` does not begin a restart at `epoch`.
    fn waits_for(&self, policy: &Policy, host: &str, epoch: i64) -> Vec<String> {
        let mut why = Vec::new();
        let row = self.row(host);
        why.extend(self.own_box(policy, host, &row));
        why.extend(policy.not_named(host));
        why.extend(row.error.as_ref().map(|e| format!("not read: {e}")));
        why.extend(row.defer.iter().cloned());
        why.extend(policy.window_refusal(host, epoch));
        if epoch < row.retry_after { why.push(format!("tries again after {}", policy.at(row.retry_after))); }
        match self.rows() {
            Err(e) => why.push(format!("a restart record is unreadable: {e}")),
            Ok(rows) => why.extend(rows.iter().filter(|(h, r)| *h != host && r.phase != Phase::Idle).map(|(h, _)| format!("{h} is restarting: one box at a time"))),
        }
        match self.store() {
            Err(e) => why.push(e),
            Ok(guard) => why.extend(self.taken(guard.snapshot(), policy, host, "", ms(epoch))),
        }
        why
    }

    /// What in fabd's own books keeps `host` as it is, a hold of generation `gen` aside.
    fn taken(&self, snap: &StoreSnapshot, policy: &Policy, host: &str, gen: &str, now: u64) -> Vec<String> {
        let mut why = Vec::new();
        match snap.nodes.get(host) {
            None => why.push("fabd has no such node".to_owned()),
            Some(n) => if gen.is_empty() && (matches!(n.status, NodeStatus::Down | NodeStatus::Sleeping) || n.extra.get("up") == Some(&json!(false))) {
                why.push("it is down or asleep".to_owned());
            },
        }
        let under = snap.under_holds.get(host).into_iter().flatten().filter(|h| node_drain::live(h, now));
        let mut holds: Vec<String> = holds_on(snap, host, now).chain(under).filter(|h| gen.is_empty() || gen_of(h) != Some(gen))
            .map(|h| format!("held by {} ({})", h.holder, crate::node_lifecycle::display_maint_reason(&h.reason))).collect();
        holds.dedup();
        why.extend(holds);
        why.extend(snap.bookings.live_on(host, now).chain(snap.displaced_bookings.live_on(host, now)).map(|b| format!("booked by {}", b.owner)));
        if self.proof_params(snap, policy, host, "").is_none() { why.push("no repository for the job that proves it (node.reboot_check_repo)".to_owned()); }
        why
    }

    /// The job that proves `host` back, as the return canary of `gen`.
    fn proof_params(&self, snap: &StoreSnapshot, policy: &Policy, host: &str, gen: &str) -> Option<Value> {
        let (project, repo) = policy.check_repo.split_once('/')?;
        let set = |key| node_drain::setting(snap, &self.config, key);
        let params = crate::server::RpcDispatcher::canonical_scope_in(snap, json!({
            "project": project, "repo": repo, "argv": set("node.return_canary_command"), "drain_canary": gen,
            "min_cores": set("node.return_canary_cores"), "max_cores": set("node.return_canary_cores"),
            "placement": { "host": host, "strict": "proves the node after its restart", "executor": snap.nodes.get(host)?.executor },
        }));
        snap.repos.contains_key(&format!("{}/{}", params["project"].as_str()?, params["repo"].as_str()?)).then_some(params)
    }

    /// The principal fabd's own hold and job stand under: the store keeps neither without one.
    fn principal(snap: &StoreSnapshot) -> Option<String> { snap.principals.values().find(|p| p.active && p.domain_admin).map(|p| p.name.clone()) }

    /// Hold `host` so its running jobs are its last, if nothing stands in the way now.
    fn begin(&self, policy: &Policy, host: &str, epoch: i64) -> Result<bool, String> {
        if !self.waits_for(policy, host, epoch).is_empty() { return Ok(false); }
        let need = self.row(host).new_needs();
        if need.is_empty() { return Ok(false); }
        let mut guard = self.store()?;
        let now = ms(epoch);
        if !self.taken(guard.snapshot(), policy, host, "", now).is_empty() { return Ok(false); }
        let by = Self::principal(guard.snapshot()).ok_or("no active admin to hold it as")?;
        let mut hold = node_drain::drain_hold(guard.snapshot(), &self.config, host, &by, &format!("planned restart: {}", need.join("; ")), false, false, now)
            .map_err(|e| e.message)?;
        // It ends by itself soon after the drain's limit, so a fabd that never comes back leaves no box held.
        node_drain::set_end(&mut hold, HOLD_KIND, Some(ms(epoch + policy.drain_max_s + 900)));
        let gen = gen_of(&hold).unwrap_or_default().to_owned();
        let left = running_jobs(guard.snapshot(), host).count();
        self.update(host, |r| { (r.phase, r.gen, r.since, r.stuck) = (Phase::Draining, gen.clone(), epoch, None); })?;
        node_drain::stand(guard.snapshot_mut(), &self.config, hold, |_| false, now);
        if let Err(e) = guard.commit() {
            node_drain::end(guard.snapshot_mut(), host, |h| gen_of(h) == Some(&gen), now);
            self.update(host, |r| r.close(epoch, "its hold was not recorded".to_owned(), epoch + policy.retry_s))?;
            return Err(e.message);
        }
        drop(guard);
        self.say(policy, &format!("{host}: held to restart ({}); {left} job(s) to finish, at most {} min", need.join("; "), policy.drain_max_s / 60));
        Ok(true)
    }

    /// End the hold of `row`'s generation; whether it still stood.
    fn end_hold(&self, host: &str, gen: &str, epoch: i64) -> Result<bool, String> {
        let mut guard = self.store()?;
        let was = node_drain::end(guard.snapshot_mut(), host, |h| gen_of(h) == Some(gen), ms(epoch)).is_some();
        guard.commit().map_err(|e| e.message)?;
        drop(guard);
        self.engine.ring_dispatch();
        Ok(was)
    }

    /// Give the box back unrestarted.
    fn lift(&self, policy: &Policy, host: &str, row: &Row, epoch: i64, why: &str, retry_s: i64) -> Result<(), String> {
        self.end_hold(host, &row.gen, epoch)?;
        self.update(host, |r| r.close(epoch, format!("not restarted: {why}"), epoch + retry_s))?;
        self.say(policy, &format!("{host}: hold ended, not restarted: {why}"));
        Ok(())
    }

    /// Whether the hold of this restart still stands; if a person ended it, the restart under way is theirs.
    fn still_held(&self, policy: &Policy, host: &str, row: &Row, epoch: i64) -> Result<bool, String> {
        let snap_has = {
            let guard = self.store()?;
            let snap = guard.snapshot();
            let under = snap.under_holds.get(host).into_iter().flatten();
            let has = snap.node_holds.get(host).into_iter().chain(under).any(|h| gen_of(h) == Some(&row.gen) && node_drain::live(h, ms(epoch)));
            has
        };
        if !snap_has {
            self.update(host, |r| r.close(epoch, "its hold was ended by hand".to_owned(), epoch + NEXT_NIGHT_S))?;
            self.say(policy, &format!("{host}: its hold was ended by hand; fabd leaves this restart"));
        }
        Ok(snap_has)
    }

    fn drain_step(&self, policy: &Policy, host: &str, row: &Row, epoch: i64) -> Result<(), String> {
        if !self.still_held(policy, host, row, epoch)? { return Ok(()); }
        let (taken, left) = { let g = self.store()?; (self.taken(g.snapshot(), policy, host, &row.gen, ms(epoch)), running_jobs(g.snapshot(), host).count()) };
        if policy.mode(host) != "auto" { return self.lift(policy, host, row, epoch, "node.reboot_boxes no longer names it", 0); }
        if let Some(why) = taken.first() { return self.lift(policy, host, row, epoch, why, policy.retry_s); }
        if let Some(why) = policy.window_refusal(host, epoch) { return self.lift(policy, host, row, epoch, &why, 0); }
        let late = epoch - row.since >= policy.drain_max_s;
        if left > 0 {
            return if late { self.lift(policy, host, row, epoch, &format!("{left} job(s) still ran after {} min; none was stopped", policy.drain_max_s / 60), NEXT_NIGHT_S) } else { Ok(()) };
        }
        let Some(seen) = self.look(policy, host, epoch) else {
            return if late { self.lift(policy, host, row, epoch, "it could not be read", policy.retry_s) } else { Ok(()) };
        };
        if let Some(why) = self.own_box(policy, host, &self.row(host)) { return self.lift(policy, host, row, epoch, &why, NEXT_NIGHT_S); }
        if let Some(why) = seen.defers.first() { return self.lift(policy, host, row, epoch, why, policy.retry_s); }
        let need = self.row(host).new_needs();
        if need.is_empty() { return self.lift(policy, host, row, epoch, "it needs none any more", 0); }
        let Some(kept) = self.listeners_kept(policy, host, row, epoch)? else { return Ok(()) };
        self.ask(policy, host, row, epoch, &seen, &need, kept)
    }

    /// What listens on the box now, for the look after the restart. None: the box was given back, since a service there would
    /// not come back, or the list could not be read. A person is told once per set of services.
    fn listeners_kept(&self, policy: &Policy, host: &str, row: &Row, epoch: i64) -> Result<Option<Value>, String> {
        let acks: Vec<String> = row.ack_drop.iter().chain(&self.config.reboot_drop_ok).cloned().collect();
        let inv = match self.transport.run(host, Script::Listeners, &[]) {
            Ok((0, text)) => parse_listener_inventory(&text).ok_or("its answer was cut short".to_owned()),
            Ok((rc, _)) => Err(format!("exit {rc}")),
            Err(e) => Err(e),
        };
        let (units, text) = match &inv {
            Err(e) => (vec!["(not read)".to_owned()], format!("{host}: restart refused: its listener inventory was not read ({e})")),
            Ok(inv) => {
                let lost = if self.config.reboot_refuse_transient_listeners { reboot_refusals(inv, &acks) } else { Vec::new() };
                if lost.is_empty() { return Ok(Some(reboot_inventory_record(inv, ms(epoch) / 1000, &acks))); }
                let units = lost.iter().map(|e| e["unit"].as_str().map_or_else(|| format!("pid of {}", e["process"].as_str().unwrap_or("?")), str::to_owned)).collect();
                (units, reboot_refusal_text(host, &lost))
            }
        };
        self.end_hold(host, &row.gen, epoch)?;
        self.update(host, |r| {
            if r.refused != units { r.pages.push(text.clone()); }
            r.refused = units;
            r.close(epoch, text.clone(), epoch + NEXT_NIGHT_S);
        })?;
        self.say(policy, &text);
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    fn ask(&self, policy: &Policy, host: &str, row: &Row, epoch: i64, seen: &Reading, need: &[String], kept: Value) -> Result<(), String> {
        {
            let mut guard = self.store()?;
            let now = ms(epoch);
            if running_jobs(guard.snapshot(), host).next().is_some() || !self.taken(guard.snapshot(), policy, host, &row.gen, now).is_empty() { return Ok(()); }
            // From here only the proof, or a person, ends the hold.
            let Some(mut hold) = node_drain::end(guard.snapshot_mut(), host, |h| gen_of(h) == Some(&row.gen), now) else { return Ok(()) };
            node_drain::set_end(&mut hold, HOLD_KIND, None);
            node_drain::stand(guard.snapshot_mut(), &self.config, hold, |_| false, now);
            guard.commit().map_err(|e| e.message)?;
            self.update(host, |r| {
                (r.phase, r.asked_at, r.old_boot, r.inventory, r.missing) = (Phase::Asked, epoch, seen.boot.clone(), Some(kept), Vec::new());
                (r.tried, r.refused) = (r.need.clone(), Vec::new());
            })?;
        }
        let args: Vec<String> = policy.defer_args().into_iter().chain(["--boot".to_owned(), seen.boot.clone()])
            .chain(flagged("--cmd", policy.command.iter().cloned())).collect();
        let answer = self.transport.run(host, Script::Ask, &args);
        match &answer {
            // The box itself says nothing was asked.
            Ok((4, text)) => {
                let why = text.lines().find_map(|l| l.strip_prefix("DEFER ").or_else(|| l.strip_prefix("UNREAD "))).unwrap_or("it waits for something").to_owned();
                return self.lift(policy, host, row, epoch, &why, policy.retry_s);
            }
            Ok((5, _)) => return self.lift(policy, host, row, epoch, "it restarted by itself meanwhile", policy.retry_s),
            Ok((3, _)) => self.stand_still(host, "it refused the restart command (node.reboot_command)")?,
            // Asked, or an answer cut off by the restart itself: the boot id decides.
            Ok(_) | Err(_) => {}
        }
        let said = match &answer { Ok((0, _)) => String::new(), Ok((rc, _)) => format!(" (exit {rc})"), Err(e) => format!(" (no answer: {e})") };
        self.say(policy, &format!("{host}: restart asked{said} for {}, {} min after its hold", need.join("; "), (epoch - row.since) / 60));
        Ok(())
    }

    /// The restart under way stands still: tell a person once, keep the hold, let no other box follow.
    fn stand_still(&self, host: &str, why: &str) -> Result<(), String> {
        self.update(host, |r| if r.stuck.is_none() {
            r.stuck = Some(why.to_owned());
            r.pages.push(format!("{host}: {why}. It stays held and no other box restarts. Look at it, then: fab maint reboot {host} cancel"));
        }).map(|_| ())
    }

    fn asked_step(&self, policy: &Policy, host: &str, row: &Row, epoch: i64) -> Result<(), String> {
        if !self.still_held(policy, host, row, epoch)? { return Ok(()); }
        let boot = match self.transport.run(host, Script::Boot, &[]) { Ok((0, text)) => text.trim().to_owned(), _ => String::new() };
        if !boot.is_empty() && boot != row.old_boot {
            self.update(host, |r| {
                (r.phase, r.back_at, r.boot, r.stuck, r.manual) = (Phase::Proving, epoch, boot, None, None);
                r.ack_drop.clear();
                r.after_due = epoch + i64::try_from(self.config.reboot_listeners_back_s).unwrap_or(600);
            })?;
            self.say(policy, &format!("{host}: back after {} s; held until a job has passed on it", epoch - row.asked_at));
            return self.proving_step(policy, host, &self.row(host), epoch);
        }
        let wait = policy.back_waits.get(host).copied().unwrap_or(policy.back_wait_s);
        if epoch - row.asked_at < wait { return Ok(()); }
        let what = if boot.is_empty() { "has not come back" } else { "answers, but never restarted," };
        self.stand_still(host, &format!("it {what} {} min after its restart was asked", wait / 60))
    }

    fn proving_step(&self, policy: &Policy, host: &str, row: &Row, epoch: i64) -> Result<(), String> {
        if !self.still_held(policy, host, row, epoch)? { return Ok(()); }
        let guard = self.store()?;
        let snap = guard.snapshot();
        let wait_s = node_drain::setting(snap, &self.config, "node.return_canary_wait_s").as_i64().unwrap_or(900);
        let late = epoch - row.back_at >= wait_s;
        if row.proof.is_empty() {
            let (params, by) = (self.proof_params(snap, policy, host, &row.gen), Self::principal(snap));
            drop(guard);
            self.engine.unquarantine_node(host);
            let asked = params.zip(by).ok_or("no repository or admin for it (node.reboot_check_repo)".to_owned())
                .and_then(|(p, by)| crate::server::RpcDispatcher::parse_submit_request(&p).and_then(|req| self.engine.submit_job(&by, req)).map_err(|e| e.message));
            return match asked.map(|a| a["job"].as_str().unwrap_or_default().to_owned()) {
                Ok(job) if !job.is_empty() => self.update(host, |r| (r.proof, r.proof_at) = (job, epoch)).map(|_| ()),
                other => if late { self.stand_still(host, &format!("it is back, but the job that proves it was not taken: {}", other.err().unwrap_or_default())) } else { Ok(()) },
            };
        }
        let state = snap.jobs.get(&row.proof).map(|j| j.state);
        let refused = node_drain::refuse_return(snap, host, &row.gen, &row.proof, ms(epoch));
        drop(guard);
        if state == Some(JobState::Succeeded) && refused.is_none() {
            self.end_hold(host, &row.gen, epoch)?;
            let took = (epoch - row.asked_at) / 60;
            self.update(host, |r| r.close(epoch, format!("restarted in {took} min, proven by {}", r.proof), 0))?;
            self.say(policy, &format!("{host}: restarted in {took} min; {} passed on it and its hold ended", row.proof));
            self.look(policy, host, epoch);
            return Ok(());
        }
        if state.is_some_and(|s| s.is_live()) && !late { return Ok(()); }
        let why = match state {
            Some(s) if s.is_live() => "has not passed in time".to_owned(),
            Some(s) => format!("ended {}", format!("{s:?}").to_uppercase()),
            None => "is gone from the store".to_owned(),
        };
        let why = refused.filter(|_| state == Some(JobState::Succeeded)).map_or(why, |r| format!("does not end its hold: {}", r.message));
        self.stand_still(host, &format!("it is back, but the job that proves it ({}) {why}", row.proof))
    }

    /// A while after the return: which of the recorded listeners did not come back. Told once.
    fn after_step(&self, policy: &Policy, host: &str, row: &Row, epoch: i64) {
        let read = self.transport.run(host, Script::Listeners, &[]).ok().filter(|(rc, _)| *rc == 0).and_then(|(_, text)| parse_listener_inventory(&text));
        let (Some(inv), Some(before)) = (read, row.inventory.as_ref()) else {
            let _ = self.update(host, |r| r.after_due = epoch + PAGE_RETRY_S);
            return;
        };
        let missing: Vec<String> = missing_listeners_after(before, &inv).iter().map(listener_word).collect();
        let had = before["listeners"].as_array().map_or(0, Vec::len);
        let kept = self.update(host, |r| {
            r.after_due = 0;
            if !missing.is_empty() { r.pages.push(format!("{host}: {} of {had} listener(s) did not come back after its restart: {}", missing.len(), missing.join(" | "))); }
            r.missing = missing;
        });
        match kept { Ok(r) if r.missing.is_empty() => self.say(policy, &format!("{host}: all {had} listener(s) are back")), Ok(_) => {}, Err(e) => eprintln!("fabd: reboot: {host}: {e}") }
    }

    /// `fab maint reboot [BOX ...]`. The caller is authorized (server.rs op_node_reboot).
    pub fn op(&self, actor: &str, action: &str, host: Option<&str>, params: &Value) -> Result<Value, FabError> {
        let acks = parse_ack_words(params)?;
        if action != "status" {
            let host = host.ok_or_else(|| FabError::bad_request("node.reboot needs a node"))?;
            self.act(actor, action, host, params, acks)?;
        }
        let (nodes, policy) = self.status()?;
        let mut out = json!({ "ok": true, "nodes": nodes, "policy": policy, "read_at": now_s() });
        if let Some(host) = host.filter(|_| action != "status") {
            out["action"] = json!(action);
            out["node"] = json!(host);
            out["line"] = out["nodes"].as_array().and_then(|n| n.iter().find(|n| n["node"] == host)).map_or(Value::Null, |n| n["line"].clone());
        }
        Ok(out)
    }

    fn act(&self, actor: &str, action: &str, host: &str, params: &Value, acks: Vec<String>) -> Result<(), FabError> {
        let internal = |e: String| FabError::internal(e);
        let policy = {
            let guard = self.store().map_err(internal)?;
            if !guard.snapshot().nodes.contains_key(host) || !plain_name(host) { return Err(FabError::not_found(format!("node '{host}' not found"))); }
            Policy::read(guard.snapshot(), &self.config).map_err(FabError::bad_request)?
        };
        let conflict = |e: String| FabError::new(crate::ErrorCode::Conflict, e);
        match action {
            "ack" if acks.is_empty() => Err(FabError::bad_request("ack needs one or more ack_drop units")),
            "ack" | "request" => {
                let reason = params.get("reason").and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty()).unwrap_or("by hand");
                if action == "request" {
                    if let Some(why) = policy.not_named(host) {
                        return Err(conflict(format!("{host} is not one of the boxes fabd may restart (fabd_node.reboot_boxes): {why}; nothing was asked")));
                    }
                    if let Some(why) = self.own_box(&policy, host, &self.row(host)) { return Err(conflict(format!("{host}: {why}"))); }
                }
                self.update(host, |r| {
                    for a in acks { if !r.ack_drop.contains(&a) { r.ack_drop.push(a); } }
                    if action == "request" { r.manual = Some(Manual { at: now_s(), by: actor.to_owned(), reason: reason.chars().take(200).collect() }); }
                    r.retry_after = 0;
                }).map(|_| ()).map_err(internal)
            }
            "cancel" => {
                let _turn = self.turn.lock().map_err(|_| FabError::internal("reboot round lock poisoned"))?;
                let row = self.row(host);
                if matches!(row.phase, Phase::Asked | Phase::Proving) && row.stuck.is_none() {
                    return Err(conflict(format!("{host}'s restart was already asked; fabd is waiting for it to come back")));
                }
                if row.phase != Phase::Idle {
                    self.end_hold(host, &row.gen, now_s()).map_err(internal)?;
                    self.update(host, |r| r.close(now_s(), format!("ended by {actor}"), now_s() + NEXT_NIGHT_S)).map_err(internal)?;
                }
                self.update(host, |r| { r.manual = None; r.ack_drop.clear(); }).map(|_| ()).map_err(internal)
            }
            _ => Err(FabError::bad_request("reboot action is status, request, ack or cancel")),
        }
    }

    /// The boxes and their lines, and the policy they are read under: `fab maint reboot` answers with both, so a person sees
    /// the words fabd read before it acts on them.
    fn status(&self) -> Result<(Vec<Value>, Value), FabError> {
        let (policy, executors, left) = {
            let guard = self.store().map_err(FabError::internal)?;
            let snap = guard.snapshot();
            let left: BTreeMap<String, usize> = snap.nodes.keys().map(|h| (h.clone(), running_jobs(snap, h).count())).collect();
            (Policy::read(snap, &self.config), snap.nodes.iter().map(|(h, n)| (h.clone(), n.executor.clone())).collect::<BTreeMap<_, _>>(), left)
        };
        let rows = self.rows();
        let read = policy.as_ref().err().cloned();
        let broken = read.clone().or_else(|| rows.as_ref().err().cloned());
        let policy = policy.ok();
        let said = Self::policy_word(policy.as_ref(), read.as_deref());
        let rows = rows.unwrap_or_default();
        let hosts: BTreeSet<String> = policy.iter().flat_map(Policy::listed).chain(rows.keys().cloned()).filter(|h| executors.contains_key(h)).collect();
        // With the settings unreadable there is no list of boxes to say it on: every node says it.
        let hosts = if hosts.is_empty() && broken.is_some() { executors.keys().cloned().collect() } else { hosts };
        Ok((hosts.into_iter().map(|host| {
            let row = rows.get(&host).cloned().unwrap_or_default();
            let mode = policy.as_ref().map_or("off", |p| p.mode(&host));
            let line = match (&broken, &policy) {
                (Some(e), _) => format!("reboot {mode}: UNKNOWN, nothing restarts ({e})"),
                (None, Some(p)) => self.line(p, mode, &host, &row, left.get(&host).copied().unwrap_or(0)),
                (None, None) => String::new(),
            };
            json!({ "node": host, "executor": executors.get(&host), "mode": mode, "phase": row.phase, "need": row.need, "defer": row.defer, "stuck": row.stuck,
                "notes": row.notes, "manual": row.manual, "last": row.last, "refused": row.refused, "missing": row.missing, "line": line })
        }).collect::<Vec<_>>(), said))
    }

    /// The policy fabd reads for these restarts, as `fab maint reboot` answers it: the boxes that may restart and those it
    /// only reads, the windows and the zone they are read in, the paths and processes that defer one, and the limits. A
    /// policy that does not read is said and nothing is guessed: no box restarts on it.
    fn policy_word(policy: Option<&Policy>, read: Option<&str>) -> Value {
        let Some(p) = policy else {
            let why = read.unwrap_or("unknown");
            return json!({ "read": "UNKNOWN", "line": format!("POLICY: nothing restarts, the settings could not be read ({why})") });
        };
        let words = |list: &[String]| if list.is_empty() { "none".to_owned() } else { list.join(",") };
        let hhmm = |m: u32| format!("{:02}:{:02}", m / 60, m % 60);
        // The words as they were read, so the answer names what the settings say, not what fabd made of them. Each box stands
        // under the one mode its own line says: a box node.reboot_report names stays report only whatever else names it, and
        // one named bare in node.reboot_boxes has no proven remote power, so it too is only read.
        let (mut auto, mut report) = (Vec::new(), Vec::new());
        for host in p.listed() {
            let word = p.boxes.get(&host).map_or_else(|| host.clone(), |day| format!("{host}={day}"));
            match p.mode(&host) {
                "auto" => auto.push(word),
                "report" => report.push(word),
                _ => {}
            }
        }
        let windows: Vec<String> = p.windows.iter()
            .map(|(host, (a, b))| format!("{}{}-{}", host.as_deref().map(|h| format!("{h}=")).unwrap_or_default(), hhmm(*a), hhmm(*b)))
            .collect();
        let mut parts = vec![
            format!("auto={}", words(&auto)),
            format!("report={}", words(&report)),
            format!("windows={}", words(&windows)),
            p.tz.clone(),
            format!("defer paths={}", words(&p.paths)),
            format!("defer procs={}", words(&p.procs)),
            format!("drain<={}s", p.drain_max_s),
            format!("back<={}s", p.back_wait_s),
        ];
        if !p.own_host.is_empty() { parts.push(format!("fabd runs on {}", p.own_host)); }
        json!({ "read": "ok", "auto": auto, "report": report,
            "windows": windows, "zone": p.tz, "defer_paths": p.paths, "defer_procs": p.procs,
            "drain_max_s": p.drain_max_s, "back_wait_s": p.back_wait_s, "line": format!("POLICY {}", parts.join("; ")) })
    }

    fn line(&self, policy: &Policy, mode: &str, host: &str, row: &Row, left: usize) -> String {
        let need = row.new_needs().join("; ");
        let mut out = match (row.phase, &row.stuck) {
            (Phase::Idle, _) if row.read_at == 0 => format!("reboot {mode}: not read yet"),
            (Phase::Idle, _) if need.is_empty() => match (&row.error, row.need.is_empty()) {
                (Some(e), _) => format!("reboot {mode}: UNKNOWN ({e})"),
                (None, true) => format!("reboot {mode}: needs none (kernel {})", row.kernel),
                (None, false) => format!("reboot {mode}: still needs {} after its restart, which another will not cure", row.need.join("; ")),
            },
            (Phase::Idle, _) => {
                let why = self.waits_for(policy, host, now_s());
                if why.is_empty() { format!("reboot {mode}: NEEDS ({need}), starts at the next round") } else { format!("reboot {mode}: NEEDS ({need}), waits: {}", why.join("; ")) }
            }
            (_, Some(stuck)) => format!("reboot {mode}: STANDS STILL: {stuck}"),
            (Phase::Draining, _) => format!("reboot {mode}: DRAINING ({need}), {left} job(s) left, held since {}", policy.at(row.since)),
            (Phase::Asked, _) => format!("reboot {mode}: RESTARTING since {}", policy.at(row.asked_at)),
            (Phase::Proving, _) => format!("reboot {mode}: BACK, held until {} passes", if row.proof.is_empty() { "a job" } else { &row.proof }),
        };
        if !row.notes.is_empty() { out.push_str(&format!("; {}", row.notes.join("; "))); }
        if !row.missing.is_empty() { out.push_str(&format!("; did not come back after its restart: {}", row.missing.join(" | "))); }
        if let Some(last) = &row.last { out.push_str(&format!("; last {}: {last}", policy.at(row.last_at))); }
        out
    }
}

fn valid_ack_word(w: &str) -> bool {
    !w.is_empty() && w.len() <= 255 && w.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'_' | b':' | b'-' | b'*' | b'?'))
}

fn parse_ack_words(params: &Value) -> Result<Vec<String>, FabError> {
    let Some(v) = params.get("ack_drop").filter(|v| !v.is_null()) else { return Ok(Vec::new()); };
    let arr = v.as_array().ok_or_else(|| FabError::bad_request("ack_drop must be a list of unit names or globs"))?;
    arr.iter().map(|x| x.as_str().filter(|s| valid_ack_word(s)).map(str::to_owned).ok_or_else(|| FabError::bad_request("ack_drop is a list of unit names or globs (letters, digits, @._:-, * and ?)"))).collect()
}

fn glob_match(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti, mut star, mut m) = (0usize, 0usize, None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) { pi += 1; ti += 1; }
        else if pi < p.len() && p[pi] == b'*' { star = Some(pi); m = ti; pi += 1; }
        else if let Some(s) = star { pi = s + 1; m += 1; ti = m; } else { return false; }
    }
    while pi < p.len() && p[pi] == b'*' { pi += 1; }
    pi == p.len()
}

fn is_acked_unit(unit: Option<&str>, acks: &[String]) -> bool {
    unit.is_some_and(|u| acks.iter().any(|a| u == a || u.strip_suffix(".service") == Some(a.as_str()) || glob_match(a, u)))
}

fn is_exempt_unit(unit: &str) -> bool {
    if unit.starts_with("fabd-") || unit.starts_with("fab-att_") { return true; }
    for pfx in ["docker-", "libpod-", "crio-", "cri-containerd-"] {
        if let Some(mid) = unit.strip_prefix(pfx).and_then(|s| s.strip_suffix(".scope")) {
            if !mid.is_empty() && mid.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) { return true; }
        }
    }
    false
}

fn unit_of_cgroup(cg: &str) -> (Option<String>, String) {
    let (mut unit, mut scope) = (None, "system".to_owned());
    for part in cg.trim_matches('/').split('/').filter(|p| !p.is_empty()) {
        if let Some(uid) = part.strip_prefix("user@").and_then(|s| s.strip_suffix(".service")).filter(|u| !u.is_empty() && u.bytes().all(|b| b.is_ascii_digit())) {
            unit = Some(part.to_owned()); scope = format!("user:{uid}");
        } else if [".service", ".scope", ".socket", ".mount", ".swap"].iter().any(|s| part.ends_with(s)) {
            unit = Some(part.to_owned());
        }
    }
    (unit, scope)
}

struct ListenerOwner { pid: u32, process: String, unit: Option<String>, scope: String, transient: Option<String>, paths: Vec<String> }
struct ListenerRow { proto: String, addr: String, port: String, owners: Vec<ListenerOwner> }
struct ListenerInv { sudo: bool, listeners: Vec<ListenerRow>, transient: Vec<String>, volatile: Vec<String> }

fn parse_ss_owners(rest: &str) -> Vec<(u32, String)> {
    let (mut out, mut s) = (Vec::new(), rest);
    while let Some(i) = s.find("(\"") {
        let after = &s[i + 2..];
        let Some(q) = after.find("\",pid=") else { break; };
        let name = &after[..q];
        let digits: String = after[q + 6..].chars().take_while(char::is_ascii_digit).collect();
        if let Ok(pid) = digits.parse::<u32>() { out.push((pid, name.to_owned())); }
        s = &after[q + 6..];
    }
    out
}

fn parse_listener_inventory(text: &str) -> Option<ListenerInv> {
    let (mut cgroups, mut paths, mut transient) = (BTreeMap::<u32, String>::new(), BTreeMap::<u32, Vec<String>>::new(), BTreeMap::<(String, String), String>::new());
    let (mut volatile, mut rows, mut sudo, mut ended) = (BTreeSet::<String>::new(), Vec::new(), false, false);
    for line in text.lines() {
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        match word {
            "SUDO" => sudo = rest.trim() == "1",
            "SS" => {
                let f: Vec<&str> = rest.split_whitespace().collect();
                if f.len() >= 5 {
                    let (addr, port) = f[4].rsplit_once(':').unwrap_or(("", f[4]));
                    rows.push((f[0].to_owned(), addr.to_owned(), port.to_owned(), parse_ss_owners(rest)));
                }
            }
            "CG" => if let Some((p, cg)) = rest.split_once(' ') { if let Ok(pid) = p.parse() { cgroups.insert(pid, cg.trim().to_owned()); } }
            "EXE" | "ARG" => if let Some((p, raw)) = rest.split_once(' ') {
                if let Ok(pid) = p.parse() {
                    let path = raw.trim().strip_suffix(" (deleted)").unwrap_or(raw.trim()).to_owned();
                    let list = paths.entry(pid).or_default();
                    if !path.is_empty() && !list.contains(&path) { list.push(path); }
                }
            }
            "TRANSIENT" | "RUNTIME" => {
                let kind = word.to_ascii_lowercase();
                let r = rest.trim();
                if let Some(u) = r.strip_prefix("system ") { transient.insert(("system".to_owned(), u.trim().to_owned()), kind); }
                else if let Some(tail) = r.strip_prefix("/run/user/") {
                    let parts: Vec<&str> = tail.splitn(4, '/').collect();
                    if parts.len() == 4 && parts[1] == "systemd" && matches!(parts[2], "transient" | "user") && !parts[0].is_empty() && parts[0].bytes().all(|b| b.is_ascii_digit()) {
                        transient.insert((format!("user:{}", parts[0]), parts[3].to_owned()), kind);
                    }
                }
            }
            "VOLATILE" => { volatile.insert(rest.trim().replace("\\040", " ")); }
            "END" => ended = true,
            _ => {}
        }
    }
    if !ended { return None; }
    let listeners = rows.into_iter().map(|(proto, addr, port, owners)| {
        let mut found = Vec::new();
        for (pid, process) in owners {
            if found.iter().any(|o: &ListenerOwner| o.pid == pid) { continue; }
            let (unit, scope) = unit_of_cgroup(cgroups.get(&pid).map_or("", String::as_str));
            let tr = unit.as_ref().and_then(|u| transient.get(&(scope.clone(), u.clone())).cloned());
            found.push(ListenerOwner { pid, process, unit, scope, transient: tr, paths: paths.get(&pid).cloned().unwrap_or_default() });
        }
        ListenerRow { proto, addr, port, owners: found }
    }).collect();
    let tr_list = transient.iter().map(|((sc, u), k)| format!("{k} {sc} {u}")).collect();
    Some(ListenerInv { sudo, listeners, transient: tr_list, volatile: volatile.into_iter().collect() })
}

fn volatile_path_match(paths: &[String], volatile: &[String]) -> Option<(String, String)> {
    let mut mounts: Vec<&str> = volatile.iter().map(String::as_str).chain(std::iter::once("/tmp")).filter(|m| !m.is_empty() && *m != "/").collect();
    mounts.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    mounts.dedup();
    for p in paths {
        for m in &mounts {
            let prefix = format!("{}/", m.trim_end_matches('/'));
            if p == m || p.starts_with(&prefix) { return Some((p.clone(), (*m).to_owned())); }
        }
    }
    None
}

struct RefusalEntry { unit: Option<String>, scope: String, process: String, pid: u32, listens: Vec<String>, why: Vec<String> }

fn reboot_refusals(inv: &ListenerInv, acks: &[String]) -> Vec<Value> {
    let mut out: BTreeMap<(String, String), RefusalEntry> = BTreeMap::new();
    for row in &inv.listeners {
        let where_s = format!("{} {}:{}", row.proto, row.addr, row.port);
        for o in &row.owners {
            if o.unit.as_deref().is_some_and(is_exempt_unit) || is_acked_unit(o.unit.as_deref(), acks) { continue; }
            let mut why = Vec::new();
            if let Some(ref tr) = o.transient { why.push(format!("{tr} unit ({}), gone after a reboot", o.scope)); }
            if let Some((p, m)) = volatile_path_match(&o.paths, &inv.volatile) { why.push(format!("{p} is on {m}, emptied by a reboot")); }
            if why.is_empty() { continue; }
            let key = match &o.unit { Some(u) => (o.scope.clone(), u.clone()), None => ("pid".to_owned(), o.pid.to_string()) };
            let e = out.entry(key).or_insert_with(|| RefusalEntry { unit: o.unit.clone(), scope: o.scope.clone(), process: o.process.clone(), pid: o.pid, listens: Vec::new(), why });
            if !e.listens.contains(&where_s) { e.listens.push(where_s.clone()); }
        }
    }
    out.into_values().map(|e| json!({ "unit": e.unit, "scope": e.scope, "process": e.process, "pid": e.pid, "listens": e.listens, "why": e.why })).collect()
}

fn reboot_refusal_text(host: &str, refused: &[Value]) -> String {
    let named: Vec<String> = refused.iter().map(|e| {
        let u = e["unit"].as_str().unwrap_or("a process in no unit");
        let ls = e["listens"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let why = e["why"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; ")).unwrap_or_default();
        format!("{u} ({} pid {}) listens {ls}: {why}", e["process"].as_str().unwrap_or(""), e["pid"])
    }).collect();
    let acks: Vec<String> = refused.iter().filter_map(|e| e["unit"].as_str().map(|u| format!("--ack-drop {u}"))).collect();
    let ack_s = if acks.is_empty() { "--ack-drop UNIT".to_owned() } else { acks.join(" ") };
    let (it, each) = if refused.len() == 1 { ("it", "it") } else { ("them", "each") };
    format!("{host}: reboot refused (node.reboot_refuse_transient_listeners): {}. A reboot would drop {it} for good: install {each} as a persistent unit (a unit file under /etc/systemd/system or ~/.config/systemd/user, enabled, its binary off tmpfs), or accept the loss: fab maint reboot {host} {ack_s}", named.join(" | "))
}

fn reboot_inventory_record(inv: &ListenerInv, epoch: u64, acks: &[String]) -> Value {
    let listeners: Vec<Value> = inv.listeners.iter().map(|r| json!({
        "proto": r.proto, "addr": r.addr, "port": r.port,
        "owners": r.owners.iter().map(|o| json!({ "process": o.process, "unit": o.unit, "scope": o.scope, "transient": o.transient })).collect::<Vec<_>>(),
    })).collect();
    let dropped: BTreeSet<String> = inv.listeners.iter().flat_map(|r| &r.owners)
        .filter_map(|o| o.unit.as_deref().filter(|u| is_acked_unit(Some(u), acks)).map(str::to_owned)).collect();
    json!({ "at": epoch, "sudo": inv.sudo, "transient": inv.transient, "listeners": listeners, "dropped": dropped.into_iter().collect::<Vec<_>>() })
}

fn missing_listeners_after(before: &Value, after: &ListenerInv) -> Vec<Value> {
    let ports: BTreeSet<(&str, &str)> = after.listeners.iter().map(|r| (r.proto.as_str(), r.port.as_str())).collect();
    let units: BTreeSet<(&str, &str)> = after.listeners.iter().flat_map(|r| &r.owners).filter_map(|o| o.unit.as_deref().map(|u| (o.scope.as_str(), u))).collect();
    before.get("listeners").and_then(Value::as_array).into_iter().flatten().filter(|row| {
        let (proto, port) = (row["proto"].as_str().unwrap_or(""), row["port"].as_str().unwrap_or(""));
        if ports.contains(&(proto, port)) { return false; }
        let owners = row["owners"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if owners.iter().any(|o| o["unit"].as_str().is_some_and(|u| units.contains(&(o["scope"].as_str().unwrap_or("system"), u)))) { return false; }
        !(owners.is_empty() && port.parse::<u32>().is_ok_and(|p| p >= 32768))
    }).cloned().collect()
}

fn listener_word(row: &Value) -> String {
    let owners: Vec<String> = row["owners"].as_array().into_iter().flatten()
        .map(|o| format!("{} ({})", o["unit"].as_str().unwrap_or("no unit"), o["process"].as_str().unwrap_or(""))).collect();
    let who = if owners.is_empty() { "owner unread".to_owned() } else { owners.join(", ") };
    format!("{} {}:{} {who}", row["proto"].as_str().unwrap_or(""), row["addr"].as_str().unwrap_or(""), row["port"].as_str().unwrap_or(""))
}
