//! A folder in a node's memory that a project keeps between its jobs there. The project's own document names it and the most
//! it may hold (`fab.cache_ram`: `NAME|GB`); a sandboxed job of that project finds its path in FAB_CACHE_RAM. No name, or a
//! folder that is missing or full, or a node short of memory: the variable is unset, so a job must do without it.
//!
//! The folder is the node login's own, under <shm>/fabd-cache-<uid>/<repo key>/NAME, with its lock beside it (NAME.lock). A job
//! that uses it holds the lock shared to its end, and whoever empties it holds it alone, so no job loses it while it runs. Each
//! probe of the node empties one no job used for IDLE_S, and every unused one while the node has less than SHORT_MB available;
//! no process of its own watches it. What it holds is out of the memory the probe reads as available, so admission counts
//! it as used; what it may still take is held back from the next RAM tmps (`NodeRunnerClaims::tmp_room_bytes`).

use crate::store::StoreSnapshot;
use crate::FabError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The word to the node's scripts, `NAME MB ROOM_MB`, and then the job's own variable: the folder's path.
pub(crate) const ENV: &str = "FAB_CACHE_RAM";
const MAX_GB: u64 = 256;
const IDLE_S: u64 = 3_600;
const SHORT_MB: u64 = 16_384;

/// The folder as one job was placed with it. `room_mb`: what the node could give it then, past the job's own tmp.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheRam { pub project: String, pub name: String, pub mb: u64, pub room_mb: u64 }

impl CacheRam {
    pub(crate) fn word(&self) -> String { format!("{} {} {}", self.name, self.mb, self.room_mb) }

    /// The one `project` names, for a job on a node with `room_mb` left.
    pub(crate) fn of(snap: &StoreSnapshot, project: &str, room_mb: u64) -> Option<Self> {
        let doc = crate::project_config::in_force(snap.projects.get(project))?;
        // fail-open-allow: a document its writer's check refuses names no folder, and a job does without one.
        let (name, gb) = named(Some(&doc)).ok()??;
        Some(Self { project: project.to_owned(), name, mb: gb * 1024, room_mb })
    }
}

/// `fab.cache_ram` of a project's document: the folder's name and the most GiB it may hold.
pub(crate) fn named(doc: Option<&Value>) -> Result<Option<(String, u64)>, FabError> {
    let Some(v) = doc.and_then(|d| d.get("fab")).and_then(|fab| fab.get("cache_ram")).filter(|v| !v.is_null()) else { return Ok(None) };
    v.as_str().and_then(|w| w.split_once('|'))
        .filter(|(name, _)| !name.is_empty() && !name.starts_with('.') && !name.ends_with(".lock") && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
        .and_then(|(name, gb)| Some((name.to_owned(), gb.parse::<u64>().ok().filter(|n| (1..=MAX_GB).contains(n))?)))
        .map(Some).ok_or_else(|| FabError::bad_request(format!("fab.cache_ram must be NAME|GB: NAME a folder's name (A-Z a-z 0-9 . _ -), GB a whole number from 1 to {MAX_GB}")))
}

/// What both the run and the probe use of it. `_GH_LOCK` names the node's lock command.
const FOLDERS_SH: &str = r#"
_cr_root() { CRR="${FABD_SHM_ROOT:-/dev/shm}/fabd-cache-$UID"; [ -d "$CRR" ] && [ ! -L "$CRR" ] && [ -O "$CRR" ]; }
_cr_empty() {  # empty folder $1 when no job holds it and none has used it for $2 s
  local F T
  { exec {F}<>"$1.lock"; } 2>/dev/null || return 1
  if "$_GH_LOCK" -xn "$F" && T=$(stat -c %Y -- "$1.lock") && [ $((EPOCHSECONDS - T)) -ge "$2" ]; then rm -rf -- "$1"; fi
  exec {F}>&-
  [ ! -e "$1" ]
}
"#;

/// REMOTE_RUN_SH's part: `_cr_take WORD` gives this job the folder (CRD its path), `_cr_end` gives it back.
const RUN_SH: &str = r#"
CRD=; CRFD=
# Unlocked by name: a helper of this run that still has a copy of the descriptor holds nothing after it.
_cr_drop() { [ -z "$CRFD" ] || { "$_GH_LOCK" -u "$CRFD"; exec {CRFD}>&-; }; CRFD=; CRD=; }
_cr_mb() { local B; B=$(du -smx -- "$1" 2>/dev/null) || return 1; printf '%s' "${B%%[!0-9]*}"; }
_cr_no() { echo "fabd-node: no FAB_CACHE_RAM for this job (fab.cache_ram): $1"; _cr_drop; }
_cr_take() {
  local N M ROOM H A D S="${FABD_SHM_ROOT:-/dev/shm}"
  read -r N M ROOM <<< "$1"
  [ -n "$_BOXED" ] && [ -n "$RKEY" ] || return 0
  [ "$(stat -f -c %T -- "$S" 2>/dev/null)" = tmpfs ] || { _cr_no "$S is no memory file system"; return 0; }
  mkdir -m 700 -- "$S/fabd-cache-$UID" 2>/dev/null
  _cr_root || { _cr_no "$S/fabd-cache-$UID is not this login's own folder"; return 0; }
  D="$CRR/$RKEY/$N"; CRMB=$M
  { mkdir -p -- "$CRR/$RKEY" && exec {CRFD}<>"$D.lock"; } 2>/dev/null || { CRFD=; _cr_no "$D.lock does not open"; return 0; }
  "$_GH_LOCK" -s -w 10 "$CRFD" && mkdir -p -- "$D" && H=$(_cr_mb "$D") && A=$(df -m --output=avail -- "$S" | tail -n 1) || { _cr_no "$D is being emptied or does not read"; return 0; }
  if [ "$H" -ge "$M" ]; then _cr_no "it is full, $H of $M MB"; _cr_empty "$D" 0; return 0; fi
  [ "$ROOM" -le "$A" ] || ROOM=${A// /}
  if [ $((M - H)) -gt "$ROOM" ]; then _cr_no "it holds $H of $M MB and the node has $ROOM MB for the rest"; _cr_empty "$D" 0; return 0; fi
  touch -- "$D.lock"; CRD=$D
  echo "fabd-node: FAB_CACHE_RAM $D is in this node's memory, $H of $M MB held (fab.cache_ram)"
}
_cr_end() {
  local D=$CRD H
  [ -n "$D" ] || return 0
  touch -- "$D.lock" 2>/dev/null; H=$(_cr_mb "$D"); _cr_drop
  [ "${H:-0}" -le "$CRMB" ] || { _cr_empty "$D" 0 && echo "fabd-node: FAB_CACHE_RAM held $H MB, over its $CRMB: emptied (fab.cache_ram)"; }
}
"#;

pub(crate) fn run_sh() -> String { format!("{FOLDERS_SH}{RUN_SH}") }

/// The node probe's part, beside its answer and never in it. $MA: the memory it read available, in KiB.
pub(crate) fn probe_sh(lock: &str) -> String {
    format!(r#"_GH_LOCK={lock}{FOLDERS_SH}_cr_root && {{ (
  I={IDLE_S}; read -r _ MA < <(_fab_mem_avail); case "$MA" in ''|*[!0-9]*) ;; *) [ "$MA" -ge $(({SHORT_MB} * 1024)) ] || I=0;; esac
  for D in "$CRR"/*/*; do [ ! -d "$D" ] || [ -L "$D" ] || _cr_empty "$D" "$I"; done
) </dev/null >/dev/null 2>&1 & }}
"#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_project_names_one_folder_and_its_bound() {
        assert_eq!(named(Some(&json!({ "fab": { "cache_ram": "check-builds|24" } }))).unwrap(), Some(("check-builds".to_owned(), 24)));
        assert_eq!(named(Some(&json!({ "fab": {} }))).unwrap(), None);
        for bad in [json!("x"), json!("x|0"), json!("x|257"), json!("../x|2"), json!(".x|2"), json!("a b|2"), json!("x.lock|2"), json!(["x|2"])] {
            assert!(named(Some(&json!({ "fab": { "cache_ram": bad } }))).is_err(), "{bad}");
        }
    }

    /// The two scripts on a real memory file system. A bound of 2 MB and what a job writes there decide each step.
    // danger: lost-data: a folder emptied under a running job takes the files that job works with; one nobody empties keeps the node's memory.
    #[test]
    fn the_folder_outlives_a_job_and_goes_when_full_short_or_idle() {
        let shm = std::path::PathBuf::from(format!("/dev/shm/fabd-cache-ram-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&shm);
        std::fs::create_dir_all(&shm).unwrap();
        let meminfo = |mb: u64| std::fs::write(shm.join("meminfo"), format!("MemAvailable: {} kB\n", mb * 1024)).unwrap();
        meminfo(100_000);
        let bash = |script: String| {
            let out = std::process::Command::new("bash").arg("-c").arg(script).env("FABD_SHM_ROOT", &shm).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let lock = concat!("fl", "ock");
        // One job: what it was told, whether an earlier job's file was there, then what it does.
        let job = |word: &str, does: &str| bash(format!("_GH_LOCK={lock}; _BOXED=1; RKEY=repo; {}\n_cr_take '{word}'; echo \"dir=${{CRD:-unset}}\"; \
            [ -z \"$CRD\" ] || {{ [ ! -e \"$CRD/f\" ] || echo kept; {does}; }}; _cr_end", run_sh()));
        // The probe's part, and the wait for what it started beside itself.
        let probe = || bash(format!("_fab_mem_avail() {{ local k v; read -r k v _ < '{}'; echo \"mem_avail_kb $v\"; }}\n{}wait", shm.join("meminfo").display(), probe_sh(lock)));
        let writes = |kb: u32| format!("head -c {kb}K /dev/zero > \"$CRD/f\"");

        let first = job("kept 2 100", &writes(500));
        assert!(first.contains("/repo/kept") && !first.contains("\nkept"), "{first}");
        assert!(job("kept 2 100", ":").contains("\nkept"), "the next job finds what the first left");
        probe();
        assert!(job("kept 2 100", ":").contains("\nkept"), "used within the hour, on a node with memory");
        // Short of room for the rest: unset, and the memory it holds goes back.
        let short = job("kept 2 0", ":");
        assert!(short.contains("dir=unset") && short.contains("the node has 0 MB for the rest"), "{short}");
        assert!(!job("kept 2 100", &writes(500)).contains("\nkept"), "it was emptied for the node");
        // The node runs short of memory between two jobs, but not under one.
        meminfo(1_000);
        job("kept 2 100", &format!("{}; {}\nwait", writes(500), "[ -e \"$CRD/f\" ]"));
        let held = job("kept 2 100", &format!("( _fab_mem_avail() {{ echo mem_avail_kb 1; }}\n{}wait ); [ -e \"$CRD/f\" ] && echo still", probe_sh(lock)));
        assert!(held.contains("still"), "a job that runs keeps it: {held}");
        probe();
        assert!(!job("kept 2 100", &writes(500)).contains("\nkept"), "nobody used it and the node was short");
        // An hour without a job.
        meminfo(100_000);
        bash(format!("touch -d '-61 min' '{}'/fabd-cache-$UID/repo/kept.lock", shm.display()));
        probe();
        // One job over the bound: emptied as it ends. One that ends at the bound leaves it full: the next goes without, and it is emptied.
        let over = job("kept 2 100", &writes(3000));
        assert!(!over.contains("\nkept") && over.contains("over its 2: emptied"), "idle an hour it went, and over its bound it goes: {over}");
        job("kept 2 100", &writes(1900));
        let full = job("kept 2 100", ":");
        assert!(full.contains("dir=unset") && full.contains("it is full"), "{full}");
        assert!(!job("kept 2 100", ":").contains("\nkept"));
        let _ = std::fs::remove_dir_all(&shm);
    }
}
