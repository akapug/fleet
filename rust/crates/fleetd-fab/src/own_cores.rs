//! What a running job's steps ask of their node and say they cost: whole cores of its own for a timing test, only while it
//! runs (the `timed-test` row of `job.kinds`, `own_cores`: crate::job_kinds), and each step's kind, wall and CPU.
//!
//! It covers fab's jobs only: another login's or a system service's work may still run there. A node whose login has no
//! cpuset controller (systemd's `Delegate=` for user@.service) runs the test as before and the job's log says why.

use crate::FabConfig;
use serde_json::Value;

/// `job.own_cores_max`: the most physical cores all timing tests on one node hold at once. At 1 they run one at a time.
const DEFAULT_OWN_CORES_MAX: u64 = 1;
/// `job.own_cores_wait_s`: how long a test waits for the ones that hold them; past it, it runs without and says so. Also how
/// long cores nobody holds any more can stay out of a running job's reach (`_own_watch`; 0: this default).
const DEFAULT_OWN_CORES_WAIT_S: u64 = 60;
/// The hub's word that this job has the door, and how many cores of its own one timed step takes (0: none). The engine alone
/// decides which jobs those are (JobEngine::execution_request); nothing here reads why. Never forwarded to the job.
pub(crate) const INTERNAL_OWN_CORES_ENV: &str = "FAB_INTERNAL_OWN_CORES";

/// The two settings, read once at load as the node runner's others are.
pub(crate) struct OwnCores { max: u64, wait_s: u64 }

impl OwnCores {
    pub(crate) fn read(config: &FabConfig) -> Self {
        let read = |key: &str, default: u64| config.extra.get(key).and_then(Value::as_u64).unwrap_or(default);
        Self { max: read("job.own_cores_max", DEFAULT_OWN_CORES_MAX), wait_s: read("job.own_cores_wait_s", DEFAULT_OWN_CORES_WAIT_S) }
    }

    /// The run script's words, from the hub's (INTERNAL_OWN_CORES_ENV, hub_word): `_OWN_N` (empty for a job that has no door), `_OWN_BOOK`, `_OWN_MAX`,
    /// `_OWN_WAIT` and `_OWN_LOOK`: how long a word waits at a door nobody reads, as long as a test waits for its cores (0: the default).
    pub(crate) fn run_words(&self, hub: Option<&String>) -> String {
        let (cores, book) = hub.map_or(("", ""), |w| w.split_once(':').unwrap_or((w, "")));
        let cores = cores.parse::<u32>().map_or(String::new(), |n| n.to_string());
        let book = if book.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') { book } else { "" };
        let look = if self.wait_s == 0 { DEFAULT_OWN_CORES_WAIT_S } else { self.wait_s };
        format!("_OWN_N={cores}\n_OWN_BOOK={book}\n_OWN_MAX={}\n_OWN_WAIT={}\n_OWN_LOOK={look}\n", self.max, self.wait_s)
    }
}

/// The hub's word to the run script: the cores its timing tests may take alone, and after a colon the booking it names.
pub(crate) fn hub_word(cores: Option<u32>, booking: Option<&str>) -> Option<String> {
    let n = cores.map_or(String::new(), |n| n.to_string());
    booking.map(|b| format!("{n}:{b}")).or(cores.is_some().then_some(n))
}

/// After GATE_HOLD_SH and DOOR_SH, whose `_gh_dir`, `_gh_cpus` and `_fab_room_dir` it uses. A hold is the file
/// `$_LOG/own/<attempt>:<id>`, "<CPU list> <start in microseconds>", a booking's then its last second and its CPUs' busy time as it began; every reader and writer has gate-hold.lock.
/// A job that names a booking (`$_LOG/<attempt>.booked`) runs on that booking's fixed CPUs alone while they are held.
/// `_own_apply` derives every unit's CPUs from the holds alone and looks at every unit each time, so whatever a lost or
/// refused give left is gone after the next one.
pub(crate) const OWN_CORES_SH: &str = r#"
_own_expand() { # $1 a CPU list "0-3,16": _OE its CPUs
  local r i; local -a p; _OE=(); IFS=, read -r -a p <<< "$1"
  for r in "${p[@]}"; do case "$r" in *[!0-9-]*|'') ;; *-*) for ((i = ${r%-*}; i <= ${r#*-}; i++)); do _OE+=("$i"); done;; *) _OE+=("$r");; esac; done
}
_own_fold() { # CPUs in order: _OF the list the kernel prints for them
  local c a= b=; _OF=
  for c in "$@" ''; do
    if [ -n "$b" ] && [ "$c" = $((b + 1)) ]; then b=$c; continue; fi
    if [ -n "$a" ]; then _OF="${_OF:+$_OF,}$a"; [ "$a" = "$b" ] || _OF="$_OF-$b"; fi
    a=$c; b=$c
  done
}
_own_holds() { # $1 a finishing gate's att: drops the holds of ended gates; _OH[cpu] = the att that holds it
  local sd f a l; sd=$(_gh_dir "$SLICE"); _OH=()
  for f in "$_LOG"/own/*; do
    [ -e "$f" ] || continue; a=${f##*/}; a=${a%:*}
    if [[ "$a" = book-* ]]; then read -r _ _ l _ < "$f"; [ "${l:-0}" -gt "$EPOCHSECONDS" ] || { rm -f -- "$f"; continue; }
    elif [ "$a" = "$1" ] || [ -e "$_LOG/$a.exit" ] || [ -e "$_LOG/$a.orphaned" ] || [ ! -d "$sd/fab-$a.scope" ]; then rm -f -- "$f"; continue; fi
    read -r l _ < "$f"; _own_expand "$l"; for l in "${_OE[@]}"; do _OH[$l]=$a; done
  done
}
_own_apply() { # $1 a finishing gate's att. Under gate-hold.lock: each unit here runs on every CPU no other gate's test holds
  [ -d "$_LOG/own" ] || return 0
  local sd d u a b c want now n full rc=0; local -A _OH; local -a all keep
  sd=$(_gh_dir "$SLICE"); _own_holds "$1"; _own_expand "$(_gh_cpus)"; all=("${_OE[@]}"); _own_fold "${all[@]}"; full=$_OF
  for d in "$sd/${SLICE%.slice}-ordinary.slice" "$sd"/fab-*.scope; do
    u=${d##*/}; a=; case "$u" in *.scope) [ -d "$d" ] || continue; a=${u#fab-}; a=${a%.scope};; *) [ -n "$ISO" ] || [ -d "$d" ] || continue;; esac
    b=; { [ -z "$a" ] || read -r b < "$_LOG/$a.booked"; } 2>/dev/null; [ -n "$b" ] && [ -e "$_LOG/own/book-$b:0" ] || b=
    keep=(); n=0; for c in "${all[@]}"; do if [ "${b:+book-$b}" != "${_OH[$c]:-}" ] && { [ -n "$b" ] || [ "${_OH[$c]}" != "$a" ]; }; then n=1; else keep+=("$c"); fi; done
    want=; [ "$n" = 0 ] || { _own_fold "${keep[@]}"; want=$_OF; }
    now=; [ ! -r "$d/cpuset.cpus" ] || read -r now < "$d/cpuset.cpus"
    [ "$n" = 1 ] || [ -z "$now" ] || want=$full  # by name: told an empty list, systemd 257 leaves the old one in a running cgroup
    [ "$now" = "$want" ] && continue
    systemctl --user set-property --runtime "$u" "AllowedCPUs=$want" 2>/dev/null || {
      # A folder with no unit and no process is a leftover: it goes, and says nothing about any job. A young one may be
      # a job's whose process is not in it yet: it stays, and is a no until it is one or the other.
      { [ -n "$a" ] && c=$(stat -c %Y -- "$d" 2>/dev/null) && [ $((EPOCHSECONDS - c)) -gt 10 ] && rmdir -- "$d" 2>/dev/null; } || [ ! -d "$d" ] || rc=1; continue; }
    [ "$rc" = 0 ] || continue  # one unit off is enough to say so, so only one is waited for
    # A user manager that has not re-executed since it was delegated cpuset says yes and writes nothing.
    for c in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 -; do
      now=; [ ! -r "$d/cpuset.cpus" ] || read -r now < "$d/cpuset.cpus"
      [ -d "$d" ] && [ "$now" != "$want" ] || break; [ "$c" = - ] && rc=1 || sleep 0.05
    done
  done
  return "$rc"
}
_own_booked() { # a job that names a booking: _OF the fixed CPUs it runs on, or nothing while the booking holds none
  _OF=; [ -n "${_OWN_BOOK:-}" ] || return 0
  printf '%s\n' "$_OWN_BOOK" > "$_LOG/$ATT.booked"
  _own_lock; _own_holds ""; { read -r _OF _ < "$_LOG/own/book-$_OWN_BOOK:0"; } 2>/dev/null; exec 9>&-
  if [ -n "$_OF" ]; then echo "fabd-node: this job runs on CPUs $_OF alone, the fixed cores of its booking $_OWN_BOOK"; fi
}
_own_theirs() { # _OT[cpu]=1 for each CPU of `all` another slice is bound to; one that may run on all of them keeps none
  # One with no process in it holds none (cgroup.events, unread: populated). A server started after a pick is accepted.
  local f v c k e p; local -A has; _OT=()
  for f in "${FAB_CGROUP_ROOT:-/sys/fs/cgroup}"/{,user.slice/user-*.slice/user@*.service/}*.slice/cpuset.cpus; do
    v=; [ ! -r "$f" ] || read -r v < "$f"; [ -n "$v" ] || continue
    p=1; while read -r k e; do [ "$k" != populated ] || p=$e; done 2>/dev/null < "${f%/*}/cgroup.events"; [ "$p" != 0 ] || continue
    _own_expand "$v"; has=(); for c in "${_OE[@]}"; do has[$c]=1; done
    for c in "${all[@]}"; do [ -n "${has[$c]:-}" ] || { for c in "${_OE[@]}"; do _OT[$c]=1; done; break; }; done
  done
}
_own_can() { # the manager's own list: a slice's names cpuset only while some unit in it asks for one
  case " $(cat "${1%%.service/*}.service/cgroup.controllers" 2>/dev/null) " in *' cpuset '*) ;; *) return 1;; esac
}
_own_pick() { # $1 whole cores wanted, or with $2=cpus as many as cover $1 CPUs, the highest first: pick their CPUs, n how many
  # cores; tot the cores here that no booking holds, held those timing tests hold, theirs those another slice is bound to.
  # all, _OH and _OT are read already
  local c s got=0; local -A have
  for c in "${all[@]}"; do have[$c]=1; done
  for ((c = ${#all[@]} - 1; c >= 0; c--)); do
    s=; read -r s < "${FABD_SYS_CPU:-/sys/devices/system/cpu}/cpu${all[c]}/topology/thread_siblings_list"; _own_expand "${s:-${all[c]}}"
    [ "${_OE[0]}" = "${all[c]}" ] || continue  # one look per physical core, at its first thread
    for s in "${_OE[@]}"; do [ -n "${have[$s]:-}" ] || continue 2; done
    [[ "${_OH[${all[c]}]:-}" != book-* ]] || continue
    tot=$((tot + 1))
    if [ -n "${_OH[${all[c]}]:-}" ]; then held=$((held + 1)); continue; fi
    for s in "${_OE[@]}"; do [ -z "${_OT[$s]:-}" ] || { theirs=$((theirs + 1)); continue 2; }; done
    [ "$got" -ge "$1" ] || { n=$((n + 1)); pick+=("${_OE[@]}"); [ "${2:-}" = cpus ] && got=${#pick[@]} || got=$n; }
  done
}
_own_busy() { # $1 why not now: _OS, and the place in line of a test that will ask again (_own_take's own id, my_ts, now, prio)
  if [ "$again" = 1 ]; then printf '%s %s %s\n' "$prio" "$my_ts" "$now" > "$mine"; else rm -f -- "$mine"; fi
  _OS="busy $1"
}
_own_take() { # $1 id, $2 want_wait (1 if caller will retry on busy): _OS "cpus LIST", "busy WHY", or "none WHY"
  local sd s held=0 tot=0 n=0 now prio=1 my_ts w f a wp wf wl ahead=0 theirs=0 again=${2:-0} mine="$_LOG/own-wait/$ATT:$1"; local -A _OH _OT; local -a all pick
  [ "$_OWN_N" -gt 0 ] || { _OS="none its kind holds none (job.kinds timed-test own_cores 0)"; return; }
  [ -z "${_OWN_BOOK:-}" ] || [ ! -e "$_LOG/own/book-$_OWN_BOOK:0" ] || { _OS="none this job runs on its booking's fixed cores"; return; }
  sd=$(_gh_dir "$SLICE")
  _own_can "$sd" || { _OS="none this node hands fab's login no cpuset controller"; return; }
  mkdir -p "$_LOG/own" "$_LOG/own-wait" 2>/dev/null; _own_holds ""
  if [ -r "$_LOG/own/$ATT:$1" ]; then read -r s _ < "$_LOG/own/$ATT:$1"; rm -f -- "$mine"; _OS="cpus $s"; return; fi
  _own_expand "$(_gh_cpus)"; all=("${_OE[@]}"); _own_theirs; _own_pick "$_OWN_N"
  if [ "$_OWN_N" -ge "$tot" ]; then rm -f -- "$mine"; _OS="none taking $_OWN_N core(s) would leave none of $tot for the node"; return; fi
  now=${EPOCHREALTIME/[.,]/}; [ -z "$GATE" ] || prio=0; my_ts=$now
  if [ -r "$mine" ]; then read -r _ my_ts _ < "$mine"; [ -n "$my_ts" ] || my_ts=$now; fi
  for f in "$_LOG"/own-wait/*; do
    [ -e "$f" ] || continue; w=${f##*/}; a=${w%:*}
    if [ -e "$_LOG/$a.exit" ] || [ ! -d "$sd/fab-$a.scope" ]; then rm -f -- "$f"; continue; fi
    read -r wp wf wl < "$f"
    if [ -z "$wl" ] || [ $((now - wl)) -gt 3000000 ]; then rm -f -- "$f"; continue; fi
    [ "$w" = "$ATT:$1" ] && continue
    if [ "$wp" -lt "$prio" ] || { [ "$wp" -eq "$prio" ] && { [ "$wf" -lt "$my_ts" ] || { [ "$wf" -eq "$my_ts" ] && [ "$w" \< "$ATT:$1" ]; }; }; }; then ahead=1; fi
  done
  if [ $((held + _OWN_N)) -gt "$_OWN_MAX" ]; then _own_busy "timing tests here hold $held core(s) of job.own_cores_max $_OWN_MAX, and this one asks $_OWN_N"; return; fi
  if [ $((held + _OWN_N)) -ge "$tot" ]; then _own_busy "timing tests here hold $held of $tot core(s), leaving no spare core for this one"; return; fi
  if [ "$ahead" = 1 ]; then _own_busy "waiting for an earlier or higher-priority timing test"; return; fi
  rm -f -- "$mine"
  if [ "$n" -lt "$_OWN_N" ]; then _OS="none $n whole core(s) are free of $_OWN_N, and another slice is bound to $theirs"; return; fi
  _own_fold $(printf '%s\n' "${pick[@]}" | sort -n); s=$_OF
  printf '%s %s\n' "$s" "${EPOCHREALTIME/[.,]/}" > "$_LOG/own/$ATT:$1"
  if _own_apply ""; then _OS="cpus $s"; else rm -f -- "$_LOG/own/$ATT:$1"; _own_apply ""; _OS="none systemd did not put the other jobs' AllowedCPUs in force (does the user manager need a daemon-reexec?)"; fi
}
_own_give() { # $1 id, $2 the milliseconds of CPU it used, $3 of wall (what a step that got no cores is told by)
  local l t; { read -r l t < "$_LOG/own/$ATT:$1"; } 2>/dev/null || { [ "$3" -le 0 ] || _own_did timed-test "$3" 0 "$2"; return 0; }
  rm -f -- "$_LOG/own/$ATT:$1"
  _own_apply "" || echo "fabd-node: NOTE: own cores: not every job here is back on CPUs $l yet; the jobs here look again within $_OWN_LOOK s"
  t=$(( (${EPOCHREALTIME/[.,]/} - t) / 1000 )); _own_expand "$l"
  _own_did timed-test "$t" $((${#_OE[@]} * t)) "$2"
  awk -v c="$l" -v n="${#_OE[@]}" -v t="$t" -v u="$2" 'BEGIN { i = n * t - u; if (i < 0) i = 0; printf "fabd-node: own cores: CPUs %s held %.3f s by one timing test, which used %.3f CPU-s: %.3f thread-s idle\n", c, t / 1000, u / 1000, i / 1000 }'
}
_own_did() { # $1 a step's kind, $2 its wall, $3 the CPU time it held for itself, $4 what it used, all milliseconds
  [ "${_OWN_DID:=0}" -lt 4096 ] || return 0; _OWN_DID=$((_OWN_DID + 1)); printf '%s %s %s %s\n' "$1" "$2" "$3" "$4" >> "${_RUN:-$_LOG}/$ATT.kinds"
}
# Past 30 s without the lock it goes on and says so: a look that waits for a stuck neighbour would leave cores held for nobody.
_own_lock() { exec 9>>"$_LOG/gate-hold.lock"; "$_GH_LOCK" -w 30 9 2>/dev/null || echo "fabd-node: NOTE: own cores moved without gate-hold.lock"; }
_own_watch() { # $1 the job's scope, $2 its launcher: once the scope is up it is off the cores held, whoever took them meanwhile;
  # then a look at every unit each _OWN_LOOK s, and one after the scope went. It outlives a runner killed outright.
  while [ ! -d "$1" ]; do kill -0 "$2" 2>/dev/null || return 0; _fab_nap 0.1; done
  while :; do
    [ ! -d "$_LOG/own" ] || { _own_lock; _own_apply ""; exec 9>&-; }
    [ -d "$1" ] || return 0
    _fab_nap "$_OWN_LOOK"
  done
}
_own_door() { # $1 the job's room, $2 its FIFO, $3 the fd the run holds it on: "take ID [WAIT]", "give ID CPU_MS WALL_MS", "drop ID" and "did KIND WALL_MS CPU_MS", one a line
  local LC_ALL=C _d _w _i _m _u _t _p _l=
  _d=$(_fab_room_dir "$1") || return 1
  while [ "$1" -ef "$_d" ] && [ -p "$2" ] && [ "$2" -ef "/proc/$BASHPID/fd/$3" ]; do
    # A timeout can fall inside a line: what it read is kept for the next read.
    _p=; IFS= read -r -t 5 -n 64 -u "$3" _p || { _l=$_l$_p; continue; }
    IFS=' ' read -r _w _i _m _u <<< "$_l$_p"; _l=
    [ "$_w" != end ] || return 0
    if [ "$_w" = did ]; then
      case "$_i" in ''|*[!a-z0-9-]*) continue;; esac; case "$_m$_u" in ''|*[!0-9]*) continue;; esac
      [ -n "$_m" ] && [ -n "$_u" ] && [ "${#_i}" -le 32 ] && [ "${#_m}" -le 10 ] && [ "${#_u}" -le 10 ] && _own_did "$_i" "$_m" 0 "$_u"; continue
    fi
    case "$_i" in ''|*[!0-9]*|??????????*) continue;; esac; case "$_m" in *[!0-9]*|??????????*|'') _m=0;; esac; case "$_u" in *[!0-9]*|??????????*|'') _u=0;; esac
    _OS=
    case "$_w" in
      take) _own_lock; _own_take "$_i" "$_m"; exec 9>&-
        _t="$_d/own.tmp.$RANDOM$RANDOM"  # made new and renamed, never written through a name the job left in its room
        ( set -C; printf '%s\n' "$_OS" > "$_t" ) 2>/dev/null && mv -f -T -- "$_t" "$_d/own.said.$_i" 2>/dev/null;;
      give) _own_lock; rm -f -- "$_LOG/own-wait/$ATT:$_i"; _own_give "$_i" "$_m" "$_u"; exec 9>&-;;
      drop) _own_lock; rm -f -- "$_LOG/own-wait/$ATT:$_i"; exec 9>&-;;
    esac
  done
  return 1  # the room or the FIFO is not this run's any more, and what is left in it goes unread
}
_own_open() { # the door, for a job the hub gave _OWN_N: exports FAB_OWN_CORES, the job's side of it
  _own_not FAB_OWN_CORES FAB_OWN_CORES_WAIT_S; OFD=; OPID=
  # A scope in the ordinary slice (job.gate_isolation on, no gate) goes where that slice goes: it can hold nothing apart.
  [ -n "$_OWN_N" ] && { [ -z "$ISO" ] || [ -n "$GATE" ]; } || return 0
  rm -f -- "$SCRATCH/own" "$SCRATCH/own-cores"; mkfifo -m 600 -- "$SCRATCH/own" 2>/dev/null && exec {OFD}<>"$SCRATCH/own" || { OFD=; return 0; }
  { printf '#!/bin/bash\nlook=%s\n' "$_OWN_LOOK"; cat <<'_OWN_EOF'; } > "$SCRATCH/own-cores"
# take PID: whole cores of its own for PID and what it starts, until give PID. A take that gets none says why; PID runs on.
# did KIND WALL_MS CPU_MS: what a step on shared cores cost.
d=${0%/*}
say() { # one line to the door. A write to a FIFO nobody reads waits for ever, and the step with it: after look s the FIFO goes, so no later one waits
  [ -p "$d/own" ] || return 1
  local p i; printf '%s\n' "$*" > "$d/own" 2>/dev/null & p=$!
  for ((i = 0; i < look * 50; i++)); do kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null; return; }; sleep 0.02; done
  rm -f -- "$d/own"; { kill -9 "$p"; wait "$p"; } 2>/dev/null; return 1
}
[ "$1" != did ] || { say "$@"; exit 0; }
case "$2" in ''|*[!0-9]*) echo "usage: own-cores take|give PID" >&2; exit 2;; esac
case "$1" in
  take) end=$((SECONDS + ${FAB_OWN_CORES_WAIT_S:-0}))
    while :; do
      rm -f -- "$d/own.said.$2"; say take "$2" "$((SECONDS < end ? 1 : 0))" || { w=none l="nobody reads the job's door"; break; }
      for ((i = 0; i < 200; i++)); do [ -e "$d/own.said.$2" ] && break; sleep 0.02; done
      if [ ! -e "$d/own.said.$2" ]; then w=none l="no answer within 4 s"; say give "$2" 0 0; break; fi
      read -r w l < "$d/own.said.$2"
      [ "$w" = busy ] && [ "$SECONDS" -lt "$end" ] || break; sleep 0.2
    done
    [ "$w" = cpus ] || say drop "$2"
    if [ "$w" = cpus ]; then
      if taskset -pc "$l" "$2" > /dev/null; then echo "own-cores: runs on CPUs $l alone"; else say give "$2" 0 0; echo "own-cores: no own cores: taskset refused CPUs $l"; fi
    else echo "own-cores: no own cores: $l"; fi;;
  give) u=0; if read -r s < "/proc/$2/stat"; then set -- "$1" "$2" "${3:-0}" ${s##*) }; u=$(( (${15} + ${16} + ${17} + ${18}) * 1000 / $(getconf CLK_TCK) )); fi
    say give "$2" "$u" "${3:-0}";;
esac 2>&1
exit 0
_OWN_EOF
  chmod 700 -- "$SCRATCH/own-cores"; _own FAB_OWN_CORES="$SCRATCH/own-cores" FAB_OWN_CORES_WAIT_S="$_OWN_WAIT"
}
_own_end() { # the payload is over: no door, and none of its holds
  [ -n "$OFD" ] || return 0
  if [ -n "$OPID" ]; then  # a give still in the FIFO is counted first, a line the job left open is closed
    # The run holds the FIFO's reading end too, so a write to a full one whose door is gone never fails: it waits for ever,
    # and the job's exit with it. So the word is written beside, and a door that still runs has _OWN_LOOK s to come to it.
    local word late rc
    { [ -n "$WTFD" ] && exec {WTFD}>&-; printf '\nend\n' >&"$OFD"; } </dev/null 2>/dev/null & word=$!
    { [ -n "$WTFD" ] && exec {WTFD}>&-; _fab_nap "$_OWN_LOOK"; kill -9 "$OPID"; } </dev/null >/dev/null 2>&1 & late=$!
    { wait "$OPID"; rc=$?; kill -9 "$word" "$late"; wait "$word" "$late"; } 2>/dev/null
    [ "$rc" = 0 ] || echo "fabd-node: NOTE: own cores: the job's door ended before it had read all its steps said; their cost may be missing"
  fi
  exec {OFD}>&-; _own_lock; rm -f -- "$_LOG"/own-wait/"$ATT":*
  _own_apply "$ATT" || echo "fabd-node: NOTE: own cores: not every job here has back what this one held; the jobs here look again within $_OWN_LOOK s"
  exec 9>&-
  [ -s "${_RUN:-$_LOG}/$ATT.kinds" ] || return 0  # one word, a kind at a time: kind:steps:wall:held:used
  local s; s=$(awk 'NF == 4 && ($1 in n || k < 16) { if (!($1 in n)) o[++k] = $1; n[$1]++; w[$1] += $2; h[$1] += $3; u[$1] += $4 }
    END { for (i = 1; i <= k; i++) printf "%s%s:%d:%.0f:%.0f:%.0f", (i > 1 ? "," : ""), o[i], n[o[i]], w[o[i]], h[o[i]], u[o[i]] }' "${_RUN:-$_LOG}/$ATT.kinds")
  printf '%s\n' "$s" > "${_RUN:-$_LOG}/$ATT.kinds"
}
"#;

/// The hub's side of a booking's fixed cores, after GATE_HOLD_SH and OWN_CORES_SH: `take KEY CORES UNTIL ISO SLICE` answers
/// "BOOKED LIST" (asked again, the same list) or "NOT BOOKED WHY" and changes nothing; `give KEY 0 0 ISO SLICE` answers
/// "GAVE LIST HELD_MS USED_MS", what they cost and how much of it anybody used, or "GAVE" where it finds none.
pub(crate) const BOOK_CORES_SH: &str = r#"
ACT="$1"; ATT="book-$2"; N="$3"; UNTIL="$4"; ISO="$5"; SLICE="$6"; _LOG="$HOME/fab/logs"; _OWN_LOOK=60; umask 077
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"; export XDG_RUNTIME_DIR
case "$2" in ''|*[!A-Za-z0-9_-]*) exit 2;; esac; case "$N$UNTIL" in ''|*[!0-9]*) exit 2;; esac
_book_busy() { # $1 a CPU list: the milliseconds its CPUs were busy since the boot
  _own_expand "$1"; awk -v l=" ${_OE[*]} " -v hz="$(getconf CLK_TCK)" '/^cpu[0-9]/ && index(l, " " substr($1, 4) " ") { b += $2 + $3 + $4 + $7 + $8 + $9 } END { printf "%.0f", b * 1000 / hz }' "${FABD_PROC_ROOT:-/proc}/stat"
}
_book_size() { # "SIZE CPUS CORES": the whole cores that cover N CPUs here, whoever holds them now
  local s held=0 tot=0 n=0 theirs=0 cpus; local -A _OH _OT; local -a all pick
  _own_can "$(_gh_dir "$SLICE")" || { echo "NOT BOOKED this node hands fab's login no cpuset controller"; return; }
  _own_expand "$(_gh_cpus)"; all=("${_OE[@]}"); _own_pick "$N" cpus
  if [ "${#pick[@]}" -ge "$N" ] && [ "$n" -lt "$tot" ]; then echo "SIZE ${#pick[@]} $n"; return; fi
  cpus=${#all[@]}
  echo "NOT BOOKED it has $cpus CPUs on $tot whole cores and fab keeps one core: at most $((cpus - cpus / tot)) CPUs"
}
_book_take() {
  local sd s held=0 tot=0 n=0 theirs=0; local -A _OH _OT; local -a all pick
  sd=$(_gh_dir "$SLICE"); _own_can "$sd" || { echo "NOT BOOKED this node hands fab's login no cpuset controller"; return; }
  mkdir -p "$_LOG/own"; _own_holds ""
  if [ -r "$h" ]; then read -r s _ < "$h"; echo "BOOKED $s"; return; fi
  _own_expand "$(_gh_cpus)"; all=("${_OE[@]}"); _own_theirs; _own_pick "$N"
  [ "$n" -eq "$N" ] && [ $((held + N)) -lt "$tot" ] || { echo "NOT BOOKED $n whole core(s) are free of $N: this node has $tot that no booking holds, timing tests hold $held, another slice is bound to $theirs, and fab keeps one"; return; }
  _own_fold $(printf '%s\n' "${pick[@]}" | sort -n); s=$_OF
  printf '%s %s %s %s\n' "$s" "${EPOCHREALTIME/[.,]/}" "$UNTIL" "$(_book_busy "$s")" > "$h"
  if _own_apply ""; then echo "BOOKED $s"; else rm -f -- "$h"; _own_apply ""; echo "NOT BOOKED systemd did not put the jobs' AllowedCPUs in force (does the user manager need a daemon-reexec?)"; fi
}
_book_give() {
  local l t b used; { read -r l t _ b < "$h"; } 2>/dev/null || { echo GAVE; return; }
  used=$(( $(_book_busy "$l") - b )); rm -f -- "$h"
  _own_apply "" || echo "NOTE not every job here is back on CPUs $l yet; the jobs here look again within a minute"
  echo "GAVE $l $(( (${EPOCHREALTIME/[.,]/} - t) / 1000 )) $used"
}
h="$_LOG/own/$ATT:0"; _own_lock
case "$ACT" in take) _book_take;; give) _book_give;; size) _book_size;; *) exit 2;; esac
"#;

#[cfg(test)]
mod tests {
    use super::OWN_CORES_SH;

    /// A run whose door never ends is a finished job that stays RUNNING with its cores: _own_end waits for it. The door's
    /// first line is cut by a timeout two bytes in; a later read that finds nothing is an end that was lost.
    // danger: stuck: a finished job stays running for good and keeps its cores, memory and warm slot.
    #[test]
    fn the_door_ends_when_its_read_timed_out_inside_a_line() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-own-door-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (key, left, kinds) in [("cut-end", "", ""), ("open-line", "did build 10 20\\ntake", "build:1:10:0:20\n")] {
            let room = root.join(key);
            std::fs::create_dir_all(&room).unwrap();
            let script = format!("{OWN_CORES_SH}\n{}", r#"
                _LOG=$1; ATT=att; cut=; _OWN_LOOK=20; _fab_nap() { sleep "$1"; }
                _fab_room_dir() { printf '%s' "$1"; }; _own_apply() { :; }; _own_lock() { :; }
                read() {
                  [ "$1 $2 $3" = "-r -t 5" ] || { builtin read "$@"; return; }
                  if [ -z "$cut" ]; then builtin read -r -n 2 "${@:6}"; [ -z "${!8}" ] || { cut=1; return 142; }; return 0; fi
                  builtin read -r -t 0.2 "${@:4}" || { echo "the end was lost"; exit 3; }
                }
                mkfifo "$1/own"; exec {OFD}<>"$1/own"; printf "$2" >&"$OFD"
                { _own_door "$1" "$1/own" "$OFD"; echo "the door ended"; } & OPID=$!
                _own_end"#);
            let out = std::process::Command::new("bash").args(["-c", &script, "run"]).arg(&room).arg(left).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "the door ended\n", "{key}: {out:?}");
            assert_eq!(std::fs::read_to_string(room.join("att.kinds")).unwrap_or_default(), kinds, "{key}: {out:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
