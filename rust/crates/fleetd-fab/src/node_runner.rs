
use crate::claim_pool::ClaimPool;
use crate::compiler_use::ScratchTarget;
use crate::engine::{AttemptObservation, AttemptSight, CargoTarget, CpuClaim, DiskObservation, DoorAsk, ExecutionOutput, ExecutionRequest, Executor, LaunchWait, PersistedAttempt, RemoteLogSlice, WallLookup};
use crate::own_cores::{BOOK_CORES_SH, INTERNAL_OWN_CORES_ENV, OWN_CORES_SH};
use crate::probe::{ProbePool, DEFAULT_PROBE_POOL_WORKERS};
use crate::sources::{INPUT_MANIFEST_FORMAT, INPUT_PATH_MAX, validate_input_links};
use crate::store::{NodeRecord, StoreSnapshot};
use crate::{base64_decode_strict, base64_encode, now_ms, ErrorCode, FabConfig, FabError};
use fleetd_infra::child::{bounded, capped};
use fleetd_infra::crypto::{sha256_hex, Sha256Running};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;

pub const WRITTEN_EVERY_S: u64 = 60;
pub const WRITTEN_TIMEOUT_S: u64 = 5;
pub const JOB_MEMORY_EVERY_MS: u64 = 1_000;
const JOB_MEMORY_MIN_SAMPLES: u64 = 3;
pub const DEFAULT_JOB_TMP_MIN_MB: u64 = 4_096;


/// A running attempt's hot-disk reading, for LOOKUP_SH and the observe probe alike: its room and the cargo target it writes (`$L/<key>.target`), each in KiB, one `du` at most every WRITTEN_EVERY_S, cached in `$L/<key>.written` as `<sum> <sampled at> <room> <target|-> <tried at>`.
const WRITTEN_SH: &str = r#"
_ww_us() { local t=${EPOCHREALTIME:-}; REPLY=${t//[!0-9]/}; [ -n "$REPLY" ] || REPLY=$((SECONDS * 1000000)); }
_ww_us; WW_END=$((REPLY + ${WRITTEN_WAIT_MS:-1500} * 1000))
_written() {
  local K="$1" WT=0 TRIED=0 NOW NW RM="$R/hot/jobs/$1"
  WK=; WR=; WTK=; WA=; LB=; TD=; TKIND=room
  # A room on the overflow volume (SPILL_ROOM_SH) is a link to its own directory there; no other link is read.
  if [ -L "$RM" ]; then RM=$(readlink -- "$RM"); case "$RM" in /*/fab-spill/"$K") ;; *) return 0;; esac; fi
  [ -d "$RM" ] || return 0
  [ -r "$L/$K.target" ] && read -r TD < "$L/$K.target" 2>/dev/null
  case "$TD" in "$R/hot/jobs/$K"|"$R/hot/jobs/$K"/*) TD=;; /*) TKIND=other;; *) TD=;; esac
  if [ -n "$TD" ] && [ -r "$L/$K.lease" ]; then
    read -r _ LB < "$L/$K.lease" 2>/dev/null; case "$LB" in ''|*[!0-9]*) LB=;; esac; TKIND=slot
  fi
  NOW=${EPOCHSECONDS:-$(date +%s 2>/dev/null)}
  [ -r "$L/$K.written" ] && read -r WK WT WR WTK TRIED < "$L/$K.written" 2>/dev/null
  case "$WT" in ''|*[!0-9]*) WT=0;; esac
  case "$TRIED" in ''|*[!0-9]*) TRIED=$WT;; esac
  case "$NOW" in ''|*[!0-9]*) NOW=0;; esac
  if [ $((NOW - TRIED)) -ge "$WRITTEN_EVERY_S" ]; then
    printf '%s %s %s %s %s\n' "${WK:--}" "$WT" "${WR:--}" "${WTK:--}" "$NOW" > "$L/$K.written" 2>/dev/null
    local W N
    exec {W}< <(exec 2>/dev/null </dev/null
      NW=$(timeout "$WRITTEN_TIMEOUT_S" du -sxk -- "$RM" ${TD:+"$TD"} | awk -v want=$((1 + (${#TD} > 0))) '{v[NR] = $1; s += $1} END {if (NR == want) print s, v[1], (want > 1 ? v[2] : "-")}')
      [ -z "$NW" ] || { read -r WK WR WTK <<< "$NW"; [ -e "$L/$K.exit" ] || printf '%s %s %s %s %s\n' "$WK" "$NOW" "$WR" "$WTK" "$NOW" > "$L/$K.written"; }
      echo)
    _ww_us; N=$((WW_END - REPLY)); [ "$N" -ge 10000 ] || N=10000
    printf -v N '%d.%06d' $((N / 1000000)) $((N % 1000000))
    read -r -t "$N" -u "$W" _ || :
    exec {W}<&-
    read -r WK WT WR WTK TRIED < "$L/$K.written" 2>/dev/null
  fi
  case "$WK" in ''|*[!0-9]*) WK=; WR=; WTK=; return 0;; esac
  case "$WR" in ''|*[!0-9]*) WR=;; esac
  case "$WTK" in ''|*[!0-9]*) WTK=;; esac
  [ "$WT" -gt 0 ] && WA=$((NOW - WT))
}
"#;

/// What fab reads, as the node login, in a directory a job may write: the file's own directory is entered first and judged by
/// what the kernel says it is, then the name is opened there, no link followed and without waiting. A name checked first and
/// opened after can be made something else, at any step of its path, between the two.
macro_rules! fab_read_sh { () => { r#"_fab_read() {  # prints the regular file $1 when it is inside the directory $2; 1 when it is not, or is no file
  ( d=$(readlink -f -- "$2") && cd -P -- "${1%/*}" && case "$(readlink /proc/self/cwd)/" in "${d%/}"/*) ;; *) exit 1;; esac &&
    [ -f "./${1##*/}" ] && exec dd if="./${1##*/}" iflag=nofollow,nonblock bs=1M status=none ) 2>/dev/null
}
"# }; }
pub(crate) use fab_read_sh;

const LOOKUP_SH_BODY: &str = r#"
BOOT=$(cat /proc/sys/kernel/random/boot_id) || exit 1
printf '%s\n' "$BOOT"
for K in "$@"; do
  L=$HOME/fab/logs
  CL=0; [ -e "$R/claims/$K" ] && CL=1
  E=-; [ -r "$L/$K.exit" ] && read -r E < "$L/$K.exit" 2>/dev/null
  _META=0; declare -A _M=(); _MH=()
  if [ -r "$L/$K.meta" ]; then
    while IFS=' ' read -r -n 8192 _MK _MV; do
      case "$_MK" in
        meta-v1) _META=1;;
        hops) _MH+=("$_MV");;
        ?*) _M["$_MK"]="$_MV";;
      esac
    done < "$L/$K.meta" 2>/dev/null
  fi
  G=; [ -r "$L/$K.cgroup" ] && read -r G < "$L/$K.cgroup" 2>/dev/null
  A=0
  if [ -n "$G" ] && [ -r "$G/cgroup.events" ]; then
    while read -r W1 V; do [ "$W1" = populated ] && [ "$V" = 1 ] && A=1 && break; done 2>/dev/null < "$G/cgroup.events"
  fi
  S=-; [ -r "$L/$K.phase" ] && read -r S < "$L/$K.phase" 2>/dev/null
  EXPECT=
  if [ "$E" = - ] && [ -f "$R/hot/jobs/$K/expect" ]; then
    X=; read -r -n 9 X < <(_fab_read "$R/hot/jobs/$K/expect" "$R/hot/jobs/$K")
    case "$X" in ''|*[!0-9]*|?????????) ;; *) EXPECT="expect-v1 $X ";; esac
  fi
  WRITTEN=
  if [ "$E" = - ] && [ "$A" = 1 ]; then
    _written "$K"
    [ -n "$WK" ] && WRITTEN="written-v1 $WK "
  fi
  MEMUSED=
  if [ "$E" = - ] && [ "$A" = 1 ] && [ -n "$G" ] && _fab_jobmem "$G"; then MEMUSED="memused-v1 $JM "; fi
  M=-; D=-; SCRATCH_TARGET=; HOTDISK=; DOCKER=; SLOT=; COST=; WAITS=; STOPPED=; KINDS=; TMPUSE=; BOXIO=; BOXCPU=; OOM=; INCR=; CARGO=; VIEW=; PIDSMAX=; TARGETRAMFULL=; QUOTA=; CHECKWROTE=; FOLDWROTE=
  if [ "${E:--}" != - ]; then
    # Its command's CPU microseconds as it ended (REMOTE_RUN_SH EXIT_COST_SH): cost-v1 <usec>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[cost]:-}"; elif [ -r "$L/$K.cost" ]; then IFS= read -r -n 64 _V < "$L/$K.cost" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      CU=; EXTRA=; read -r CU EXTRA <<< "$_V"
      case "$CU" in ''|*[!0-9]*|????????????????????*) ;; *) [ -z "$EXTRA" ] && COST="cost-v1 $CU ";; esac
    fi
    # How long its cgroup stood waiting and what it moved on each block device (EXIT_COST_SH _fab_waits):
    # waits-v1 <cpu> <io> <io full> <memory> <memory full> [drives-v1 <maj:min:name:rbytes:wbytes,...>].
    QROW=; QDONE=
    if [ "$_META" = 1 ]; then
      if [ -n "${_M[waits]+set}" ]; then QROW="${_M[waits]}"; [ "${#QROW}" -le 4096 ] && QDONE=1; fi
    elif [ -r "$L/$K.waits" ]; then
      # Only a newline proves the last word complete. At EOF mid-write or past 4096, keep only separated waits.
      IFS= read -r -n 4097 QROW 2>/dev/null < "$L/$K.waits" && [ "${#QROW}" -le 4096 ] && QDONE=1
    fi
    if [ -n "$QROW" ]; then
      read -r Q1 Q2 Q3 Q4 Q5 Q6 QX <<< "$QROW"
      if [ -z "$QDONE" ]; then
        [[ -n "$Q6" || "$QROW" == *' ' ]] || Q5=
        Q6=
      fi
      case "$Q1$Q2$Q3$Q4$Q5" in *[!0-9-]*) ;; *) [ -n "$Q5" ] && [ -z "$QX" ] && WAITS="waits-v1 $Q1 $Q2 $Q3 $Q4 $Q5 ";; esac
      case "$Q6" in ''|-|*[!A-Za-z0-9_:,-]*) ;; *) [ -z "$WAITS" ] || WAITS="${WAITS}drives-v1 $Q6 ";; esac
    fi
    # What its containers moved (JOB_MEM_SH _fab_boxio_put): boxio-v1 <read> <not seen> <drives|->.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[boxio]:-}"; elif [ -r "$L/$K.boxio" ]; then IFS= read -r -n 4096 _V < "$L/$K.boxio" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      XR=; XM=; XD=; XX=; read -r XR XM XD XX <<< "$_V"
      case "$XR:$XM" in :*|*:|*[!0-9:]*) ;; *)
        case "$XD" in ''|*[!A-Za-z0-9_:,-]*) ;; *) [ -z "$XX" ] && BOXIO="boxio-v1 $XR $XM $XD ";; esac;;
      esac
    fi
    # What its containers used of CPU (JOB_MEM_SH _fab_boxcpu): boxend-v1 <usec> <1 when one did not read>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[boxcpu]:-}"; elif [ -r "$L/$K.boxcpu" ]; then IFS= read -r -n 64 _V < "$L/$K.boxcpu" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      XU=; XL=; XX=; read -r XU XL XX <<< "$_V"
      case "$XU:$XL" in :*|*:|*[!0-9:]*|????????????????????*) ;; *) [ -z "$XX" ] && BOXCPU="boxend-v1 $XU $XL ";; esac
    fi
    _V=; if [ "$_META" = 1 ]; then _V="${_M[resources]:-}"; elif [ -r "$L/$K.resources" ]; then IFS= read -r -n 64 _V < "$L/$K.resources" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      EXTRA=; read -r M D EXTRA <<< "$_V"
      [ -z "$EXTRA" ] || { M=-; D=-; }
      case "$M" in ''|*[!0-9]*) M=-;; esac
      case "$D" in ''|*[!0-9]*) D=-;; esac
    fi
    # A guard of the box stopped this job to save the box, and said so before it did: stopped-v1 <guard> <bytes held>.
    if [ -r "$L/$K.stopped" ]; then
      PB=; PH=; EXTRA=; read -r -n 128 PB PH EXTRA < "$L/$K.stopped" 2>/dev/null
      case "$PB" in ''|*[!A-Za-z0-9._-]*) PB=;; esac
      case "$PH" in ''|*[!0-9]*|????????????????????*) PB=;; esac
      [ -n "$PB" ] && [ -z "$EXTRA" ] && STOPPED="stopped-v1 $PB $PH "
    fi
    # What each kind of step in it cost, as its node counted them (own_cores.rs _own_end): kinds-v1 <kind:steps:wall:held:used,...>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[kinds]:-}"; elif [ -r "$L/$K.kinds" ]; then IFS= read -r -n 1500 _V < "$L/$K.kinds" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      KW=; EXTRA=; read -r KW EXTRA <<< "$_V"
      case "$KW" in ''|*[!a-z0-9:,-]*) ;; *) [ -z "$EXTRA" ] && KINDS="kinds-v1 $KW ";; esac
    fi
    if [ "$_META" = 0 ] && [ -r "$L/$K.hops" ]; then
      while IFS= read -r -n 256 _HL; do _MH+=("$_HL"); done < "$L/$K.hops" 2>/dev/null
    fi
    if [ "${#_MH[@]}" -gt 0 ]; then
      ST=; SEEN=0; H=0
      for _HL in "${_MH[@]}"; do
        H=$((H + 1)); [ "$H" -le 32 ] || { ST=; break; }
        NAME=; STAMP=; EXTRA=; read -r NAME STAMP EXTRA <<< "$_HL"
        case "$NAME" in
          scratch-cold-room|scratch-leased-slot)
            [ "$SEEN" = 0 ] && [ -z "$EXTRA" ] || { ST=; break; }
            SEEN=1
            case "$STAMP" in ''|*[!0-9.]*|.*|*.|*.*.*) ST=;; *) ST=${NAME#scratch-};; esac;;
        esac
      done
      [ -z "$ST" ] || SCRATCH_TARGET="scratch-target-v1 $ST "
    fi
    _V=; if [ "$_META" = 1 ]; then _V="${_M[hotdisk]:-}"; elif [ -r "$L/$K.hotdisk" ]; then IFS= read -r -n 64 _V < "$L/$K.hotdisk" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      HF=; HS=; HX=; read -r HF HS HX <<< "$_V"
      case "$HF:$HS" in :*|*:|*[!0-9:]*) ;; *)
        [ -z "$HX" ] && [ "${#HF}" -le 19 ] && [ "${#HS}" -le 19 ] && HOTDISK="hotdisk-v1 $HF $HS ";;
      esac
    fi
    # The warm slot this job leased (REMOTE_RUN_SH _ct_finish): slot-v2 <n> <bytes as leased> <bytes at exit> <kept|emptied|->,
    # both after the release sweep (the lease less what it swept).
    _V=; if [ "$_META" = 1 ]; then _V="${_M[slot]:-}"; elif [ -r "$L/$K.slot" ]; then IFS= read -r -n 128 _V < "$L/$K.slot" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      SN=; SL=; SE=; SO=; SX=; read -r SN SL SE SO SX <<< "$_V"
      case "$SN" in ''|*[!0-9]*) SN=;; esac
      case "$SL" in -) ;; ''|*[!0-9]*|????????????????????*) SN=;; esac
      case "$SE" in -) ;; ''|*[!0-9]*|????????????????????*) SN=;; esac
      case "$SO" in kept|emptied|-) ;; *) SN=;; esac
      [ -n "$SN" ] && [ -z "$SX" ] && SLOT="slot-v2 $SN $SL $SE $SO "
    fi
    # Its RAM tmp (REMOTE_RUN_SH _fab_tmp_end): tmp-v1 <most bytes held> <its size> <1 when it filled>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[tmpuse]:-}"; elif [ -r "$L/$K.tmpuse" ]; then IFS= read -r -n 64 _V < "$L/$K.tmpuse" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      TP=; TS=; TF=; TX=; read -r TP TS TF TX <<< "$_V"
      case "$TP:$TS" in :*|*:|*[!0-9:]*) ;; *)
        [ -z "$TX" ] && [ "${#TP}" -le 19 ] && [ "${#TS}" -le 19 ] && case "$TF" in 0|1) TMPUSE="tmp-v1 $TP $TS $TF ";; esac;;
      esac
    fi
    # It compiled incrementally (REMOTE_RUN_SH _ct_incremental).
    if [ "$_META" = 1 ]; then [ -z "${_M[incremental]:-}" ] || INCR="incremental-v1 1 "; else [ ! -e "$L/$K.incremental" ] || INCR="incremental-v1 1 "; fi
    # Whether cargo used the build folder it was given (REMOTE_RUN_SH _ct_cargo_ran): cargo-v1 <1|0>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[cargo]:-}"; elif [ -r "$L/$K.cargo" ]; then IFS= read -r -n 8 _V < "$L/$K.cargo" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      CR=; read -r CR <<< "$_V"; case "$CR" in 0|1) CARGO="cargo-v1 $CR ";; esac
    fi
    # The kernel killed a process of it for memory (REMOTE_RUN_SH _fab_oom_end): oom-v1 <the limit met> <its bytes>
    # <the biggest user> <its bytes> <the job's own most bytes>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[oomkill]:-}"; elif [ -r "$L/$K.oomkill" ]; then IFS= read -r -n 512 _V < "$L/$K.oomkill" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      OL=; OM=; OU=; OB=; OH=; OX=; read -r OL OM OU OB OH OX <<< "$_V"
      case "$OL:$OU" in :*|*:|*[!A-Za-z0-9:@._-]*) ;; *)
        case "$OM:$OB:$OH" in :*|*:|*::*|*[!0-9:]*|????????????????????????????????????????????????????????????*) ;; *) [ -z "$OX" ] && OOM="oom-v1 $OL $OM $OU $OB $OH ";; esac;;
      esac
    fi
    # What it used of its node outside its list (job_view.pl, job.view report): view-v1 <used> <watched> <not watched> <paths|->.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[view]:-}"; elif [ -r "$L/$K.view" ]; then IFS= read -r -n 1500 _V < "$L/$K.view" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      VU=; VW=; VB=; VP=; VX=; read -r VU VW VB VP VX <<< "$_V"
      case "$VU:$VW:$VB" in :*|*:|*::*|*[!0-9:]*|????????????????????????*) ;; *)
        case "$VP" in ''|*[!A-Za-z0-9._/+@:,?-]*) ;; *) [ -z "$VX" ] && VIEW="view-v1 $VU $VW $VB $VP ";; esac;;
      esac
    fi
    # The job's cgroup met its task bound (REMOTE_RUN_SH _fab_pids_end): pidsmax-v1 <limit> <events>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[pidsmax]:-}"; elif [ -r "$L/$K.pidsmax" ]; then IFS= read -r -n 64 _V < "$L/$K.pidsmax" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      PL=; PE=; PX=; read -r PL PE PX <<< "$_V"
      case "$PL:$PE" in :*|*:|*[!0-9:]*) ;; *)
        [ -z "$PX" ] && [ "${#PL}" -le 19 ] && [ "${#PE}" -le 19 ] && [ "$PE" -gt 0 ] && PIDSMAX="pidsmax-v1 $PL $PE ";;
      esac
    fi
    # The job's RAM-backed warm target filled mid-build (REMOTE_RUN_SH _fab_target_ram_end), 1 or 2, or it took its prepared
    # packages away (3, _pkg_end), or it was lent none and installed none (4): targetramfull-v1 <1|2|3|4>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[targetramfull]:-}"; elif [ -r "$L/$K.targetramfull" ]; then IFS= read -r -n 8 _V < "$L/$K.targetramfull" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      TRF=; read -r TRF <<< "$_V"
      case "$TRF" in 1|2|3|4) TARGETRAMFULL="targetramfull-v1 $TRF ";; esac
    fi
    # Per-attempt hot-volume group quota reading (REMOTE_RUN_SH _fab_quota_end): quota-v1 <mode> <gid> <claim> <limit> <used> <over> <edquot>.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[quota]:-}"; elif [ -r "$L/$K.quota" ]; then IFS= read -r -n 128 _V < "$L/$K.quota" 2>/dev/null; fi
    if [ -n "$_V" ]; then
      QM=; QG=; QC=; QL=; QU=; QO=; QE=; QX=
      read -r QM QG QC QL QU QO QE QX <<< "$_V"
      case "$QM" in observe|enforce)
        case "$QG:$QC:$QL:$QU:$QO:$QE" in :*|*:|*::*|*[!0-9:]*) ;; *)
          [ -z "$QX" ] && QUOTA="quota-v1 $QM $QG $QC $QL $QU $QO $QE ";;
        esac;;
      esac
    fi
    if [ -e "$L/$K.docker" ]; then
      DR=; DB=; EXTRA=; read -r -n 64 DR DB EXTRA < "$L/$K.docker" 2>/dev/null
      case "$DR" in ''|*[!0-9]*) DR=-;; esac
      case "$DB" in ''|*[!0-9]*) DB=-;; esac
      [ -z "$EXTRA" ] || { DR=-; DB=-; }
      DOCKER="docker-v1 $DR $DB "
    elif [ -e "$R/hot/jobs/$K/docker-witness" ]; then
      DOCKER="docker-v1 - - "
    fi
    # What the checkout Fab wrote for this job (CHECKOUT_WT_SH _wrote): write_bytes less cancelled_write_bytes of the
    # shell that made it, carried beside the run's own files (.checkwrote, packed at exit). A room on a file system in
    # memory reads 0, which is right; an unreadable /proc, or a job whose node read none, says nothing (CHECKWROTE stays
    # empty), never 0.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[checkwrote]:-}"; elif [ -r "$L/$K.checkwrote" ]; then IFS= read -r -n 32 _V < "$L/$K.checkwrote" 2>/dev/null; fi
    case "$_V" in ''|*[!0-9]*) ;; *) CHECKWROTE="checkoutwrote-v1 $_V ";; esac
    # What _lay_fold wrote when this filler's layer was laid into the project's next shared folder (_cb_next), carried
    # beside the run's own files (.foldwrote, packed at exit). 0 where the hot folder is a file system in memory, which
    # is right; nothing where no folder was made (FOLDWROTE stays empty), never 0.
    _V=; if [ "$_META" = 1 ]; then _V="${_M[foldwrote]:-}"; elif [ -r "$L/$K.foldwrote" ]; then IFS= read -r -n 32 _V < "$L/$K.foldwrote" 2>/dev/null; fi
    case "$_V" in ''|*[!0-9]*) ;; *) FOLDWROTE="foldwrote-v1 $_V ";; esac
  fi
  Y=-; [ -r "$L/$K.python" ] && read -r Y < "$L/$K.python" 2>/dev/null
  printf '%s %s %s %s %s %s 0 0 0 - - - lifecycle-v1 - - resources-v1 %s %s absence-v1 0 %s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s%s\n' \
    "$K" "$CL" "${E:--}" "${G:--}" "$A" "${S:--}" "$M" "$D" "$DOCKER" "$EXPECT" "$WRITTEN" "$MEMUSED" "$SCRATCH_TARGET" "$HOTDISK" "$SLOT" "$COST" "$WAITS" "$BOXIO" "$BOXCPU" "$STOPPED" "$KINDS" "$TMPUSE" "$OOM" "$INCR" "$CARGO" "$VIEW" "$PIDSMAX" "$TARGETRAMFULL" "$QUOTA" "$CHECKWROTE" "$FOLDWROTE" "${Y:--}"
done
"#;

/// A job's own memory, read the one way by LOOKUP_SH's live `memused-v1` and by the run's sampler (the shell twin
/// of `job_memory_bytes`): `_fab_jobmem <cgroup>` sets JM to its memory.current less memory.stat `file`, clamped at
/// 0, so neither the page cache nor the tmpfs (shmem is in `file`) the scope is charged for counts; 1 and no JM
/// when unread. `_fab_memjob <cgroup> <record> <pid> <every ms>` samples it while the pid lives and keeps `<peak>
/// <count>` in the record (`.memjob`); a TERM ends it between writes, never inside one. With a fifth word, a record
/// too, and the size of the job's RAM tmp in MB, it keeps there `<most> <now>` of what that tmp holds.
/// `_fab_tmpheld <cgroup> <MB>` reads TH from the tmp itself, the tmpfs of that size a process of the job sees (TP
/// keeps where).
const JOB_MEM_SH: &str = r#"
_fab_jobmem() {
  local X= FB= W1 V
  JM=; JS=
  [ -r "$1/memory.current" ] && [ -r "$1/memory.stat" ] || return 1
  read -r -n 21 X 2>/dev/null < "$1/memory.current"
  # Drain stat files as in _fab_cost: if a cgroup vanishes, bash can feed unread lines to the next sample.
  while read -r W1 V; do case "$W1" in file) FB=$V;; shmem) JS=$V;; esac; done 2>/dev/null < "$1/memory.stat"
  case "$X" in ''|*[!0-9]*|????????????????????*) return 1;; esac
  case "$FB" in ''|*[!0-9]*|????????????????????*) return 1;; esac
  if [ "$X" -gt "$FB" ]; then JM=$((X - FB)); else JM=0; fi
}
_fab_tmpheld() {
  local P X M R K=$(( ${2:-0} * 1024 )) PR="${FABD_PROC_ROOT:-/proc}" B= F= S=
  TH=
  [ "$K" -gt 0 ] || return 1
  if [ -z "$TP" ] || [ ! -d "$TP" ]; then
    TP=
    while read -r P; do
      while read -r _ _ _ X M _ R; do
        case "$X $R" in "/ "*"- tmpfs "*"size=${K}k"*) TP=$PR/$P/root$M; break 2;; esac
      done < "$PR/$P/mountinfo"
    done < "$1/cgroup.procs"
  fi 2>/dev/null
  [ -n "$TP" ] && read -r B F S < <(stat -f -c '%b %f %S' -- "$TP" 2>/dev/null) || return 1
  case "$B:$F:$S" in :*|*:|*::*|*[!0-9:]*) return 1;; esac
  TH=$(( (B - F) * S ))
}
# The running containers this attempt's docker producer labelled (SANDBOX_SH, `run` and `create`), a cgroup folder a line;
# 1 when they cannot be listed whole. The one finder: the observe probe and the run's sampler read these folders.
_fab_boxes() {
  local IDS P C
  IDS=$(timeout 5 docker ps -q --no-trunc --filter "label=fab.attempt=$1" 2>/dev/null) || return 1
  [ -n "$IDS" ] || return 0
  IDS=$(timeout 5 docker inspect -f '{{.State.Pid}}' $IDS 2>/dev/null) || return 1
  for P in $IDS; do
    C=$(sed -n 's/^0:://p' "${FABD_PROC_ROOT:-/proc}/$P/cgroup" 2>/dev/null); [ -n "$C" ] || return 1
    printf '%s\n' "${FABD_CGROUP_ROOT:-/sys/fs/cgroup}$C"
  done
}
# What the containers of those folders hold, each read as the job's own is: sets BM; 1 and no BM when one that still
# stands cannot be read.
_fab_boxmem() {
  local D S=0 JM= JS=
  BM=
  for D in $1; do
    if _fab_jobmem "$D"; then S=$((S + JM)); elif [ -d "$D" ]; then return 1; fi
  done
  BM=$S
}
# What the containers of folders $1 moved on each block device, kept in _fab_memjob's own tables so a container that
# ended stays counted at its last look: IR/IW the last counters of one folder and device, IBR/IBW what it had counted
# before a restart reset them, IC the containers ever read. IMOVED=1 when a counter or a container is new.
_fab_boxio() {
  local D K V T R W X
  for D in $1; do
    [ -r "$D/io.stat" ] || continue
    [ -n "${IC[$D]:-}" ] || { IC[$D]=1; IMOVED=1; }
    while read -r K V; do
      R=0; W=0
      for T in $V; do case "$T" in rbytes=*) R=${T#*=};; wbytes=*) W=${T#*=};; esac; done
      case "$R$W" in *[!0-9]*) continue;; esac
      X="$D $K"
      [ "$R:$W" != "${IR[$X]:-}:${IW[$X]:-}" ] || continue
      if [ "$R" -lt "${IR[$X]:-0}" ] || [ "$W" -lt "${IW[$X]:-0}" ]; then
        IBR[$X]=$(( ${IBR[$X]:-0} + ${IR[$X]:-0} )); IBW[$X]=$(( ${IBW[$X]:-0} + ${IW[$X]:-0} ))
      fi
      IR[$X]=$R; IW[$X]=$W; IMOVED=1
    done 2>/dev/null < "$D/io.stat"
  done
}
# The CPU the containers of folders $1 have used, in CREC: "<usec> <1 when one that stood did not read at its last look>",
# nothing before one is listed. Kept in _fab_memjob's own tables: a folder once listed is read until it goes, whatever a later
# list says, so one that ended stays counted at its last look. CC its last counter, CB what a restart reset, CF unread.
_fab_boxcpu() {
  local D K V U= X=0
  for D in $1 "${!CC[@]}"; do
    [ -d "$D" ] || continue
    U=
    while read -r K V; do [ "$K" != usage_usec ] || U=$V; done 2>/dev/null < "$D/cpu.stat"
    case "$U" in ''|*[!0-9]*) [ ! -d "$D" ] || { CF[$D]=1; CC[$D]=${CC[$D]:-0}; }; continue;; esac
    [ "$U" -ge "${CC[$D]:-0}" ] || CB[$D]=$(( ${CB[$D]:-0} + ${CC[$D]} ))
    CC[$D]=$U; CF[$D]=0
  done
  CREC=; [ "${#CC[@]}" != 0 ] || return 0
  U=0; for D in "${!CC[@]}"; do U=$(( U + ${CC[$D]} + ${CB[$D]:-0} )); [ "${CF[$D]}" = 0 ] || X=1; done
  CREC="$U $X"
}
# Those tables as a record in IREC: "<containers read> <launches no look saw> <maj:min:name:rbytes:wbytes,...|->". $1 the
# witness's words and $2 1 once a list could not be read: a `run` beyond the containers read, a compose or an image build
# (their containers carry no label) is work not seen.
_fab_boxio_put() {
  local X K D= L NM RUNS=0 MISS=0
  local -A SR=() SW=()
  for X in "${!IW[@]}"; do
    K=${X##* }
    SR[$K]=$(( ${SR[$K]:-0} + ${IR[$X]} + ${IBR[$X]:-0} )); SW[$K]=$(( ${SW[$K]:-0} + ${IW[$X]} + ${IBW[$X]:-0} ))
  done
  for K in "${!SW[@]}"; do _fab_devname "$K"; D="$D${D:+,}$K:$NM:${SR[$K]}:${SW[$K]}"; done
  for L in $1; do case "$L" in run) RUNS=$((RUNS + 1));; start) ;; *) MISS=$((MISS + 1));; esac; done
  [ "$RUNS" -le "${#IC[@]}" ] || MISS=$((MISS + RUNS - ${#IC[@]}))
  [ "$2" = 0 ] || [ "$MISS" -gt 0 ] || MISS=1
  IREC="${#IC[@]} $MISS ${D:--}"
}
_fab_memjob() {
  local -A IR=() IW=() IBR=() IBW=() IC=() CC=() CB=() CF=()
  local IMOVED=0 IQ=0 IN= IREC= CREC= CL=
  local P=0 N=0 T=0 TP= TH= L= PK= PV= PM=0 BP=0 BU=0 BT=0 BN= BS=0 BL= BD= BM= CP= S="$(( $4 / 1000 )).$(printf '%03d' $(( $4 % 1000 )))"
  trap 'exit 0' TERM
  while kill -0 "$3" 2>/dev/null; do
    if _fab_jobmem "$1"; then
      N=$((N + 1)); [ "$JM" -gt "$P" ] && P=$JM
      printf '%s %s\n' "$P" "$N" > "$2" 2>/dev/null
      # What its containers hold beside it, once its room holds the docker witness $8, in a record of its own, `<most of both at once> <1 once unread>`: .memjob stays the job's scope alone, which
      # the out-of-memory word and its requeue judge by. They are read every time and listed every 5 s, and for the 30 s after
      # a launch each time while the list is empty: the witness is written before docker starts the container.
      if [ -n "${8:-}" ] && [ -e "$8" ]; then
        mapfile -t BL < "$8"
        [ "${#BL[@]}" = "$BN" ] || { BN=${#BL[@]}; BS=$((SECONDS + 30)); BT=0; }
        if [ "$SECONDS" -ge "$BT" ] || { [ -z "$BD" ] && [ "$SECONDS" -lt "$BS" ]; }; then BD=$(_fab_boxes "$9") || BD='?'; BT=$((SECONDS + 5)); fi
        if [ "$BD" != '?' ] && _fab_boxmem "$BD"; then [ "$((JM + BM))" -le "$BP" ] || BP=$((JM + BM)); else BU=1; fi
        printf '%s %s\n' "$BP" "$BU" > "${2%.memjob}.boxpeak" 2>/dev/null
        if [ "$BD" = '?' ]; then IQ=1; else _fab_boxio "$BD"; fi
        _fab_boxcpu "${BD#\?}"; CP=${10:-${2%.memjob}.boxio}
        [ "$CREC" = "$CL" ] || { CL=$CREC; printf '%s\n' "$CREC" > "${CP%.boxio}.boxcpu" 2>/dev/null; }
        if [ "$IMOVED" = 1 ] || [ "${#BL[@]}:$IQ" != "$IN" ]; then
          IMOVED=0; IN="${#BL[@]}:$IQ"; _fab_boxio_put "${BL[*]}" "$IQ"
          printf '%s\n' "$IREC" > "${10:-${2%.memjob}.boxio}" 2>/dev/null
        fi
      fi
      # The tmp is asked only when the scope's shmem, which holds it, has moved.
      if [ -n "${5:-}" ] && [ -n "$JS" ] && [ "$JS" != "$L" ] && _fab_tmpheld "$1" "${6:-0}"; then
        L=$JS; [ "$TH" -gt "$T" ] && T=$TH
        printf '%s %s\n' "$T" "$TH" > "$5" 2>/dev/null
      fi
    fi
    if [ -n "${7:-}" ] && [ -r "$1/pids.events" ]; then
      PM=0; while read -r PK PV; do [ "$PK" != max ] || PM=$PV; done 2>/dev/null < "$1/pids.events"
      case "$PM" in ''|0|*[!0-9]*) ;; *) printf '%s\n' "$PM" > "$7" 2>/dev/null;; esac
    fi
    _fab_nap "$S"
  done
}
"#;

/// Build `LOOKUP_SH` with `written-v1` (preserving prior reading on cut-short walk) and
/// `memused-v1` (`memory.current` less `memory.stat` `file`, clamped at 0).
pub fn lookup_sh() -> String { format!("WRITTEN_EVERY_S={WRITTEN_EVERY_S} WRITTEN_TIMEOUT_S={WRITTEN_TIMEOUT_S}\n{WRITTEN_SH}{JOB_MEM_SH}{}{LOOKUP_SH_BODY}", fab_read_sh!()) }

// Both probes sample the same block device: io.stat charges a partition's writes to its parent.
// Follow the hot directory, then the kernel's /sys/dev/block symlink. Only a confirmed
// tmpfs gets a memory tag; missing counters or ambiguous backing mean no sample, not zero.
macro_rules! hot_io_sh {
    () => { r#"
_fab_hot_io() {
  local proc=${FABD_PROC_ROOT:-/proc} dev block up ms boot field bytes=
  local sys=${FABD_SYS_ROOT:-/sys} mount kind src fs matched=
  local -a row members ids
  dev=$(stat -Lc '%Hd:%Ld' -- "$1") || return 1
  [[ $dev =~ ^[0-9]+:[0-9]+$ ]] || return 1
  block=$sys/dev/block/$dev
  # uutils 0.2.2 reports 0:0 for directories; btrfs subvolumes have virtual st_dev.
  # Ask the kernel mount table only off the fast path. -v omits the [/subvol] suffix.
  if [[ $dev == 0:* || ! -d $block ]]; then
    mount=$(findmnt -nrv -o FSTYPE,SOURCE -T "$1") || return 1
    [[ $mount =~ ^([^[:space:]]+)\ ([^[:space:]]+)$ ]] || return 1
    kind=${BASH_REMATCH[1]} src=${BASH_REMATCH[2]}
    case $kind in
      tmpfs) if [ "$#" = 1 ]; then printf 'hot_io_memory 1\n'; fi; return 0 ;;
      ext2|ext3|ext4|xfs|btrfs) ;;
      *) return 1 ;;
    esac
    [[ $src =~ ^/dev/([[:alnum:]_+-][[:alnum:]_.+-]*/)*[[:alnum:]_+-][[:alnum:]_.+-]*$ ]] && test -b "$src" || return 1
    dev=$(stat -Lc '%Hr:%Lr' -- "$src") || return 1
    [[ $dev =~ ^[1-9][0-9]*:[0-9]+$ ]] || return 1
    block=$sys/dev/block/$dev
    [ -d "$block" ] || return 1
    if [[ $kind == btrfs ]]; then
      # SOURCE names just one member even on RAID. Require one matching sysfs link
      # and one device id (devinfo includes missing devices on degraded mounts).
      for fs in "$sys"/fs/btrfs/*; do
        members=("$fs"/devices/*)
        [[ ${#members[@]} == 1 && ${members[0]} -ef $block ]] || continue
        ids=("$fs"/devinfo/[0-9]*)
        [[ -z $matched && ${#ids[@]} == 1 && -d ${ids[0]} ]] || return 1
        matched=1
      done
      [ -n "$matched" ] || return 1
    fi
  fi
  if [ -f "$block/partition" ]; then
    block=$block/..
    read -r dev < "$block/dev" && [[ $dev =~ ^[0-9]+:[0-9]+$ ]] || return 1
  fi
  # /proc/uptime gives seconds to hundredths. Keep counters as decimal strings throughout.
  read -r up _ < "$proc/uptime" && [[ $up =~ ^[0-9]+\.[0-9]{2}$ ]] || return 1
  ms=${up/./}0
  if [ "$#" = 1 ]; then
    printf 'hot_io %s %s\n' "$dev" "$ms"
  else
    read -r boot < "$proc/sys/kernel/random/boot_id" || return 1
    while read -r -a row; do
      [ "${row[0]:-}" = "$dev" ] || continue
      for field in "${row[@]}"; do
        [[ $field == wbytes=* ]] || continue
        [[ -z $bytes && $field =~ ^wbytes=[0-9]+$ ]] || return 1
        bytes=${field#*=}
      done
    done < "$2/io.stat" || return 1
    [ -n "$bytes" ] || return 1
    printf 'write_io %s %s %s %s\n' "$dev" "$boot" "$ms" "$bytes"
  fi
}
"# };
}

/// A figure of the observe probe on a line of its own: what a run's RAM tmp holds (`tmpused-v1 `), and what memory it holds
/// beside that and its files (`memused-v1 `).
fn observed_bytes(stdout: &str, tag: &str) -> Option<u64> { stdout.lines().find_map(|l| l.strip_prefix(tag))?.trim().parse().ok() }

// Both the launch witness and the silence probe need the same command words, not an option's value or a
// process argument after `run`/`exec`. The caller takes k, w1, w2 and the one-based positions p1 and p2.
macro_rules! docker_words_sh { () => { r#"_fab_docker_words() {
  local a v= i=0
  k=; w1=; w2=; p1=0; p2=0
  for a in "$@"; do
    i=$((i + 1))
    if [ -n "$v" ]; then v=; continue; fi
    if [ -z "$w1" ]; then
      case "$a" in
        -H|--host|-c|--context|--config|-l|--log-level|--tlscacert|--tlscert|--tlskey) v=1;;
        -*) ;;
        *) w1=$a; p1=$i;;
      esac
      continue
    fi
    [ -z "$w2" ] || continue
    case "$w1:$a" in
      buildx:--builder|compose:-f|compose:--file|compose:-p|compose:--project-name|compose:--project-directory|compose:--profile|compose:--env-file|compose:--parallel|compose:--ansi|compose:--progress) v=1;;
      *:-*) ;;
      *) w2=$a; p2=$i;;
    esac
  done
  case "$w1:$w2" in
    run:*|create:*|container:run|container:create) k=run;;  # it carries the attempt's label below, so its CPU is read
    start:*|restart:*|exec:*|container:start|container:restart|container:exec) k=start;;
    build:*|image:build|buildx:build|buildx:bake) k=build;;
    compose:up|compose:run|compose:start|compose:restart|compose:create|compose:exec|compose:build) k=compose;;
  esac
}
"# }; }

/// The silence watchdog's per-attempt observe probe (REMOTE_OBSERVE_SH_BODY), with the written walk it reports.
fn remote_observe_sh() -> String { observe_sh(REMOTE_OBSERVE_SH_BODY) }

/// The same look at each of several attempts ($2 on), each in a shell of its own and ended by a line of the mark ($1), the
/// attempt and how its look ended (`observed_parts`).
fn remote_observe_many_sh() -> String {
    observe_sh(&format!("_MARK=\"$1\"; shift\nfor _ATT in \"$@\"; do\n( set -- \"$_ATT\"{REMOTE_OBSERVE_SH_BODY})\nprintf '%s %s %s\\n' \"$_MARK\" \"$_ATT\" \"$?\"\ndone\n"))
}

fn observe_sh(body: &str) -> String { format!("_GH_LOCK={GATE_LOCK_CMD} WRITTEN_EVERY_S={WRITTEN_EVERY_S} WRITTEN_TIMEOUT_S={WRITTEN_TIMEOUT_S}\n{WRITTEN_SH}{JOB_MEM_SH}{EXIT_COST_SH}{}{}{}{body}", hot_io_sh!(), fab_read_sh!(), docker_words_sh!()) }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalResources {
    /// `resources-v1` memory: the run's sampler's highest reading (`_fab_resources`), a lower bound on its peak
    /// (compiler_use::Sample::memory_sampled).
    pub memory_bytes: Option<u64>, pub scratch_bytes: Option<u64>,
    pub scratch_target: Option<ScratchTarget>, pub unmetered: bool,
    /// Node hot disk's (free bytes, total bytes), distinct from the job's occupancy.
    pub hot_disk: Option<(u64, u64)>,
    #[serde(default)] pub cgroup_empty: bool,
    /// The warm slot the job leased, as its exit left it (`slot-v2`); None for a job that leased none.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub slot: Option<SlotReading>,
    /// The CPU microseconds its command spent, read as it ended (`cost-v1`, the run's `.cost`, EXIT_COST_SH). None
    /// when the node read none: unknown, never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub cpu_usec: Option<u64>,
    /// How long its cgroup stood waiting, read as it ended (`waits-v1`, the run's `.waits`). None on a box without PSI, for
    /// a job that used docker (its containers run outside the cgroup), or when the node read none: unknown, never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub waited: Option<Waited>,
    /// Its cgroup's `io.stat` per block device as it ended (`drives-v1`, read with the waits). In it: what had reached a
    /// device by then (reads, direct and synced writes, writeback already done, which ext4 charges to the cgroup that
    /// dirtied the page). Not in it: a page still dirty at the end (written later, or never if its file goes first), and
    /// what ran outside the cgroup. A loop or dm device stands under its own name, never added to the drive behind it.
    /// A job with containers has theirs added, drive by drive (`containers`). Empty when the node read none: unknown, never 0.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub drives: Vec<DriveIo>,
    /// For a job that launched containers (`boxio-v1`, the run's `.boxio`): how far `drives` holds theirs. None: it
    /// launched none that any look or witness saw.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub containers: Option<ContainersSeen>,
    /// What the checkout Fab wrote for this job stood in its own record (`checkoutwrote-v1`, the node's
    /// `hot/jobs/$ATT/checkout-wrote`): write_bytes less cancelled_write_bytes of the shell that made it, charged by the
    /// kernel for each ended child. A room on a file system in memory gives 0, which is right; an unreadable /proc, or a
    /// job whose node read none, is None — unknown, never 0. Shown by `fab job get` as `fab_wrote_bytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub checkout_wrote_bytes: Option<u64>,
    /// What `_lay_fold` wrote when the node laid this filler's layer into the project's next shared folder
    /// (`foldwrote-v1`, the node's `$ATT.foldwrote`, written by node_runner _cb_next beside the run's own files and
    /// packed at exit): the bytes the fold copied into the new folder; linked files stand in no record. 0 where the
    /// hot folder is a file system in memory, which is right; None where no folder was made — unknown, never 0. The
    /// engine's fill rule (engine/shared_fill.rs WRITTEN_AN_HOUR) counts it with what the filler's drives say.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub fold_wrote_bytes: Option<u64>,
    /// The box's own guard that stopped this job to save the box (`stopped-v1`, the run's `.stopped`, written before
    /// the stop). None: nobody on the box says it stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub stopped_by: Option<BoxStop>,
    /// What each kind of step in it cost (`kinds-v1`, crate::own_cores); empty when it said none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub steps: Vec<crate::job_kinds::StepUse>,
    /// Its RAM tmp as its run left it (`tmp-v1`, the run's `.tmpuse`); None for a job whose tmp was on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub tmp: Option<TmpReading>,
    /// The kernel killed a process of it for want of memory (`oom-v1`, the run's `.oomkill`); None when it killed none.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub oom: Option<OomKill>,
    /// It compiled the project's own crates incrementally (`incremental-v1`, crate::incremental).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub incremental: bool,
    /// Whether cargo used the build folder it was given, a warm slot or its room's (`cargo-v1`); None when its node did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub cargo: Option<bool>,
    /// What it used of its node outside its list (`view-v1`, crate::job_view); None when nobody watched it.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub view: Option<crate::job_view::Outside>,
    /// The job's cgroup refused new tasks at its `pids.max` bound (`pidsmax-v1`, the run's `.pidsmax`); None when never met.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub pids_max: Option<PidsMaxHit>,
    /// What fab lent the job ended it (`targetramfull-v1`, `.targetramfull`): its layer or warm target in RAM filled mid-build (1=df>=95%,
    /// 2=log ENOSPC), or it took its prepared packages away (3, crate::pkg_base). 4: its node had none for it and it installed none.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub target_ram_full: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub hot_quota: Option<crate::hot_quota::QuotaReading>,
}

/// The stall totals of a job's own cgroup in microseconds (cpu, io and memory `.pressure`, their `total=`): `some` is the
/// time at least one of its tasks waited, `full` the time all of them did. None: that file did not read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waited {
    pub cpu_usec: Option<u64>, pub io_usec: Option<u64>, pub io_full_usec: Option<u64>,
    pub memory_usec: Option<u64>, pub memory_full_usec: Option<u64>,
}

impl Waited {
    /// The one line a person reads, for a job of `wall_ms` that waited over a tenth of it for any one thing.
    pub fn line(&self, wall_ms: u64) -> Option<String> {
        let all = [("processor", self.cpu_usec), ("disk", self.io_usec), ("memory", self.memory_usec)];
        let much = |usec: u64| usec > wall_ms.saturating_mul(100);
        if wall_ms == 0 || !all.iter().any(|(_, u)| u.is_some_and(much)) { return None; }
        let said: Vec<String> = all.iter().filter_map(|&(what, u)| {
            let u = u.filter(|&u| u >= 500_000 || much(u))?;
            Some(format!("{what} {:.*} s", usize::from(u < 10_000_000), u as f64 / 1e6))
        }).collect();
        Some(format!("waited: {} of {:.0} s", said.join(", "), wall_ms as f64 / 1e3))
    }
}

/// One block device's line of a job's `io.stat`: `major:minor`, the kernel's name for it, and its byte counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveIo {
    pub dev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub read_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub written_bytes: Option<u64>,
}

/// The containers of a job's attempt label whose `io.stat` its sampler read (`read`), and the launches no look saw
/// (`not_seen`: ended between two listings, a compose or image build, which carry no label, or a list that did not read).
/// `drives` is a lower bound: it lacks what those wrote, and what each read one wrote after its last look (about 1 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainersSeen {
    pub read: u32, pub not_seen: u32,
    /// The CPU microseconds of those its sampler looked at (`boxend-v1`, the run's `.boxcpu`), each to its last look; the
    /// job's `cpu_s` holds them. One that stood and did not read then keeps its last reading and marks the run unmetered.
    #[serde(default, skip_serializing_if = "Option::is_none")] pub cpu_usec: Option<u64>,
}

/// `maj:min:name:rbytes:wbytes,...` as `drives-v1` and `boxio-v1` carry it, added to `into` drive by drive.
fn add_drives(into: &mut Vec<DriveIo>, word: &str) {
    let add = |a: Option<u64>, b: Option<u64>| a.map_or(b, |a| Some(a.saturating_add(b.unwrap_or(0))));
    for d in word.split(',') {
        let [major, minor, name, read, written] = d.split(':').collect::<Vec<_>>()[..] else { continue };
        let (dev, name) = (format!("{major}:{minor}"), (name != "-").then(|| name.to_owned()));
        let (read_bytes, written_bytes) = (read.parse().ok(), written.parse().ok());
        match into.iter_mut().find(|x| x.dev == dev) {
            Some(x) => { x.name = x.name.take().or(name); x.read_bytes = add(x.read_bytes, read_bytes); x.written_bytes = add(x.written_bytes, written_bytes); }
            None => into.push(DriveIo { dev, name, read_bytes, written_bytes }),
        }
    }
}

/// The drive an observe answer says an attempt and its containers have written most to (`ownio-v1`, `boxio-v1`), never
/// a sum across drives: a loop or dm device counts the same bytes again. None when it says of none.
fn busiest_drive(said: &str) -> Option<DriveIo> {
    let mut drives = Vec::new();
    for line in said.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("ownio-v1" | "boxio-v1") => if let Some(w) = words.last() { add_drives(&mut drives, w) },
            _ => {}
        }
    }
    drives.into_iter().max_by_key(|d| d.written_bytes).filter(|d| d.written_bytes.is_some())
}

/// A job's cgroup hit its task bound (`pids.events` `max > 0`), as read before the scope vanished
/// (`REMOTE_RUN_SH` `_fab_pids_end` or `LocalProcessExecutor`): the effective limit (0 if unread) and event count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PidsMaxHit { pub limit: u64, pub events: u64 }

/// An out-of-memory kill in a job's own scope, as its node read it when the job ended (REMOTE_RUN_SH _fab_oom_end): the
/// cgroup whose memory limit was met (`box`: the node's own RAM; `job`: the job's own limit) and that limit, the unit that
/// held the most memory then (`this-job` for the job itself), and the most the job's sampler read it holding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OomKill { pub limit: String, pub limit_bytes: u64, pub biggest: String, pub biggest_bytes: u64, pub held_bytes: u64 }

/// A run's RAM tmp (crate::job_tmp): the most its sampler read it holding, a lower bound; its size; and whether it filled,
/// by that reading or by the run's own log (REMOTE_RUN_SH _fab_tmp_end).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmpReading { pub peak_bytes: u64, pub size_bytes: u64, pub full: bool }

/// A box guard's word that it stopped a job: the guard's name and the memory the job held then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoxStop { pub by: String, pub held_bytes: u64 }

/// What a leased warm slot held as the job took it and as it left it, and what the exit trim did (`kept`, `emptied`,
/// or `-` when it doubted or failed): the run's slot growth is `exit - lease`, its room the scratch reading less `exit`.
/// Both are read after the release sweep (SLOT_SWEEP_SH): `exit` is what the slot settles at, and `lease` is what it
/// held as leased less what the sweep removed (those units were there as leased), so `exit - lease` stays the growth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotReading { pub index: u64, pub lease_bytes: Option<u64>, pub exit_bytes: Option<u64>, pub outcome: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupObservation {
    pub key: String, pub state: String, pub expect_min: Option<u64>,
    pub written_bytes: Option<u64>, pub memory_used_bytes: Option<u64>, pub python: String,
    pub terminal_resources: Option<TerminalResources>,
}

fn split_n_fields(input: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let (mut fields, mut rest) = (Vec::with_capacity(count), input);
    for _ in 0..count {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace)?;
        fields.push(&rest[..end]);
        rest = rest[end..].trim_start();
    }
    Some((fields, rest))
}

fn consume_tag<'a>(tail: &'a str, tag: &str, arity: usize) -> Option<(Vec<&'a str>, &'a str)> {
    let after = tail.strip_prefix(tag)?;
    if !after.starts_with(char::is_whitespace) { return None; }
    let rest = after.trim_start();
    if let Some(pair) = split_n_fields(rest, arity) { return Some(pair); }
    let vals: Vec<&str> = rest.split_whitespace().collect();
    Some((if vals.len() == arity { vals } else { Vec::new() }, "-"))
}

/// Parse one `LOOKUP_SH` row, extracting `expect-v1`, `written-v1`, and `memused-v1` without
/// consuming the trailing `python` field.
pub fn parse_lookup_row(line: &str) -> Option<LookupObservation> {
    let (fixed, mut tail) = split_n_fields(line, 12)?;
    let state = if fixed[2] != "-" { "exited" } else if fixed[4] == "1" { "running" } else { "lost" };
    if let Some((_, next)) = consume_tag(tail, "lifecycle-v1", 2) { tail = next; }
    let bytes = |v: &str| v.bytes().all(|b| b.is_ascii_digit()).then(|| v.parse::<u64>().ok()).flatten();
    let (mut memory_bytes, mut scratch_bytes) = (None, None);
    if let Some((v, next)) = consume_tag(tail, "resources-v1", 2) {
        tail = next;
        if let [mem, scratch] = v.as_slice() { memory_bytes = bytes(mem); scratch_bytes = bytes(scratch); }
    }
    for (tag, arity) in [("absence-v1", 1), ("unit-stop-v1", 1), ("signal-v1", 3), ("wait-v1", 1), ("release-v1", 1)] {
        if let Some((_, next)) = consume_tag(tail, tag, arity) { tail = next; }
    }
    let (mut unmetered, mut docker) = (false, false);
    if let Some((v, next)) = consume_tag(tail, "docker-v1", 2) {
        tail = next;
        docker = true;
        unmetered = v.len() != 2 || v.iter().any(|s| bytes(s) != Some(0));
    }
    if let Some((_, next)) = consume_tag(tail, "dockeruse-v1", 1) { tail = next; }
    let expect_min = consume_tag(tail, "expect-v1", 1).and_then(|(v, n)| { tail = n; v.first().and_then(|s| s.parse().ok()) });
    let written_bytes = consume_tag(tail, "written-v1", 1).and_then(|(v, n)| { tail = n; v.first().and_then(|k| k.parse::<u64>().ok()).and_then(|k| k.checked_mul(1024)) });
    let memory_used_bytes = consume_tag(tail, "memused-v1", 1).and_then(|(v, n)| { tail = n; v.first().and_then(|b| b.parse().ok()) });
    if let Some((_, next)) = consume_tag(tail, "rust-v1", 1) { tail = next; }
    let scratch_target = consume_tag(tail, "scratch-target-v1", 1).and_then(|(v, n)| {
        tail = n;
        v.first().and_then(|s| ScratchTarget::parse(s))
    });
    let hot_disk = consume_tag(tail, "hotdisk-v1", 2).and_then(|(v, n)| {
        tail = n;
        let [free, size] = v.as_slice() else { return None };
        let (free, size) = (bytes(free)?, bytes(size)?);
        (free <= size).then_some((free, size))
    });
    let slot = consume_tag(tail, "slot-v2", 4).and_then(|(v, n)| {
        tail = n;
        let [index, lease, exit, outcome] = v.as_slice() else { return None };
        matches!(*outcome, "kept" | "emptied" | "-").then(|| Some(SlotReading { index: bytes(index)?, lease_bytes: bytes(lease), exit_bytes: bytes(exit), outcome: (*outcome).to_owned() })).flatten()
    });
    let cpu_usec = consume_tag(tail, "cost-v1", 1).and_then(|(v, n)| { tail = n; v.first().and_then(|s| bytes(s)) });
    let waited = consume_tag(tail, "waits-v1", 5).and_then(|(v, n)| {
        tail = n;
        let [cpu, io, io_full, mem, mem_full] = v.as_slice() else { return None };
        let w = Waited { cpu_usec: bytes(cpu), io_usec: bytes(io), io_full_usec: bytes(io_full), memory_usec: bytes(mem), memory_full_usec: bytes(mem_full) };
        (!docker && w != Waited::default()).then_some(w)
    });
    let mut drives = Vec::new();
    if let Some((v, n)) = consume_tag(tail, "drives-v1", 1) {
        tail = n;
        if let Some(w) = v.first() { add_drives(&mut drives, w); }
    }
    // A job known to use docker with no record of its containers saw none of them.
    let mut containers = docker.then_some(ContainersSeen { read: 0, not_seen: 1, cpu_usec: None });
    if let Some((v, n)) = consume_tag(tail, "boxio-v1", 3) {
        tail = n;
        if let [read, not_seen, word] = v.as_slice() {
            if let (Ok(read), Ok(not_seen)) = (read.parse(), not_seen.parse()) {
                containers = Some(ContainersSeen { read, not_seen, cpu_usec: None });
                add_drives(&mut drives, word);
            }
        }
    }
    if let Some((v, n)) = consume_tag(tail, "boxend-v1", 2) {
        tail = n;
        if let [usec, lost] = v.as_slice() {
            containers.get_or_insert(ContainersSeen { read: 0, not_seen: 0, cpu_usec: None }).cpu_usec = bytes(usec);
            unmetered |= *lost != "0";
        }
    }
    let stopped_by = consume_tag(tail, "stopped-v1", 2).and_then(|(v, n)| {
        tail = n;
        let [by, held] = v.as_slice() else { return None };
        Some(BoxStop { by: (*by).to_owned(), held_bytes: bytes(held)? })
    });
    let steps = consume_tag(tail, "kinds-v1", 1).map_or_else(Vec::new, |(v, n)| { tail = n; v.first().map_or_else(Vec::new, |w| crate::job_kinds::StepUse::parse(w)) });
    let tmp = consume_tag(tail, "tmp-v1", 3).and_then(|(v, n)| {
        tail = n;
        let [peak, size, full] = v.as_slice() else { return None };
        Some(TmpReading { peak_bytes: bytes(peak)?, size_bytes: bytes(size).filter(|&s| s > 0)?, full: *full == "1" })
    });
    let oom = consume_tag(tail, "oom-v1", 5).and_then(|(v, n)| {
        tail = n;
        let [limit, max, biggest, most, held] = v.as_slice() else { return None };
        Some(OomKill { limit: (*limit).to_owned(), limit_bytes: bytes(max)?, biggest: (*biggest).to_owned(), biggest_bytes: bytes(most)?, held_bytes: bytes(held)? })
    });
    let incremental = consume_tag(tail, "incremental-v1", 1).is_some_and(|(_, n)| { tail = n; true });
    let cargo = consume_tag(tail, "cargo-v1", 1).and_then(|(v, n)| { tail = n; match v.first() { Some(&"1") => Some(true), Some(&"0") => Some(false), _ => None } });
    let view = consume_tag(tail, "view-v1", 4).and_then(|(v, n)| { tail = n; crate::job_view::Outside::parse(&v) });
    let pids_max = consume_tag(tail, "pidsmax-v1", 2).and_then(|(v, n)| {
        tail = n;
        let [limit, events] = v.as_slice() else { return None };
        Some(PidsMaxHit { limit: bytes(limit)?, events: bytes(events).filter(|&e| e > 0)? })
    });
    let target_ram_full = consume_tag(tail, "targetramfull-v1", 1).and_then(|(v, n)| {
        tail = n;
        match v.first().copied() { Some("1") => Some(1), Some("2") => Some(2), Some("3") => Some(3), Some("4") => Some(4), _ => None }
    });
    let hot_quota = consume_tag(tail, "quota-v1", 7).and_then(|(v, n)| {
        tail = n;
        let [mode, gid, claim, limit, used, over, edquot] = v.as_slice() else { return None };
        matches!(*mode, "observe" | "enforce").then(|| Some(crate::hot_quota::QuotaReading {
            mode: (*mode).to_owned(),
            gid: gid.parse::<u32>().ok()?,
            claim_bytes: bytes(claim)?,
            limit_bytes: bytes(limit)?,
            used_bytes: bytes(used)?,
            over_limit: *over == "1",
            edquot: *edquot == "1",
        })).flatten()
    });
    // What the checkout Fab wrote for this job stood in its own record (`checkoutwrote-v1`, the node's
    // hot/jobs/$ATT/checkout-wrote). None when the node read none or its /proc did not read: unknown, never 0.
    let checkout_wrote_bytes = consume_tag(tail, "checkoutwrote-v1", 1).and_then(|(v, n)| { tail = n; v.first().and_then(|s| bytes(s)) });
    // What _lay_fold wrote when this filler's layer was laid into the project's next shared folder (`foldwrote-v1`,
    // the node's $ATT.foldwrote). None when no folder was made: unknown, never 0.
    let fold_wrote_bytes = consume_tag(tail, "foldwrote-v1", 1).and_then(|(v, n)| { tail = n; v.first().and_then(|s| bytes(s)) });
    let cgroup_empty = fixed[4] == "0";
    let terminal_resources = (fixed[2].parse::<i32>().is_ok()
        && (memory_bytes.is_some() || scratch_bytes.is_some() || scratch_target.is_some() || hot_disk.is_some() || slot.is_some() || cpu_usec.is_some() || waited.is_some() || !drives.is_empty() || stopped_by.is_some() || !steps.is_empty() || tmp.is_some() || oom.is_some() || incremental || cargo.is_some() || view.is_some() || pids_max.is_some() || target_ram_full.is_some() || hot_quota.is_some() || containers.is_some() || checkout_wrote_bytes.is_some() || fold_wrote_bytes.is_some()))
        .then_some(TerminalResources { memory_bytes, scratch_bytes, scratch_target, unmetered, hot_disk, cgroup_empty, slot, cpu_usec, waited, drives, containers, stopped_by, steps, tmp, oom, incremental, cargo, view, pids_max, target_ram_full, hot_quota, checkout_wrote_bytes, fold_wrote_bytes });
    Some(LookupObservation {
        key: fixed[0].to_owned(), state: state.to_owned(), expect_min, written_bytes, memory_used_bytes,
        python: if tail.is_empty() { "-".to_owned() } else { tail.to_owned() }, terminal_resources,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlacementMemoryPolicy { pub memory_claims: bool, pub memory_claims_used: bool, pub mem_floor_gb: f64 }

impl Default for PlacementMemoryPolicy {
    fn default() -> Self { Self { memory_claims: true, memory_claims_used: true, mem_floor_gb: 8.0 } }
}

/// Validate `placement.memory_claims_used`: must be a JSON boolean (never an integer).
pub fn validate_memory_claims_used(value: &Value) -> Result<bool, FabError> {
    value.as_bool().ok_or_else(|| FabError::bad_request("policy.placement.memory_claims_used must be true or false"))
}

/// Validate `placement.job_tmp_min_mb`: must be a whole integer >= 0 (crate::job_tmp::Rules `min_mb`).
pub fn validate_job_tmp_min_mb(value: &Value) -> Result<u64, FabError> {
    value.as_u64().ok_or_else(|| FabError::bad_request("policy.placement.job_tmp_min_mb must be an integer >= 0"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryNeedEntry { pub host: String, pub need_bytes: u64, pub ask_bytes: u64 }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryClaimSummary { pub rest_bytes: u64, pub whole_bytes: u64, pub claimers: usize }

#[derive(Debug, Clone)]
pub struct NodeRunnerClaims {
    pub policy: PlacementMemoryPolicy, pub memory_needs: BTreeMap<String, MemoryNeedEntry>,
    pub memory_used: BTreeMap<String, u64>,
    /// The last two readings of each job, (when it was noted in ms, bytes), older first: admission credits the newest one no
    /// later than the free memory it judges by (JobEngine::memory_claims_now), else a job's later use is taken off twice.
    pub(crate) memory_read: BTreeMap<String, [(u64, u64); 2]>,
    /// When each job was first read holding its whole need.
    pub(crate) memory_grown: BTreeMap<String, u64>,
    /// The most each job was read holding: at its ask, it has grown (`ramping`).
    pub memory_peak: BTreeMap<String, u64>,
    /// What each plain ask (a need no higher than its ask) still holds back while its job grows to it, set by the engine
    /// before each admission (JobEngine::memory_claims_now). A plain ask in none of these rows is no claim.
    pub ramping: BTreeMap<String, u64>, pub disk_needs: BTreeMap<String, (String, u64)>,
    pub disk_written: BTreeMap<String, u64>,
    /// How much of the other jobs' rests is set aside past the largest (`ClaimPool::shared`), for the box admission reads
    /// now (`placement.memory_claim_share`, set by JobEngine::memory_claims_now); 1 is their sum.
    pub claim_share: f64,
    /// The jobs of that box that its reading shows. Only their rests are pooled: a start no reading shows yet, of a learned
    /// need or a plain ask, is set aside whole, since starts of one moment may all grow at once.
    pub covered: BTreeSet<String>,
    /// Each placed job's RAM tmp (crate::job_tmp).
    pub tmp: BTreeMap<String, TmpClaim>,
}

/// A placed job's RAM tmp: what the next RAM tmps leave for it (`JobTmp::hold_mb`), and what its last observation read it holding (`tmpused-v1`, 0 until one did). What it
/// holds is out of the node's free RAM already. The rest is held back from the next RAM tmp (`tmp_room_bytes`) and never
/// from a job's own memory: admission does not read it, so no job waits for another's tmp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmpClaim { pub host: String, pub hold_bytes: u64, pub used_bytes: u64, pub cache: Option<crate::cache_ram::CacheRam> }

fn format_gb(bytes: u64) -> String {
    let gb = bytes as f64 / GIB as f64;
    if (gb - gb.round()).abs() < 1e-4 { format!("{}", gb.round() as u64) }
    else { format!("{gb:.1}").trim_end_matches('0').trim_end_matches('.').to_owned() }
}

pub fn memory_budget_bytes(total_ram_bytes: u64, compute_memory_percent: f64, reserve_ram_bytes: u64) -> Option<u64> {
    if total_ram_bytes == 0 { return None; }
    let pct_cap = ((total_ram_bytes as f64) * (compute_memory_percent / 100.0)) as u64;
    Some(pct_cap.min(total_ram_bytes.saturating_sub(reserve_ram_bytes)))
}

impl NodeRunnerClaims {
    pub fn new(policy: PlacementMemoryPolicy) -> Self {
        Self { policy, memory_needs: BTreeMap::new(), memory_used: BTreeMap::new(), memory_peak: BTreeMap::new(), ramping: BTreeMap::new(), disk_needs: BTreeMap::new(), disk_written: BTreeMap::new(), claim_share: 1.0, covered: BTreeSet::new(), memory_read: BTreeMap::new(), memory_grown: BTreeMap::new(), tmp: BTreeMap::new() }
    }

    pub fn memory_claimed(&self, host: &str, exclude_key: &str) -> MemoryClaimSummary {
        self.claimed_for_admission(host, exclude_key, false)
    }

    // A plain ask on a build box is a claim only while its job grows to it (`ramping`): held for good, a job that asked more
    // than it takes would keep that memory idle. A light node's per-job cap is a reservation even at an equal ask,
    // independent of the claims switch.
    fn claimed_for_admission(&self, host: &str, exclude_key: &str, light: bool) -> MemoryClaimSummary {
        let (mut rests, mut unread, mut whole_bytes, mut claimers) = (ClaimPool::default(), 0u64, 0u64, 0usize);
        for (key, e) in &self.memory_needs {
            if key != exclude_key && self.claims_on(host, key, e, light) {
                claimers += 1;
                whole_bytes = whole_bytes.saturating_add(self.claim_whole(key, e, light));
                let rest = self.claim_rest(key, e, light);
                if self.covered.contains(key) { rests.add(rest); } else { unread = unread.saturating_add(rest); }
            }
        }
        // They do not all reach their top in the same minute, so what the covered ones have yet to use counts together, in
        // the free RAM and in the slice alike. A light node's caps are reservations, each whole.
        let pooled = rests.shared(if light { 1.0 } else { self.claim_share });
        let whole_bytes = whole_bytes.saturating_sub(rests.sum - pooled);
        let rest_bytes = pooled.saturating_add(unread);
        MemoryClaimSummary { rest_bytes, whole_bytes, claimers }
    }

    /// Whether `e` is a claim admission on `host` counts (claimed_for_admission).
    pub(crate) fn claims_on(&self, host: &str, key: &str, e: &MemoryNeedEntry, light: bool) -> bool {
        (light || self.policy.memory_claims) && e.host == host && (light || e.need_bytes > e.ask_bytes || self.ramping.contains_key(key))
    }

    /// What of a plain ask its job has not grown to yet; None for a learned need or a light node's cap, held to its end.
    fn ramp_rest(&self, key: &str, e: &MemoryNeedEntry, light: bool) -> Option<u64> {
        if light || e.need_bytes > e.ask_bytes { None } else { self.ramping.get(key).copied() }
    }

    /// What `key`'s claim takes of the compute slice: its need, or for a plain ask what its job holds and has yet to grow.
    pub(crate) fn claim_whole(&self, key: &str, e: &MemoryNeedEntry, light: bool) -> u64 {
        self.ramp_rest(key, e, light).map_or(e.need_bytes, |rest| rest.saturating_add(self.memory_used.get(key).copied().unwrap_or(0)))
    }

    /// What `key`'s job was read holding now.
    pub(crate) fn note_memory_used(&mut self, key: &str, bytes: u64) {
        self.memory_used.insert(key.to_owned(), bytes);
        let at = crate::now_ms();
        let read = self.memory_read.entry(key.to_owned()).or_insert([(u64::MAX, 0), (at, bytes)]);
        if read[1] != (at, bytes) { *read = [read[1], (at, bytes)]; }
        if self.memory_needs.get(key).is_some_and(|e| bytes >= e.need_bytes) { self.memory_grown.entry(key.to_owned()).or_insert(at); }
        let peak = self.memory_peak.entry(key.to_owned()).or_default();
        *peak = bytes.max(*peak);
    }

    /// Sets what `key` holds to its newest reading no later than `at_ms`, and to nothing when it has none that old.
    pub(crate) fn use_as_of(&mut self, key: &str, at_ms: Option<u64>) {
        let Some(read) = self.memory_read.get(key) else { return };
        match read.iter().rev().find(|(when, _)| at_ms.is_some_and(|at| *when <= at)) {
            Some(&(_, bytes)) => { self.memory_used.insert(key.to_owned(), bytes); }
            None => { self.memory_used.remove(key); }
        }
    }

    /// What of `key`'s claim admission still holds back: its need, less what it uses now under placement.memory_claims_used.
    fn claim_rest(&self, key: &str, e: &MemoryNeedEntry, light: bool) -> u64 {
        if let Some(rest) = self.ramp_rest(key, e, light) { return rest; }
        if self.policy.memory_claims_used { self.memory_used.get(key).map_or(e.need_bytes, |&u| e.need_bytes.saturating_sub(u)) } else { e.need_bytes }
    }

    pub fn check_memory_admission(&self, host: &str, exclude_key: &str, need_bytes: u64, live_free_bytes: u64, slice_budget_bytes: Option<u64>) -> Result<MemoryClaimSummary, String> {
        self.check_memory_admission_with_need(host, exclude_key, need_bytes, need_bytes, None, live_free_bytes, slice_budget_bytes, None)
    }

    #[allow(clippy::too_many_arguments)]
    /// `floor_bytes`: the node's own free-RAM floor (a light node's memory_floor_gb, crate::light_node), else the policy's.
    pub(crate) fn check_memory_admission_with_need(&self, host: &str, exclude_key: &str, ask_bytes: u64, need_bytes: u64, memory_family: Option<&str>, live_free_bytes: u64, slice_budget_bytes: Option<u64>, floor_bytes: Option<u64>) -> Result<MemoryClaimSummary, String> {
        let (c, floor, free_need, over_slice) = self.admission_terms(host, exclude_key, need_bytes, slice_budget_bytes, floor_bytes);
        let under_free = live_free_bytes < free_need;
        if under_free || over_slice {
            let need_gb = format_gb(need_bytes);
            let qual = if need_bytes > ask_bytes {
                format!(" {}", crate::compiler_use::need_words(crate::compiler_use::Metric::MemoryBytes, ask_bytes, need_bytes, memory_family))
            } else { String::new() };
            let light = floor_bytes.is_some();
            let claim_part = if c.rest_bytes > 0 {
                let noun = if c.claimers == 1 { "job" } else { "jobs" };
                // The rest alone reads as whole claims, so it says what it is of.
                let of = if c.rest_bytes < c.whole_bytes { format!(" and not yet used, of {} GB in all", format_gb(c.whole_bytes)) } else { String::new() };
                let how = if !light && self.claim_share < 1.0 && c.claimers > 2 { "set aside for" } else { "claimed by" };
                format!(" + {} GB {how} {} starting or running {noun} (placement.memory_claims){of}", format_gb(c.rest_bytes), c.claimers)
            } else { String::new() };
            let slice_part = if over_slice {
                format!("; past its compute slice's {} GB MemoryMax ({} GB held + {need_gb} GB)", format_gb(slice_budget_bytes.unwrap_or(0)), format_gb(c.whole_bytes))
            } else { String::new() };
            return Err(format!("{host} has {} MB free, under this job's {need_gb} GB{qual}{claim_part} + the {} GB free-RAM floor{slice_part}", live_free_bytes / MIB, format_gb(floor)));
        }
        Ok(c)
    }

    /// What admission weighs for one job on `host`: the claims beside it, the free-RAM floor, the free RAM it needs (its need +
    /// the claims' rest + the floor), and whether its whole need with the claims' would pass the compute slice's MemoryMax.
    pub(crate) fn admission_terms(&self, host: &str, exclude_key: &str, need_bytes: u64, slice_budget_bytes: Option<u64>, floor_bytes: Option<u64>) -> (MemoryClaimSummary, u64, u64, bool) {
        let light = floor_bytes.is_some();
        let c = if light { self.claimed_for_admission(host, exclude_key, true) } else { self.memory_claimed(host, exclude_key) };
        let floor = floor_bytes.unwrap_or((self.policy.mem_floor_gb * GIB as f64) as u64);
        let free_need = need_bytes.saturating_add(c.rest_bytes).saturating_add(floor);
        let over_slice = (light || c.claimers > 0) && slice_budget_bytes.is_some_and(|b| need_bytes.saturating_add(c.whole_bytes) > b);
        (c, floor, free_need, over_slice)
    }

    /// The most memory need a new job could have and still be admitted on `host` (the terms of
    /// [`Self::check_memory_admission_with_need`] with no job): the free RAM less the claims' rest and the floor, and, once a
    /// claim holds memory there (or on a light node), no more than the compute slice's MemoryMax leaves beside what they hold.
    pub(crate) fn memory_room_bytes(&self, host: &str, live_free_bytes: u64, slice_budget_bytes: Option<u64>, floor_bytes: Option<u64>) -> u64 {
        let (c, _, free_need, _) = self.admission_terms(host, "", 0, slice_budget_bytes, floor_bytes);
        let room = live_free_bytes.saturating_sub(free_need);
        match slice_budget_bytes.filter(|_| floor_bytes.is_some() || c.claimers > 0) {
            Some(b) => room.min(b.saturating_sub(c.whole_bytes)),
            None => room,
        }
    }

    /// The free RAM `host` needs for this job when free RAM alone refuses it, with the same terms as
    /// [`Self::check_memory_admission_with_need`]; None when it is admitted, or when its compute slice's MemoryMax refuses it
    /// too, since more free RAM would not let it in. Node gc reads it to free a memory-backed hot store (node_gc).
    pub(crate) fn free_needed_bytes(&self, host: &str, exclude_key: &str, need_bytes: u64, live_free_bytes: u64, slice_budget_bytes: Option<u64>, floor_bytes: Option<u64>) -> Option<u64> {
        let (_, _, free_need, over_slice) = self.admission_terms(host, exclude_key, need_bytes, slice_budget_bytes, floor_bytes);
        (!over_slice && live_free_bytes < free_need).then_some(free_need)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn apply_lookup_output(&mut self, output: &str) -> Result<(String, BTreeMap<String, LookupObservation>), FabError> {
        let mut lines = output.lines();
        let boot = lines.next().map(str::trim).filter(|b| !b.is_empty()).ok_or_else(|| FabError::bad_request("lookup omitted boot id"))?.to_owned();
        let mut out = BTreeMap::new();
        for obs in lines.filter(|l| !l.trim().is_empty()).filter_map(parse_lookup_row) {
            if obs.state == "running" {
                if let Some(w) = obs.written_bytes { self.disk_written.insert(obs.key.clone(), w); }
                if let Some(m) = obs.memory_used_bytes { self.note_memory_used(&obs.key, m); }
            }
            out.insert(obs.key.clone(), obs);
        }
        Ok((boot, out))
    }

    pub fn unplace(&mut self, key: &str) {
        self.tmp.remove(key); self.memory_needs.remove(key); self.memory_used.remove(key); self.memory_read.remove(key); self.memory_grown.remove(key); self.memory_peak.remove(key); self.ramping.remove(key); self.disk_needs.remove(key); self.disk_written.remove(key);
    }
}

/// A job's MemoryHigh as a multiple of the memory it asked.
const MEMORY_HIGH_ASK_FACTOR: f64 = 4.0;
/// The same for its MemoryMax; 0: its ask sets no hard line.
const MEMORY_MAX_ASK_FACTOR: f64 = 0.0;

#[derive(Debug, Clone, PartialEq)]
pub struct MemoryPropsDoc {
    /// Whether the node's hot store is RAM: what a job writes there is charged to its cgroup and cannot be given back.
    pub hot_in_ram: bool,
    pub memory_ask_limits: bool, pub memory_high_ask_factor: f64, pub memory_max_ask_factor: f64,
    pub memory_bytes_asked: Option<u64>, pub isolated_memory_bytes: Option<u64>,
    pub need_bytes: u64, pub slice_bytes: Option<u64>, pub scratch_bytes: u64,
    pub unsandboxed: bool, pub tmp_tmpfs_mb: Option<u64>,
}

impl Default for MemoryPropsDoc {
    fn default() -> Self {
        Self {
            hot_in_ram: false,
            memory_ask_limits: true, memory_high_ask_factor: MEMORY_HIGH_ASK_FACTOR, memory_max_ask_factor: MEMORY_MAX_ASK_FACTOR,
            memory_bytes_asked: None, isolated_memory_bytes: None,
            need_bytes: 0, slice_bytes: None, scratch_bytes: 0,
            unsandboxed: false, tmp_tmpfs_mb: Some(0),
        }
    }
}

pub fn job_tmpfs_mb(doc: &MemoryPropsDoc) -> u64 {
    if doc.unsandboxed { 0 } else { doc.tmp_tmpfs_mb.unwrap_or(0) }
}

/// Compute systemd unit memory properties (`MemoryHigh`, `MemoryMax`) for start and resize.
pub fn memory_props(doc: &MemoryPropsDoc) -> Vec<String> {
    let mut props = Vec::new();
    let tmp = job_tmpfs_mb(doc).saturating_mul(MIB);
    let mut limit = doc.isolated_memory_bytes.filter(|&l| l > 0);
    if let Some(ask) = doc.memory_bytes_asked.filter(|&a| a > 0 && doc.memory_ask_limits) {
        if doc.hot_in_ram {
            props.push("MemoryHigh=infinity".to_owned());
        } else {
            props.push(format!("MemoryHigh={}", ((ask as f64 * doc.memory_high_ask_factor) as u64).saturating_add(tmp)));
            let max_ask = (ask as f64 * doc.memory_max_ask_factor) as u64;
            if max_ask > 0 { limit = Some(max_ask.saturating_add(tmp).min(limit.unwrap_or(u64::MAX))); }
        }
    }
    if !doc.unsandboxed {
        let slice = doc.slice_bytes.filter(|&b| b > 0);
        let need = doc.need_bytes.max(doc.memory_bytes_asked.unwrap_or(0));
        let ceiling = need.saturating_mul(8).max(slice.map_or(64 * GIB, |b| b / 4))
            .saturating_add(tmp).saturating_add(if doc.hot_in_ram { doc.scratch_bytes } else { 0 })
            .min(slice.map_or(u64::MAX, |b| b - b / 4));
        limit = Some(ceiling.min(limit.unwrap_or(u64::MAX)));
    }
    if let Some(m) = limit { props.push(format!("MemoryMax={m}")); }
    props
}


pub const CHANNEL_GRACE_S: u64 = 5;
pub const CHANNEL_SUSPECT_S: u64 = 30;
pub const CHANNEL_WRITE_S: u64 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchCallsDefaultOff {
    pub key: &'static str, pub default: bool, pub off_class: &'static str,
    pub flip_row: &'static str, pub until: &'static str, pub on_test: &'static str,
}

pub const NODE_WATCH_CALLS_DEFAULT_OFF: WatchCallsDefaultOff = WatchCallsDefaultOff {
    key: "service:node.watch_calls", default: false, off_class: "deliberate",
    flip_row: "task/23456", until: "2026-12-06", on_test: "rust/crates/fleetd-fab/tests/prior_hotfix_node_watch_pool.rs",
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelReply { pub rc: Option<i32>, pub stdout: Vec<u8>, pub stderr: Vec<u8> }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelTimings { pub grace: Duration, pub suspect: Duration, pub write: Duration }

impl Default for ChannelTimings {
    fn default() -> Self {
        Self { grace: Duration::from_secs(CHANNEL_GRACE_S), suspect: Duration::from_secs(CHANNEL_SUSPECT_S), write: Duration::from_secs(CHANNEL_WRITE_S) }
    }
}

type ReplySlot = Arc<(Mutex<Option<ChannelReply>>, Condvar)>;
type WriteMsg = (Vec<u8>, mpsc::SyncSender<io::Result<()>>);
struct ChannelState { calls_v1: bool, ended: bool, serial: u64, pending: HashMap<u64, ReplySlot>, unanswered: HashMap<u64, Instant> }
struct PipeWriter { tx: Option<mpsc::SyncSender<WriteMsg>> }

pub struct NodeWatchChannel {
    state: Mutex<ChannelState>, writing: Mutex<PipeWriter>,
    terminate: Arc<dyn Fn() + Send + Sync>, timings: ChannelTimings,
}

impl NodeWatchChannel {
    pub fn new(mut stdin: Box<dyn Write + Send>, terminate: Arc<dyn Fn() + Send + Sync>, timings: ChannelTimings) -> Self {
        let (tx, rx) = mpsc::sync_channel::<WriteMsg>(1);
        let _ = thread::Builder::new().name("fabd-watch-writer".to_owned()).spawn(move || {
            while let Ok((bytes, done)) = rx.recv() { let _ = done.send(stdin.write_all(&bytes).and_then(|()| stdin.flush())); }
        });
        Self {
            state: Mutex::new(ChannelState { calls_v1: false, ended: false, serial: 0, pending: HashMap::new(), unanswered: HashMap::new() }),
            writing: Mutex::new(PipeWriter { tx: Some(tx) }), terminate, timings,
        }
    }

    pub fn set_calls_v1(&self, ready: bool) { if let Ok(mut g) = self.state.lock() { g.calls_v1 = ready; } }
    pub fn calls_v1(&self) -> bool { self.state.lock().map(|g| g.calls_v1).unwrap_or(false) }
    pub fn is_ended(&self) -> bool { self.state.lock().map(|g| g.ended).unwrap_or(true) }
    pub fn unanswered_count(&self) -> usize { self.state.lock().map(|g| g.unanswered.len()).unwrap_or(0) }

    pub fn call(&self, script: &str, args: &[&str], timeout: Duration) -> Option<ChannelReply> {
        let body = base64_encode(json!({ "script": script, "args": args, "timeout": timeout.as_secs_f64() }).to_string().as_bytes());
        let (taken, slot, stale) = {
            let Ok(mut g) = self.state.lock() else { return None; };
            let stale = g.unanswered.values().map(|t| t.elapsed()).max().is_some_and(|e| e > self.timings.suspect);
            if g.ended || !g.calls_v1 || !g.unanswered.is_empty() { (None, None, stale) } else {
                g.serial += 1;
                let (id, slot): (u64, ReplySlot) = (g.serial, Arc::new((Mutex::new(None), Condvar::new())));
                g.pending.insert(id, Arc::clone(&slot));
                (Some(id), Some(slot), stale)
            }
        };
        if stale { self.close(); }
        let (ident, slot) = (taken?, slot?);
        let frame = format!("CALL {ident} {body}\n").into_bytes();
        let torn = {
            let Ok(pw) = self.writing.lock() else { return None; };
            if self.is_ended() { true } else if let Some(tx) = &pw.tx {
                let (dtx, drx) = mpsc::sync_channel(1);
                tx.send((frame, dtx)).is_err() || !matches!(drx.recv_timeout(self.timings.write), Ok(Ok(())))
            } else { true }
        };
        if torn {
            if let Ok(mut g) = self.state.lock() { g.pending.remove(&ident); }
            self.close();
            return None;
        }
        let deadline = Instant::now()
            .checked_add(timeout.saturating_add(self.timings.grace))
            .or_else(|| Instant::now().checked_add(Duration::from_secs(86_400 * 365)))
            .unwrap_or_else(Instant::now);
        let (slock, scv) = &*slot;
        let mut reply = slock.lock().ok()?;
        while reply.is_none() && !self.is_ended() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()).filter(|r| !r.is_zero()) else { break; };
            let (g, res) = scv.wait_timeout(reply, rem).unwrap_or_else(|e| e.into_inner());
            reply = g;
            if res.timed_out() { break; }
        }
        let got = reply.take();
        drop(reply);
        if got.is_none() {
            if let Ok(mut g) = self.state.lock() { if g.pending.remove(&ident).is_some() { g.unanswered.insert(ident, Instant::now()); } }
        }
        got
    }

    pub fn answer(&self, line: &[u8]) {
        let Ok(text) = std::str::from_utf8(line) else { return; };
        let mut parts = text.trim_end_matches(['\r', '\n']).split(' ');
        if parts.next() != Some("REPLY") { return; }
        let (Some(id_s), Some(rc_s), Some(out_b64), Some(err_b64)) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return; };
        if parts.next().is_some() { return; }
        let Ok(ident) = id_s.parse::<u64>() else { return; };
        let rc = if rc_s == "timeout" { None } else { match rc_s.parse::<i32>() { Ok(v) => Some(v), Err(_) => return } };
        let dec = |s: &str| if s.is_empty() { Ok(Vec::new()) } else { base64_decode_strict(s) };
        let (Ok(stdout), Ok(stderr)) = (dec(out_b64), dec(err_b64)) else { return; };
        if let Some(slot) = self.state.lock().ok().and_then(|mut g| { g.unanswered.remove(&ident); g.pending.remove(&ident) }) {
            if let Ok(mut r) = slot.0.lock() { *r = Some(ChannelReply { rc, stdout, stderr }); slot.1.notify_all(); }
        }
    }

    pub fn close(&self) {
        let waiters: Vec<ReplySlot> = self.state.lock().map(|mut g| { g.ended = true; g.pending.drain().map(|(_, s)| s).collect() }).unwrap_or_default();
        for slot in waiters { slot.1.notify_all(); }
        (self.terminate)();
        if let Ok(mut pw) = self.writing.lock() { pw.tx = None; }
    }
}

pub(crate) fn shell_quote(s: &str) -> String { format!("'{}'", s.replace('\'', "'\\''")) }
fn env_sh(node_root: &str) -> String {
    let q = shell_quote(node_root);
    format!("FABD_LOGIN_HOME=\"$HOME\"\ncase {q} in /*) R={q};; *) R=\"$HOME/\"{q};; esac\nHOME=\"$R/home\"\n[ ! -d \"$R/tools/bin\" ] || export PATH=\"$R/tools/bin:$PATH\"\nmkdir -p \"$HOME/fab/logs\" \"$HOME/fab/out\" \"$R/out\" \"$R/claims\" 2>/dev/null || true\n")
}
/// What the channel's ssh runs on the node.
fn watch_sh() -> String { format!("export FABD_LOGIN_HOME\nexec python3 -I -c {}\n", shell_quote(include_str!("watch_server.py"))) }

// Room for both 4 MiB capture streams after base64 encoding, plus framing.
const WATCH_LINE_MAX_BYTES: usize = 16 * 1024 * 1024;

const WATCH_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;

// Count the newline. On overflow both peers retire the stream, never dispatch a
// prefix or wait for the rest of an unterminated frame. EOF may finish a line.
fn read_watch_line_bounded(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<bool> {
    if buf.capacity() > WATCH_BUF_SHRINK_THRESHOLD {
        *buf = Vec::new();
    } else {
        buf.clear();
    }
    loop {
        let avail = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            return Ok(!buf.is_empty());
        }
        let remaining = max_bytes - buf.len();
        let chunk = &avail[..avail.len().min(remaining)];
        let newline = chunk.iter().position(|&b| b == b'\n');
        if newline.is_none() && avail.len() > remaining {
            buf.clear();
            return Err(io::Error::new(io::ErrorKind::InvalidData, "watch line too long"));
        }
        let take = newline.map_or(chunk.len(), |i| i + 1);
        buf.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

// Outside the shell exit-code range, but still a nonzero integer for older calls-v1 clients.
const WATCH_OUTPUT_LIMIT_RC: i32 = 256;
const WATCH_OUTPUT_LIMIT_MSG: &str = "watch output exceeded the capture limit";

#[cfg(test)]
mod watch_reply_tests {
    use super::*;

    #[test]
    fn watch_line_rejects_overflow_before_consuming_the_rest() {
        for input in [b"1234\nnext\n".as_slice(), b"123456789"] {
            let mut reader = BufReader::with_capacity(2, input);
            let mut buf = Vec::new();
            let err = read_watch_line_bounded(&mut reader, &mut buf, 4).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(buf.is_empty());
            assert_eq!(reader.fill_buf().unwrap()[0], input[4]);
        }
    }

    #[test]
    fn watch_line_bounds_only_the_first_frame_in_a_shared_buffer() {
        let mut input = b"ok!\n12345\n".as_slice();
        let mut buf = Vec::new();
        assert!(read_watch_line_bounded(&mut input, &mut buf, 4).unwrap());
        assert_eq!(buf, b"ok!\n");
        let err = read_watch_line_bounded(&mut input, &mut buf, 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(buf.is_empty());
        assert_eq!(input, b"12345\n");
    }
}

#[derive(Debug, Clone, Default)]
pub struct SshCallOpts<'a> { pub timeout: Option<Duration>, pub stdin_bytes: Option<&'a [u8]>, pub sensitive: bool, pub own: bool }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshOutput { pub rc: i32, pub stdout: String, pub stderr: String, pub via_watch: bool }
#[derive(Debug, Clone, Copy)]
pub enum NodeReadOp<'a> {
    Lookup { keys: &'a [&'a str] }, PlaceProbe, Capacity, Vitals,
    LogWindow { key: &'a str, offset: u64, limit: usize }, LogTail { key: &'a str, limit: usize },
    Qualification { key: &'a str }, HasArtifacts { key: &'a str },
}
#[derive(Debug, Clone)]
pub struct NodeRunnerConfig {
    pub node_root: String, pub ssh_cmd: Vec<String>, pub ssh_timeout: Duration,
    pub node_watch_calls: bool, pub channel_timings: ChannelTimings, pub max_probe_workers: usize,
    pub compute_slice: String,
    pub compute_memory_percent: f64,
    /// `CACHE_CREDIT_PRESSURE`: a capped slice's memory pressure under which its active page cache is room for a job.
    pub cache_credit_pressure_max_pct: f64,
    pub docker_slice: String,
    pub browsers_dir: String,
    /// `node.capability_probes` as the probe's shell (requirements::capability_probes_sh): its `probe NAME...` line is
    /// the node's `--require probe=NAME` evidence. Empty: no line, so the kind reads unknown.
    pub capability_probes: String,
    /// `node.min_free_gb`: the room a node keeps free (FabConfig); a job's files are held to the room left on its build
    /// disk above it (REMOTE_RUN_SH _fab_scratch_cap), so one job cannot fill the node's shared store.
    pub node_min_free_gb: u64,
}
/// placement.cache_credit_pressure_max_pct: the memory pressure (some avg10 and avg60, percent) of a capped slice
/// an active page cache stops counting as room at (mem_avail_sh).
pub const CACHE_CREDIT_PRESSURE: &str = "placement.cache_credit_pressure_max_pct";
pub const DEFAULT_CACHE_CREDIT_PRESSURE_MAX_PCT: f64 = 5.0;
pub(crate) fn cache_credit_pressure(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite() && (0.0..=100.0).contains(f))
}

fn nonempty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

impl NodeRunnerConfig {
    pub fn from_fab_config(cfg: &FabConfig) -> Self {
        let nr_exec = cfg.extra.get("executors").and_then(Value::as_object)
            .and_then(|map| map.values().find(|v| v.get("driver").and_then(Value::as_str) == Some("node-runner")));
        let node_root = nr_exec.and_then(|ex| nonempty_str(ex, "node_root")).unwrap_or("fab-node").to_owned();
        let mut ssh_cmd: Vec<String> = nr_exec.and_then(|ex| ex.get("ssh").and_then(Value::as_array))
            .map(|arr| arr.iter().filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)).collect())
            .unwrap_or_default();
        if let Some(path) = cfg.node_ssh_config.as_ref() {
            let p = path.to_string_lossy().into_owned();
            if ssh_cmd.is_empty() {
                ssh_cmd = vec!["ssh".into(), "-F".into(), p];
            } else {
                let (mut replaced, mut out, mut i) = (false, Vec::with_capacity(ssh_cmd.len() + 2), 0);
                while i < ssh_cmd.len() {
                    if (ssh_cmd[i] == "-F" && i + 1 < ssh_cmd.len()) || (ssh_cmd[i].starts_with("-F") && ssh_cmd[i].len() > 2) {
                        out.extend(["-F".into(), p.clone()]);
                        i += if ssh_cmd[i] == "-F" { 2 } else { 1 };
                        replaced = true;
                    } else {
                        out.push(ssh_cmd[i].clone());
                        i += 1;
                    }
                }
                if !replaced { out.splice(1..1, ["-F".into(), p]); }
                ssh_cmd = out;
            }
        }
        if !ssh_cmd.is_empty() {
            if ssh_cmd.last().map(String::as_str) == Some("--") { ssh_cmd.pop(); }
            if !ssh_cmd.iter().any(|s| s == "BatchMode=yes") { ssh_cmd.extend(["-o".into(), "BatchMode=yes".into()]); }
            ssh_cmd.push("--".into());
        }
        Self {
            node_root, ssh_cmd,
            ssh_timeout: Duration::from_millis(cfg.probe_timeout_ms.max(1_000)),
            node_watch_calls: cfg.node_watch_calls,
            channel_timings: ChannelTimings::default(), max_probe_workers: DEFAULT_PROBE_POOL_WORKERS,
            compute_slice: cfg.extra.get("node.compute_slice").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_COMPUTE_SLICE).to_owned(),
            compute_memory_percent: cfg.compute_memory_percent,
            cache_credit_pressure_max_pct: cache_credit_pressure(cfg.extra.get(CACHE_CREDIT_PRESSURE)).unwrap_or(DEFAULT_CACHE_CREDIT_PRESSURE_MAX_PCT),
            docker_slice: cfg.extra.get("node.docker_slice").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_DOCKER_SLICE).to_owned(),
            browsers_dir: configured_browsers_dir(cfg).unwrap_or_default(),
            capability_probes: crate::requirements::capability_probes_sh(cfg.extra.get(crate::requirements::CAPABILITY_PROBES_SETTING), crate::requirements::configured_userns_helper(&cfg.extra)).unwrap_or_default(),
            node_min_free_gb: cfg.node_min_free_gb,
        }
    }
}

/// `_fab_work_vol HOT`: the node's overflow volume (placement.disk_overflow), printed when it reads, beside the hot store
/// at HOT. It is the rendered disk policy's `work` role (`<state>/disk.json`, kept on the node by its gc pass), a leading
/// `~` read at the node login's home, when that is a directory on a filesystem of its own: each device read through
/// links (`$R/hot` is often a link to a RAM disk), so one filesystem is never counted twice. Shared by the probe's
/// `work_disk_kb` reading and the room a spilled job is given there (SPILL_ROOM_SH), so the two never disagree.
macro_rules! work_volume_sh {
    () => { r#"
_fab_work_vol() {
  local H=$1 WD L OD DD DJ="${FABD_STATE_ROOT:-${R:-$HOME}/state}/disk.json"
  [ -r "$DJ" ] || return 1
  WD=$(sed -n 's/.*"work": *{[^}]*"path": *"\([^"]*\)".*/\1/p' "$DJ" 2>/dev/null | head -1)
  L=${FABD_LOGIN_HOME:-}; [ -n "$L" ] || L=$(getent passwd "$(id -u)" 2>/dev/null | cut -d: -f6)
  case "$WD" in "~") WD=$L;; "~/"*) WD="$L/${WD#"~/"}";; esac
  case "$WD" in /*) ;; *) return 1;; esac
  [ -d "$WD" ] || return 1
  OD=$(stat -L -c '%d' -- "$WD" 2>/dev/null); DD=$(stat -L -c '%d' -- "$H" 2>/dev/null)
  [ -n "$OD" ] && [ -n "$DD" ] && [ "$OD" != "$DD" ] || return 1
  printf '%s %s\n' "$OD" "$WD"
}
"# };
}
/// Shared with node gc (REMOTE_GC_SH), which holds the overflow volume's warm slots to the target cap.
pub(crate) use work_volume_sh;

/// `_fab_cache_vol HOT ROOT`: where the overflow volume keeps the cache folders node gc moved there from this node root
/// (node_gc_remote.sh held_moves), `<volume>/fab-spill/.cache/<the root's own number>`, then `<repo key>/<name>`: two node
/// roots of one login never read, bind or remove each other's. Follows `work_volume_sh!`. Shared by gc and the sandbox.
macro_rules! cache_volume_sh {
    () => { r#"
_fab_cache_vol() {
  local WV RR
  WV=$(_fab_work_vol "$1") && RR=$(readlink -f -- "$2") && [ -n "$RR" ] && RR=$(printf '%s' "$RR" | cksum) || return 1
  printf '%s/fab-spill/.cache/%s\n' "${WV#* }" "${RR%% *}"
}
"# };
}
pub(crate) use cache_volume_sh;

// systemd names a-b.slice under a.slice/a-b.slice. Keep the runner and sensor on the same path rule.
macro_rules! compute_slice_path_sh {
    () => { r#"
_fab_slice_path() {
  local s="${1%.slice}" part prefix= path=; local -a parts
  case "$1" in -.slice) return 0;; *.slice) ;; *) return 1;; esac
  case "$s" in ''|.*|-*|*--*|*-|*[!a-zA-Z0-9:_.\\-]*) return 1;; esac
  IFS=- read -r -a parts <<< "$s"
  for part in "${parts[@]}"; do prefix="${prefix:+$prefix-}$part"; path="$path/$prefix.slice"; done
  printf '%s' "$path"
}
"# };
}

// The memory a job may use: MemAvailable, less what the memory nodes without CPUs (Optane, onlined as RAM) hold of
// it: their free memory, file cache and reclaimable slab. A box with such a node keeps fab's jobs off it. A list
// that cannot be read, or memory on no node with CPUs, leaves MemAvailable as it is; a CPU-less node that cannot
// be read leaves the figure unread.
macro_rules! mem_avail_sh {
    () => { r#"
_fab_node_list() { local IFS=, r i; for r in $1; do for ((i = ${r%-*}; i <= ${r#*-}; i++)); do printf ' %s' "$i"; done; done; }
# Bound cgroup bytes even on a stand-in tree. Reject malformed values before Bash arithmetic.
_fab_mem_bytes() {
  local LC_ALL=C
  [[ $1 =~ ^(0|[1-9][0-9]{0,18})$ && ( ${#1} -lt 19 || $1 < 9223372036854775808 ) ]]
}
_fab_mem_scalar() {
  local LC_ALL=C
  REPLY=
  [ -f "$1" ] && [ -r "$1" ] || return 1
  IFS= read -r -d '' -n 21 REPLY <"$1" && return 1
  REPLY=${REPLY%$'\n'}
  [[ $REPLY == max ]] || _fab_mem_bytes "$REPLY"
}
# Whether the cgroup's own memory.pressure reads under CP (hundredths of a percent, CACHE_CREDIT_PRESSURE) both now
# (some avg10) and over the last minute (some avg60). The kernel counts there the time tasks wait on reclaim and on
# refaults of a working set. Unread or malformed is no.
_fab_mem_calm() {
  local LC_ALL=C k a b rest
  [ -f "$1" ] && [ -r "$1" ] || return 1
  read -r k a b rest <"$1" || return 1
  [[ "$k $a $b" =~ ^some\ avg10=([0-9]{1,3})\.([0-9]{2})\ avg60=([0-9]{1,3})\.([0-9]{2})$ ]] || return 1
  (( 10#${BASH_REMATCH[1]}${BASH_REMATCH[2]} < ${CP:-0} && 10#${BASH_REMATCH[3]}${BASH_REMATCH[4]} < ${CP:-0} ))
}
# Discount only clean disk cache from this ancestor's current (REPLY): its inactive list, and its active one while the
# cgroup is calm. Which list a page is on says how lately it was read, not that a job needs it (a multi-gen LRU kernel
# moves GiB between them in seconds); the pressure says whether what reclaim took was needed.
# A missing or suspect snapshot leaves the full charge in place.
_fab_mem_discount() {
  local LC_ALL=C stat= k v extra clean file= shmem= inactive_file= active_file= file_dirty= file_writeback=
  [ -f "$1" ] && [ -r "$1" ] || return 0
  IFS= read -r -d '' -n 65536 stat <"$1" && return 0
  while read -r k v extra; do
    case "$k" in
      file|shmem|inactive_file|active_file|file_dirty|file_writeback)
        [[ -z ${!k} && -z $extra ]] && _fab_mem_bytes "$v" || return 0
        printf -v "$k" '%s' "$v";;
    esac
  done <<< "$stat"
  [[ $file && $shmem && $inactive_file && $file_dirty && $file_writeback ]] || return 0
  (( file <= REPLY && shmem <= file && inactive_file <= file )) || return 0
  if [ -n "$active_file" ] && (( active_file <= file )) && _fab_mem_calm "$2"; then
    inactive_file=$((inactive_file + active_file))
  fi
  clean=$((file - shmem))
  (( clean <= inactive_file )) || clean=$inactive_file
  # Subtract in stages: neither the busy counts nor cap + credit need ever be added.
  (( clean > file_dirty && clean - file_dirty > file_writeback )) || return 0
  REPLY=$((REPLY - (clean - file_dirty - file_writeback)))
}
_fab_mem_avail() {
  local nodes=${FABD_SYS_ROOT:-/sys}/devices/system/node free= cpus= mems= beside= slow= n k v
  local path=$USER_SLICE file cap room REPLY
  while read -r k v _; do [ "$k" != MemAvailable: ] || { free=$v; break; }; done <"${FABD_PROC_ROOT:-/proc}/meminfo"
  case "$free" in ''|*[!0-9]*) return 1;; esac
  [ ! -r "$nodes/has_cpu" ] || read -r cpus <"$nodes/has_cpu"
  [ ! -r "$nodes/has_memory" ] || read -r mems <"$nodes/has_memory"
  cpus="$(_fab_node_list "$cpus") "
  for n in $(_fab_node_list "$mems"); do case "$cpus" in *" $n "*) beside=1;; *) slow="$slow $n";; esac; done
  [ -n "$beside" ] || slow=
  for n in $slow; do
    v=$(awk '$3 ~ /^(MemFree|Active\(file\)|Inactive\(file\)|KReclaimable):$/ { kb += $4; seen++ }
      END { if (seen != 4) exit 1; printf "%.0f", kb }' "$nodes/node$n/meminfo") || return 1
    free=$((free - v))
  done
  # Walk only the job login's branch, including ancestors of a not-yet-created slice.
  # Each current already includes descendants and shmem. Compare room, never sum charges.
  if [ -r "$CG/cgroup.controllers" ]; then
    while [ -n "$path" ]; do
      cap=
      for file in "$CG$path/memory.max" "$CG$path/memory.high"; do
        [ -e "$file" ] || continue
        _fab_mem_scalar "$file" || return 1
        [ "$REPLY" != max ] || continue
        if [ -z "$cap" ] || [ "$REPLY" -lt "$cap" ]; then cap=$REPLY; fi
      done
      if [ -n "$cap" ]; then
        _fab_mem_scalar "$CG$path/memory.current" && [ "$REPLY" != max ] || return 1
        _fab_mem_discount "$CG$path/memory.stat" "$CG$path/memory.pressure"
        room=$(((cap - REPLY) / 1024))
        [ "$room" -ge "$free" ] || free=$room
      fi
      path=${path%/*}
    done
  fi
  # Zero reads as no answer and preserves stale room, even when a limit is exhausted.
  [ "$free" -gt 0 ] || free=1
  printf 'mem_avail_kb %s\n' "$free"
}
"# };
}

// A probe is one answer, whole within placement.probe_timeout_ms or none, so a step that a loaded box makes slow (a du of a
// leased slot, rustup, the declared capabilities) never holds back the reading placement needs. Each runs beside that
// reading into a pipe of its own; `_fab_drain FD` prints the lines it has by PD_MS after the script began and leaves the
// rest unsaid, which every reader takes as unread.
macro_rules! probe_drain_sh {
    () => { r#"
_fab_us() { local t=${EPOCHREALTIME:-}; REPLY=${t//[!0-9]/}; [ -n "$REPLY" ] || REPLY=$((SECONDS * 1000000)); }
_fab_us; PD_END=$((REPLY + ${PD_MS:-60000} * 1000))
_fab_drain() {
  local L= F=$1 N RC REPLY
  while :; do
    _fab_us; N=$((PD_END - REPLY)); [ "$N" -ge 10000 ] || N=10000
    printf -v N '%d.%06d' $((N / 1000000)) $((N % 1000000))
    IFS= read -r -t "$N" -u "$F" L; RC=$?
    [ "$RC" = 0 ] || break
    printf '%s\n' "$L"
  done
  [ "$RC" -gt 128 ] || [ -z "$L" ] || printf '%s\n' "$L"
  exec {F}<&-
}
"# };
}

pub(crate) const PROBE_SH: &str = concat!(probe_drain_sh!(), compute_slice_path_sh!(), hot_io_sh!(), mem_avail_sh!(), work_volume_sh!(), r#"{ read -r BOOT 2>/dev/null <"${FABD_PROC_ROOT:-/proc}/sys/kernel/random/boot_id" || read -r BOOT </proc/sys/kernel/random/boot_id; } && read -r LOAD </proc/loadavg && printf '%s\n%s\n' "$BOOT" "$LOAD" && {
printf 'clock %s\n' "${EPOCHSECONDS:--}"
# SIZE AVAIL MOUNT of the filesystem that holds $1, in KiB, as REPLY; one df.
_fab_df() { REPLY=; local F S A M; { read -r F; read -r F S F A F M; } < <(df -Pk -- "$1" 2>/dev/null) && [ -n "$M" ] && REPLY="$S $A $M"; }
CG=${FABD_CGROUP_ROOT:-/sys/fs/cgroup}
USER_MGR="$CG/user.slice/user-$UID.slice/user@$UID.service"
USER_SLICE=
if SLICE_PATH=$(_fab_slice_path "${CS:-}"); then USER_SLICE="/user.slice/user-$UID.slice/user@$UID.service$SLICE_PATH"; fi
# `outside_mem BYTES PATH` of each slice, service and scope outside fab's that holds a GiB or more the kernel
# cannot drop (its own pages and shared memory, no file cache): engine::booked_memory finds a booking's programs there by
# name. A slice that also holds fab's is looked into, never named; one under a GiB is not opened, so a quiet box costs one read each.
_fab_outside_mem() {
  local D P M K V B
  for D in "$CG$1"/*/; do
    D=${D%/}; P=${D#"$CG"}; M=
    case "$P" in "$USER_SLICE"|"$SLICE_PATH"|"$DOCKER_PATH") continue;; *.slice|*.service|*.scope) ;; *) continue;; esac
    read -r M <"$D/memory.current" && _fab_mem_bytes "$M" && [ "$M" -ge 1073741824 ] || continue
    case "$USER_SLICE/:$SLICE_PATH/:$DOCKER_PATH/" in "$P"/*|*":$P"/*) ;; *)
      B=0
      while read -r K V _; do case "$K" in anon|shmem) _fab_mem_bytes "$V" && B=$((B + V));; esac; done <"$D/memory.stat"
      [ "$B" -lt 1073741824 ] || printf 'outside_mem %s %s\n' "$B" "$P";;
    esac
    case "$P" in *.slice|*/user@*.service) _fab_outside_mem "$P";; esac
  done
}
DOCKER_PATH=$(_fab_slice_path "${DS:-}") || DOCKER_PATH=
# The free memory is read before and after it, and the lower one said: a server that loads or ends between two readings must
# never count as held and as free at once. Explicit failure, distinct from a legacy probe which never measured memory.
{ FA=$(_fab_mem_avail) && { _fab_outside_mem ''; FB=$(_fab_mem_avail); } && { [ "${FA#* }" -le "${FB#* }" ] || FA=$FB; printf '%s\n' "$FA"; }; } 2>/dev/null || printf 'mem_avail_kb -\n'
# Mains power for a light node's ac_only (crate::light_node::POWER_AC_KEY): 1 when a Mains or USB supply reads online, or
# a readable census proves no battery or input supply; 0 on battery; - unread.
PA=- PS_DIR="${FABD_SYS_ROOT:-/sys}/class/power_supply"
if [ -d "$PS_DIR" ] && [ -r "$PS_DIR" ] && [ -x "$PS_DIR" ]; then
  DESKTOP=1
  for S in "$PS_DIR"/*; do
    [ "$S" != "$PS_DIR/*" ] || continue
    T=; read -r T 2>/dev/null <"$S/type" || T=
    case "$T" in
      Battery|Unknown|'') DESKTOP=0;;
      Mains|USB) DESKTOP=0; O=; read -r O 2>/dev/null <"$S/online" || O=
        case "$O" in 1) PA=1;; 0) [ "$PA" = 1 ] || PA=0;; esac;;
    esac
  done
  [ "$DESKTOP" = 0 ] || PA=1
fi
printf 'power_ac %s\n' "$PA"
H="${R:-$HOME}/hot"; [ -e "$H" ] || H="${R:-$HOME}"
D=-; ! _fab_df "$H" || D=$REPLY; printf 'hot_disk_kb %s\n' "$D"
# The CPUs held apart for bookings of fixed cores: the hub gives back a hold its bookings no longer account for.
for BF in "$HOME"/fab/logs/own/book-*:0; do [ ! -e "$BF" ] || ! read -r BL _ <"$BF" || { BK=${BF##*/book-}; printf 'book_hold %s %s\n' "${BK%:0}" "$BL"; }; done
# The overflow work volume beside the hot store (placement.disk_overflow, _fab_work_vol): SIZE AVAIL DEV MOUNT, "-" when none reads.
# Then its mount point, the name the volume's disk health readings go by (engine overflow_health).
O=; WV=$(_fab_work_vol "$H") && _fab_df "${WV#* }" && O=$REPLY
if [ -n "$O" ]; then read -r S A OM <<<"$O"; printf 'work_disk_kb %s %s %s %s\n' "$S" "$A" "${WV%% *}" "$OM"; else printf 'work_disk_kb -\n'; fi
_fab_hot_io "$H" 2>/dev/null || :
# After the free space, each running attempt's leased warm slot as it is now (engine disk_claim_of credits a lease only
# against this reading, beside that free space): its lease lock names the holder, whose .lease says it leased it and
# whose .target names it; one du each, all at once, each bounded (SLOT_NOW_TIMEOUT_S), an unfinished one `-`.
SN="$H/target/.lease" LG="$HOME/fab/logs"
# Beside them, each unleased warm slot as its last exit left it (`slot_idle <repo key>.<n> BYTES`): the exit's .bytes
# reading, which a lease (_ct_lease) and every gc removal (slot_reap) drop before they touch the slot, while the slot has
# not changed since and no live holder names it (engine scratch_by_host nets a waiting job over it).
printf 'slot_idle_read\nslot_base_read\n'
# $2: the slots' root (else the hot store's), $3: the line's tag (else slot_idle).
_slot_idle() { local K=${1##*/} B= A= D TR=${2:-$H/target}
  K=${K%.bytes}; D="$TR/${K%.*}"; [ "${K##*.}" = 0 ] || D="$TR/$K"
  [ -f "$1" ] && [ ! -L "$1" ] && [ -d "$D" ] && ! [ "$D" -nt "$1" ] || return 0
  read -r A < "$TR/.lease/$K" 2>/dev/null || :
  case "$A" in ''|*[!A-Za-z0-9_-]*) ;; *) [ -r "$LG/$A.lease" ] && [ ! -e "$LG/$A.exit" ] && return 0;; esac
  read -r B < "$1" 2>/dev/null || return 0
  case "$B" in ''|*[!0-9]*) return 0;; esac
  # A shared folder is leased by no job: said apart, never as a slot one could take.
  if [ -e "$TR/.lease/$K.base" ]; then printf 'slot_base %s %s\n' "$K" "$B"; else printf '%s %s %s\n' "${3:-slot_idle}" "$K" "$B"; fi
}
if [ -d "$SN" ]; then
  # Legacy locks repo.1 and repo.1.0 can name one runner-written target. Collect holders before starting du:
  # a repeated path stays ambiguous and neither attempt gets credit (disk_claim_of falls back to cold).
  declare -A SLOT_OWNER=()
  for Q in "$SN"/*; do
    case "${Q##*/}" in *.bytes) _slot_idle "$Q"; continue;; *.stamps) continue;; esac
    [ -f "$Q" ] && [ ! -L "$Q" ] || continue
    A=; read -r A < "$Q" 2>/dev/null || :
    case "$A" in ''|*[!A-Za-z0-9_-]*) continue;; esac
    [ -r "$LG/$A.lease" ] && [ ! -e "$LG/$A.exit" ] || continue
    TD=; read -r TD < "$LG/$A.target" 2>/dev/null || :
    case "$TD" in /*) ;; *) continue;; esac
    # The same holder by its slot's name, as its lock and its own .target both say it: a slot missing from the idle ones is
    # leased only when a line here names who leases it (engine next_slots, placement.slot_pick_warm).
    K=${Q##*/}; D=${K%.*}; [ "${K##*.}" = 0 ] || D=$K
    [ "${TD##*/}" != "$D" ] || printf 'slot_held %s %s\n' "$K" "$A"
    if [ -n "${SLOT_OWNER[$TD]+seen}" ]; then SLOT_OWNER[$TD]=; else SLOT_OWNER[$TD]=$A; fi
  done
  exec {DUFD}< <( for TD in "${!SLOT_OWNER[@]}"; do
    A=${SLOT_OWNER[$TD]}; [ -n "$A" ] || continue
    { S=$(timeout -k 1 "${SLOT_NOW_TIMEOUT_S:-2}" du -sxk -- "$TD" 2>/dev/null) || S=; S=${S%%[!0-9]*}; printf 'slot_now_kb %s %s\n' "$A" "${S:--}"; } 2>/dev/null &
  done; wait )
fi
# The overflow volume's warm slots (<work volume>/fab-spill/.target, a spilled land gate's, _ct_lease; node gc holds them to
# the target cap): each unleased one as its last exit left it, `work_slot_idle <repo key>.<n> BYTES` after
# `work_slot_idle_read`, read as the hot store's are and never counted against the hot store's free space.
if [ -n "$O" ]; then
  printf 'work_slot_idle_read\n'
  OVS="${WV#* }/fab-spill/.target"
  for Q in "$OVS/.lease"/*.bytes; do _slot_idle "$Q" "$OVS" work_slot_idle; done
fi
# The warm slots kept in memory (ci.target_ram) that no job holds, read as those are: what a job refused for this node's memory may
# have of it (node_gc ram_slots_short_mb).
if [ -d "$H/target-ram/.lease" ]; then
  printf 'ram_slot_idle_read\n'
  for Q in "$H/target-ram/.lease"/*.bytes; do _slot_idle "$Q" "$H/target-ram" ram_slot_idle; done
fi
ST=${FABD_PROC_ROOT:-/proc}/stat
# The idle and all jiffies since boot, as TI and TA.
tk() { local K U N S I W Q SQ SL; TI=; while read -r K U N S I W Q SQ SL _; do [ "$K" = cpu ] || continue; TI=$I TA=$((U + N + S + I + W + Q + SQ + SL)); return 0; done <"$ST"; return 1; }
IDLE=-
if [ -r "$ST" ] && tk; then
  I0=$TI A0=$TA; W=${FABD_PROBE_CPU_WINDOW_S:-1}; [ "$W" = 0 ] || sleep "$W"
  if tk; then
    DI=$((TI - I0)) DA=$((TA - A0))
    if [ "$DA" -gt 0 ] && [ "$DI" -ge 0 ] && [ "$DI" -le "$DA" ]; then DI=$(((20000 * DI + DA) / (2 * DA))); printf -v IDLE '%d.%02d' $((DI / 100)) $((DI % 100)); fi
  fi
fi
printf 'cpu_idle_pct %s\n' "$IDLE"
# The weights where fab's jobs part from other logins' work: this login's user slice, and the sum of the other user slices.
WF=- WO=- US="$CG/user.slice/user-$UID.slice"
if [ -r "$US/cpu.weight" ] && read -r WF <"$US/cpu.weight"; then
  for S in "$CG"/user.slice/user-*.slice; do
    [ "$S" != "$US" ] && [ -r "$S/cpu.weight" ] && read -r V <"$S/cpu.weight" || continue
    [ "$WO" != - ] || WO=0; WO=$((WO + V))
  done
fi
printf 'cpu_weight %s %s\n' "$WF" "$WO"
PP=${FABD_PRESSURE_ROOT:-/proc/pressure}
psi() { V=-; [ -r "$1" ] || return 0; while read -r K M; do [ "$K" = "$2" ] || continue; for W in $M; do case $W in "$3"=*) V=${W#*=};; esac; done; break; done <"$1"; }
psi "$PP/cpu" some avg10; printf 'cpu_psi_some_avg10 %s\n' "$V"
psi "$PP/io" full avg60; printf 'io_psi_full_avg60 %s\n' "$V"
psi "$PP/memory" full avg60; printf 'mem_psi_full_avg60 %s\n' "$V"
for P in io:io mem:memory; do
  OWN=- ATT=
  if [ -r "$CG/cgroup.controllers" ] && [ -n "$USER_SLICE" ] && [ -d "$USER_MGR" ]; then
    OWN=
    for D in "$CG$USER_SLICE" "$CG$SLICE_PATH"; do
      [ -d "$D" ] || continue
      psi "$D/${P#*:}.pressure" full avg60
      OWN="$OWN $V"
      for A in "$D"/fab-att*.scope "$D"/*/fab-att*.scope; do
        [ -d "$A" ] || continue
        psi "$A/${P#*:}.pressure" full avg60
        ATT="$ATT $V"
      done
    done
    OWN=${OWN:- 0}
    OWN=${OWN# }
  fi
  printf 'fab_%s_psi_full_avg60 %s\n' "${P%%:*}" "$OWN"
  printf 'fab_att_%s_psi_full_avg60%s\n' "${P%%:*}" "$ATT"
done
_fab_cu() {
  local C=- M=- K V
  if [ -d "$1" ]; then
    if [ -r "$1/cpu.stat" ]; then while read -r K V; do [ "$K" != usage_usec ] || C=$V; done 2>/dev/null <"$1/cpu.stat"; fi
    if [ -r "$1/memory.current" ]; then read -r M <"$1/memory.current" || M=-; fi
  elif [ -r "$CG/cgroup.controllers" ]; then C=0 M=0
  fi
  printf 'compute %s %s %s\n' "$2" "${C:--}" "${M:--}"
}
# No user@$UID.service (sliceless init or login without a systemd user manager): fab's jobs run outside fab.slice, so
# their share is unknown, never 0. Same for an absent docker slice on a sliceless init (no user.slice).
if [ -n "$USER_SLICE" ] && [ -d "$USER_MGR" ]; then _fab_cu "$CG$USER_SLICE" user; else echo 'compute user - -'; fi
if P=$(_fab_slice_path "${DS:-}") && { [ -d "$CG$P" ] || [ -d "$CG/user.slice" ]; }; then _fab_cu "$CG$P" docker; else echo 'compute docker - -'; fi
if [ -n "${BD:-}" ]; then
  case "$BD" in /*) B=$BD;; *) B="${FABD_LOGIN_HOME:-$HOME}/${BD#/}";; esac
  if [ -d "$B" ]; then
    printf browsers
    for E in "$B"/*-[0-9]*; do N=${E##*/}; case "$N" in *[!a-z0-9_-]*) continue;; esac; [ -d "$E" ] && printf ' %s' "$N"; done
    printf '\n'
  else
    echo 'browsers -'
  fi
fi
[ -z "${DUFD:-}" ] || _fab_drain "$DUFD"
}"#);
// Probe the login's Rustup, not a checkout's overrides or the synthetic node-call HOME. Separate end markers
// distinguish positive empty inventory from absent or truncated proof. No rustup run rides the liveness probe: a
// loaded box holds one up past the probe's time and reads as down. A toolchain's targets are the rust-std-<target>
// lines of its lib/rustlib/components, the file `rustup target list --installed` reads; the default toolchain, and
// the host's triple where one was set, are in settings.toml, and rustup takes the machine's own triple otherwise.
// A list that cannot be read whole gets no end marker, so fab keeps its last one: a short or a long list places
// jobs wrongly.
pub(crate) const RUST_TARGET_SH: &str = r#"
(
    cd / || exit 1
    export HOME="${FABD_LOGIN_HOME:-$HOME}" LC_ALL=C
    [ -x "$HOME/.cargo/bin/rustup" ] || command -v rustup >/dev/null 2>&1 || { printf 'rustup absent\n'; exit 0; }
    RH="${RUSTUP_HOME:-$HOME/.rustup}" DEF= HOST="$HOSTTYPE-unknown-linux-gnu"
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in
            \[*) break;;
            default_toolchain*=*\"*\"*) DEF=${line#*\"}; DEF=${DEF%%\"*};;
            default_host_triple*=*\"*\"*) HOST=${line#*\"}; HOST=${HOST%%\"*};;
        esac
    done < "$RH/settings.toml"
    # What toolchain directory $1 holds, each target behind $2 and, given $3, once more behind that: added to OUT.
    held() {
        local line t
        # Custom toolchain links cannot prove a Rustup-managed target component.
        [ -d "$1" ] && [ ! -L "$1" ] || return 1
        while IFS= read -r line || [ -n "$line" ]; do
            case "$line" in rust-std-?*) t=${line#rust-std-};; *) continue;; esac
            OUT+="$2$t"$'\n'
            [ -z "$3" ] || OUT+="$3$t"$'\n'
            [ "${#OUT}" -lt "$LIMIT" ] || return 1
        done < "$1/lib/rustlib/components"
    }
    say() { printf '%s installed\n' "$1"; OUT=; "$1" && printf '%s\n%s end\n' "${OUT%$'\n'}" "$1"; }
    LIMIT=$1
    # A job that names no toolchain runs the default one: what another toolchain holds is not there for it.
    rust_target() { [ -n "$DEF" ] || return 1; held "$RH/toolchains/$DEF" "" "" || held "$RH/toolchains/$DEF-$HOST" "" ""; }
    rust_toolchain_target() {
        local dir tc short count=0
        for dir in "$RH"/toolchains/*; do
            tc=${dir##*/}
            [ -d "$dir" ] && [ ! -L "$dir" ] || continue
            [[ "$tc" =~ ^(stable|beta|nightly|[0-9]) && "$tc" =~ ^[a-zA-Z0-9_.-]+$ ]] || continue
            count=$((count+1)); [ "$count" -le 32 ] || return 1
            short=${tc%-"$HOST"}; [ "$short" != "$tc" ] || short=
            held "$dir" "$tc+" "${short:+$short+}" || return 1
        done
    }
    say rust_target; say rust_toolchain_target
) || :
"#;
const READ_LOG_WINDOW_SH: &str = r#"P="$HOME/fab/logs/$1.log"; [ -r "$P" ] || exit 3; dd if="$P" bs=1 skip="$2" count="$3" status=none"#;
const READ_LOG_TAIL_SH: &str = r#"P="$HOME/fab/logs/$1.log"; [ -r "$P" ] && tail -c "$2" "$P" || true"#;
const READ_QUAL_SH: &str = r#"P="$HOME/fab/logs/$1.qualification"; [ -r "$P" ] && cat "$P" || true"#;
const HAS_ARTIFACTS_SH: &str = r#"if [ -r "$HOME/fab/out/$1/.fabd-artifacts.json" ] || { [ -d "$R/out/$1" ] && [ -n "$(ls -A "$R/out/$1" 2>/dev/null)" ]; }; then echo HELD; else echo NONE; fi"#;
/// An attempt's output as one tar. It holds the directory's shared lock while it reads, which node gc's exclusive one waits out.
/// It never follows a symlink for output custody, and it marks nothing: that the node sent a tar does not say that anyone has it
/// (MARK_FETCHED_SH). Optional `$2` selects a verified cold output root instead of `$HOME/fab/out`.
const REMOTE_ARTIFACTS_TAR_SH: &str = concat!("_L=fl", "ock\n", r#"
BASE="${2:-$HOME/fab/out}"
D="$BASE/$1"
[ ! -L "$BASE" ] && [ -d "$BASE" ] && [ ! -L "$D" ] && [ -d "$D" ] && [ -f "$D/.fabd-artifacts.json" ] && [ ! -L "$D/.fabd-artifacts.json" ] || exit 3
cd -- "$D" || exit 1
exec 9<. && "$_L" -s -w 60 9 || { echo "fabd-node: the output is being removed or its lock cannot be taken" >&2; exit 1; }
[ . -ef "$D" ] && [ -f ./.fabd-artifacts.json ] && [ ! -L ./.fabd-artifacts.json ] || exit 3
if [ "${3+one}" ]; then
  F=$3; set -- ./.fabd-artifacts.json
  if [ -n "$F" ]; then
    [ -f "./tree/$F" ] && [ ! -L "./tree/$F" ] || exit 3
    set -- "$@" "./tree/$F"
  fi
else
  set -- ./.fabd-artifacts.json
  [ -e tree ] && set -- "$@" ./tree
fi
exec tar -cf - -- "$@"
"#);
/// Leaves .fab-fetched in attempt $1's output, by which node gc knows its receiver has it (node_gc_remote.sh out_fetched), only
/// while the manifest there has the sha256 $2 that receiver unpacked and checked. 3: no such output, or another one.
/// Optional `$3` selects a verified cold output root instead of `$HOME/fab/out`.
const MARK_FETCHED_SH: &str = concat!("_L=fl", "ock\n", r#"
BASE="${3:-$HOME/fab/out}"
D="$BASE/$1"; M=./.fabd-artifacts.json
[ ! -L "$BASE" ] && [ -d "$BASE" ] && [ ! -L "$D" ] && [ -d "$D" ] || exit 3
cd -- "$D" || exit 1
exec 9<. && "$_L" -s -w 10 9 || { echo "fabd-node: the output is being removed or its lock cannot be taken" >&2; exit 1; }
[ . -ef "$D" ] && [ -f "$M" ] && [ ! -L "$M" ] || exit 3
S=$(sha256sum < "$M") || exit 1
[ "${S%% *}" = "$2" ] || exit 3
[ ! -L .fab-fetched ] && touch -- .fab-fetched
"#);
const REMOTE_LOG_READ_SH: &str = r#"
F="$HOME/fab/logs/$1.log"
OFF="$2"
LIM="$3"
[ -f "$F" ] && [ ! -L "$F" ] && [ -r "$F" ] || exit 3
case "$OFF:$LIM" in *[!0-9:]*|:*|*:) exit 1;; esac
SZ=$(stat -c %s -- "$F") || exit 1
case "$SZ" in ''|*[!0-9]*) exit 1;; esac
printf '%s\n' "$SZ"
[ "$LIM" = "0" ] && exit 0
tail -c "+$((OFF + 1))" -- "$F" | head -c "$LIM"
"#;
const REQUIRE_PROBE_SH: &str = r#"echo "REQ-PROBE:$*""#;

fn probe_script_at(cfg: &NodeRunnerConfig, cache_credit_pct: f64, timeout: Duration, held: &str) -> String { probe_with(cfg, cache_credit_pct, timeout, held, "") }

/// `more`: a slow step of the caller's own, started beside the capability probes and under the same `TOOLS`.
fn probe_with(cfg: &NodeRunnerConfig, cache_credit_pct: f64, timeout: Duration, held: &str, more: &str) -> String {
    let bd = if valid_browsers_dir(&cfg.browsers_dir) { cfg.browsers_dir.as_str() } else { "" };
    let (caps, drain) = if cfg.capability_probes.is_empty() { (String::new(), "") } else {
        (format!("[ -z \"$TOOLS\" ] || exec {{CPFD}}< <( {{ {}\n}} 2>/dev/null )\n", cfg.capability_probes), " && { [ -z \"$TOOLS\" ] || _fab_drain \"$CPFD\"; }")
    };
    let bar = (cache_credit_pct * 100.0).round() as u64;
    format!("CS={}\nDS={}\nBD={}\nCP={bar}\nPD_MS={}\nHELD={}\nTOOLS=1; [ -z \"$HELD\" ] || {{ read -r BOOT </proc/sys/kernel/random/boot_id && [ \"$BOOT\" = \"$HELD\" ] && TOOLS=; }}\n{more}{caps}{PROBE_SH}{drain} && {{ {}:; }}", shell_quote(&cfg.compute_slice), shell_quote(&cfg.docker_slice), shell_quote(bd), timeout.as_millis() * 3 / 5, shell_quote(held), crate::cache_ram::probe_sh(GATE_LOCK_CMD) + crate::layers::probe_sh())
}

#[cfg(test)]
pub(crate) fn probe_script(cfg: &NodeRunnerConfig) -> String { probe_script_at(cfg, cfg.cache_credit_pressure_max_pct, Duration::from_secs(100), "") }

/// `drives`: the computer's drive wear is due (engine::drive_wear), read beside the rest.
pub(crate) fn placement_probe_script(cfg: &NodeRunnerConfig, cache_credit_pct: f64, timeout: Duration, held: &str, drives: bool) -> (String, String) {
    let mut rust = format!("[ -z \"$TOOLS\" ] || exec {{RTFD}}< <( {{ {RUST_TARGET_SH}\n}} 2>/dev/null )\n");
    let mut drain = "";
    if drives {
        rust = format!("exec {{DWFD}}< <( {{ {}\n}} 2>/dev/null )\n{rust}", crate::engine::drive_wear::ASK_SH);
        drain = "\n_fab_drain \"$DWFD\"";
    }
    (format!("{} || exit 1\n[ -z \"$TOOLS\" ] || _fab_drain \"$RTFD\"{drain}", probe_with(cfg, cache_credit_pct, timeout, held, &rust)), (crate::requirements::INSTALLED_TARGETS_LIMIT + 1).to_string())
}

pub struct NodeRunner {
    cfg: Arc<NodeRunnerConfig>,
    dial: Dial,
    /// CACHE_CREDIT_PRESSURE as the next probe reads it, the bits of an f64 (`follow_cache_credit`).
    cache_credit_pct: AtomicU64,
    watches: Arc<Mutex<HashMap<String, Arc<NodeWatchChannel>>>>, watch_tried: Mutex<HashMap<String, (Instant, Arc<NodeWatchChannel>)>>,
    placement_pool: Mutex<Option<Arc<ProbePool>>>,
}

fn valid_ssh_host(host: &str) -> Result<&str, FabError> {
    if host.is_empty() || host.starts_with('-') || host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(FabError::bad_request(format!("invalid ssh host '{host}'")));
    }
    Ok(host)
}

/// The hub's copy of an attempt's log while an adoption streams it anew over it: the longer of the two is kept, so one whose
/// node went before it gave the log whole again costs no line that was here.
struct HadLog { log: PathBuf, had: PathBuf }

impl HadLog {
    fn longer(a: &Path, b: &Path) -> bool { fs::metadata(a).is_ok_and(|a| fs::metadata(b).map_or(true, |b| a.len() > b.len())) }
    // writes: fleet's own
    fn aside(log: &Path) -> Self {
        let had = log.with_extension("log.had");
        // One a killed fabd left here may still be the longer.
        if !Self::longer(&had, log) { let _ = fs::rename(log, &had); }
        Self { log: log.to_owned(), had }
    }
}

impl Drop for HadLog {
    // writes: fleet's own
    fn drop(&mut self) {
        let _ = if Self::longer(&self.had, &self.log) { fs::rename(&self.had, &self.log) } else { fs::remove_file(&self.had) };
    }
}

fn valid_remote_key(key: &str) -> Result<&str, FabError> {
    let seg = crate::path_segment(key)?;
    if seg.starts_with('-') || seg.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(FabError::bad_request(format!("invalid remote job key '{key}'")));
    }
    Ok(seg)
}

/// The remote command, and what its stdin must begin with. The command is one argument to ssh here and to the node's shell
/// there, each bounded by MAX_ARG_STRLEN (node gc's script and lists passed it: "Argument list too long"), so one that
/// would not fit is a short reader and the script goes first on stdin. The args stay on the command line while they fit:
/// a run is known to be alive by the attempt id in its argv (_fab_alive, node gc att_live). Past that they go with the
/// script. `read -N` takes exactly those bytes, so what the caller feeds after them is the script's; a script that did not
/// arrive whole does not run.
fn remote_exec_cmd(node_root: &str, script: &str, args: &[&str]) -> (String, Vec<u8>) {
    let script = format!("{}{}", env_sh(node_root), script);
    let quoted = args.iter().map(|a| format!(" {}", shell_quote(a))).collect::<String>();
    let whole = format!("bash -c {} fabd-exec{quoted}", shell_quote(&script));
    if whole.len() < MAX_ARG_STRLEN {
        return (whole, Vec::new());
    }
    let fed = |lead: String, args: &str| {
        let reader = format!(
            r#"LC_ALL=C IFS= read -r -N {} _FAB_SH; case $_FAB_SH in *"{SCRIPT_END}") eval "$_FAB_SH";; *) echo "fabd-node: the script did not arrive whole" >&2; exit 125;; esac"#,
            lead.len()
        );
        (format!("bash -c {} fabd-exec{args}", shell_quote(&reader)), lead.into_bytes())
    };
    let with_args = fed(format!("{script}\n{SCRIPT_END}"), &quoted);
    if with_args.0.len() < MAX_ARG_STRLEN {
        return with_args;
    }
    fed(format!("set --{quoted}\n{script}\n{SCRIPT_END}"), "")
}
const SCRIPT_END: &str = "#fab-script-end";

/// An ssh argv and who it may dial: every connection to a node is built from one (`ssh_base_cmd`, the ship's push), so none
/// goes around `NodeContact::refusal`.
///
/// A machine lent for a time (crate::lent) is dialed by `lent` and its row's own words, never by `argv`: no config, key or agent
/// of this login reaches it.
#[derive(Clone)]
struct Dial { argv: Vec<String>, lent: Vec<String>, contact: Arc<crate::node_contact::NodeContact> }

impl Dial {
    /// The argv that ends before the host, and the node root there: a lent machine's own over `node_root`.
    fn to<'a>(&self, host: &str, node_root: &'a str) -> (Vec<String>, std::borrow::Cow<'a, str>) {
        match self.contact.lent_dial(host) {
            Some((words, root)) => (self.lent.iter().cloned().chain(words).chain(["--".to_owned()]).collect(), root.into()),
            None => (self.argv.clone(), node_root.into()),
        }
    }

    /// Whether there is any way to `host`: the configured ssh, or its own as a lent machine.
    fn reaches(&self, host: &str) -> bool { !self.argv.is_empty() || self.contact.lent_dial(host).is_some() }

    fn may(&self, host: &str) -> Result<(), FabError> {
        self.contact.refusal(host, &self.argv).map_or(Ok(()), |why| Err(FabError::new(ErrorCode::Unavailable, why)))
    }
}

impl std::ops::Deref for Dial { type Target = Vec<String>; fn deref(&self) -> &Vec<String> { &self.argv } }

/// `ssh_fed_cmd` for a caller that feeds its command no script: one too long for an argument is refused by its size.
fn ssh_base_cmd(ssh: &Dial, host: &str, node_root: &str, script: &str, args: &[&str]) -> Result<Command, FabError> {
    let (cmd, lead) = ssh_fed_cmd(ssh, host, node_root, script, args)?;
    if !lead.is_empty() {
        return Err(FabError::new(ErrorCode::TooLarge, format!("the script for {host} and its arguments are {} bytes, past the {MAX_ARG_STRLEN}-byte bound on one argument", lead.len())));
    }
    Ok(cmd)
}

/// The command for `script` on `host`, and the bytes its stdin must begin with (remote_exec_cmd; none when it fits).
fn ssh_fed_cmd(ssh: &Dial, host: &str, node_root: &str, script: &str, args: &[&str]) -> Result<(Command, Vec<u8>), FabError> {
    valid_ssh_host(host)?;
    ssh.may(host)?;
    let (argv, node_root) = ssh.to(host, node_root);
    let Some((prog, base_args)) = argv.split_first() else {
        return Err(FabError::internal("node runner has no ssh command configured"));
    };
    let mut cmd = Command::new(prog);
    let (remote, lead) = remote_exec_cmd(&node_root, script, args);
    cmd.args(base_args).arg(host).arg(remote);
    Ok((cmd, lead))
}

fn run_ssh_fed((cmd, mut lead): (Command, Vec<u8>), host: &str, stdin: Option<&[u8]>, timeout: Duration, err_code: ErrorCode) -> Result<SshOutput, FabError> {
    if lead.is_empty() {
        return run_ssh_bounded(cmd, host, stdin, timeout, err_code);
    }
    lead.extend_from_slice(stdin.unwrap_or_default());
    run_ssh_bounded(cmd, host, Some(&lead), timeout, err_code)
}

fn run_ssh_bounded(mut cmd: Command, host: &str, stdin: Option<&[u8]>, timeout: Duration, err_code: ErrorCode) -> Result<SshOutput, FabError> {
    let b = bounded(&mut cmd, stdin, timeout)
        .map_err(|e| FabError::new(err_code, format!("ssh spawn failed for {host}: {e}")))?;
    if !b.finished() {
        return Err(FabError::new(err_code, format!("ssh call timed out on {host}")));
    }
    Ok(SshOutput { rc: b.code().unwrap_or(255), stdout: b.out_text(), stderr: b.err_text().trim().to_owned(), via_watch: false })
}

fn fetch_artifacts_tar_with(
    ssh: &Dial,
    host: &str,
    node_root: &str,
    attempt_key: &str,
    (root, only): (Option<&str>, Option<&str>),
    max_bytes: usize,
    ssh_timeout: Duration,
) -> Result<Option<Vec<u8>>, FabError> {
    valid_ssh_host(host)?;
    valid_remote_key(attempt_key)?;
    if let Some(r) = root {
        crate::cold_outputs::valid_cold_out_root(r)?;
    }
    if !ssh.reaches(host) {
        return Ok(None);
    }
    // $2 "" is the fast output folder; a $3, even "", sends the manifest and that one file, not the tree.
    let args: Vec<&str> = match (root, only) {
        (r, Some(one)) => vec![attempt_key, r.unwrap_or_default(), one],
        (Some(r), None) => vec![attempt_key, r],
        (None, None) => vec![attempt_key],
    };
    let mut cmd = ssh_base_cmd(ssh, host, node_root, REMOTE_ARTIFACTS_TAR_SH, &args)?;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;
    let mut child = cmd.spawn().map_err(|e| {
        FabError::new(
            ErrorCode::ExecutorUnreachable,
            format!("ssh artifact fetch spawn failed for {host}: {e}"),
        )
    })?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| FabError::internal("artifact fetch missing stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| FabError::internal("artifact fetch missing stderr"))?;
    let overflowed = Arc::new(AtomicBool::new(false));
    let overflow_flag = Arc::clone(&overflowed);
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.by_ref().take(8192).read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).trim().to_owned()
    });
    let out_reader = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65_536];
        loop {
            let n = stdout.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            if buf.len().saturating_add(n) > max_bytes {
                overflow_flag.store(true, Ordering::SeqCst);
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(buf)
    });
    let timeout = ssh_timeout.max(Duration::from_secs(300));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if overflowed.load(Ordering::SeqCst) {
            stop_group(&mut child);
            break None;
        }
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            stop_group(&mut child);
            break None;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stderr_text = err_reader.join().unwrap_or_default();
    let tar_bytes = out_reader
        .join()
        .map_err(|_| FabError::internal("artifact stdout reader panicked"))??;
    if overflowed.load(Ordering::SeqCst) {
        return Err(FabError::new(
            ErrorCode::TooLarge,
            "artifact stream exceeds max_raw_stream_bytes",
        ));
    }
    let Some(status) = status else {
        return Err(FabError::new(
            ErrorCode::ExecutorUnreachable,
            format!("artifact tar fetch timed out on {host}"),
        ));
    };
    let rc = status.code().unwrap_or(255);
    if rc == 3 {
        return Ok(None);
    }
    if rc == 255 {
        return Err(FabError::new(
            ErrorCode::ExecutorUnreachable,
            format!("{host} unreachable fetching artifacts: {stderr_text}"),
        ));
    }
    if rc != 0 {
        return Err(FabError::internal(format!(
            "artifact tar fetch on {host} exited {rc}: {stderr_text}"
        )));
    }
    if tar_bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(tar_bytes))
}

fn cleanup_watch_child(
    child: &Mutex<Option<Child>>,
    watches: &Mutex<HashMap<String, Arc<NodeWatchChannel>>>,
    host: &str,
    ch: &Arc<NodeWatchChannel>,
) {
    ch.close();
    if let Ok(mut slot) = child.lock() {
        if let Some(mut c) = slot.take() { stop_group(&mut c); }
    }
    if let Ok(mut g) = watches.lock() {
        if g.get(host).is_some_and(|c| Arc::ptr_eq(c, ch)) { g.remove(host); }
    }
}

impl NodeRunner {
    pub fn new(cfg: NodeRunnerConfig) -> Self { Self { dial: Dial { argv: cfg.ssh_cmd.clone(), lent: crate::lent::base_argv(), contact: Arc::default() }, cache_credit_pct: AtomicU64::new(cfg.cache_credit_pressure_max_pct.to_bits()), cfg: Arc::new(cfg), watches: Arc::new(Mutex::new(HashMap::new())), placement_pool: Mutex::new(None), watch_tried: Mutex::new(HashMap::new()) } }
    /// The daemon's: it dials only whom the configuration's `NodeContact` lets it.
    pub fn for_config(config: &FabConfig) -> Self {
        let mut runner = Self::new(NodeRunnerConfig::from_fab_config(config));
        runner.dial.contact = Arc::clone(&config.node_contact);
        runner.dial.lent = dial_argv(config, &crate::lent::base_argv());
        runner
    }
    /// Close the standing watch on a node the inventory no longer names.
    pub(crate) fn drop_watch(&self, host: &str) {
        if let Some(ch) = self.watches.lock().ok().and_then(|mut g| g.remove(host)) { ch.close(); }
    }
    /// The next probe's page cache bar: `live`, what config.set stored, else the policy file's as this fabd started.
    pub(crate) fn follow_cache_credit(&self, live: Option<&Value>) {
        self.cache_credit_pct.store(cache_credit_pressure(live).unwrap_or(self.cfg.cache_credit_pressure_max_pct).to_bits(), Ordering::Relaxed);
    }
    fn cache_credit(&self) -> f64 { f64::from_bits(self.cache_credit_pct.load(Ordering::Relaxed)) }
    pub(crate) fn is_remote_enabled(&self) -> bool { !self.cfg.ssh_cmd.is_empty() || self.dial.contact.any_lent() }
    /// Whether there is any way to `host` (`Dial::reaches`).
    pub(crate) fn reaches(&self, host: &str) -> bool { self.dial.reaches(host) }
    pub fn start_placement_probes(&self) {
        if let Ok(mut g) = self.placement_pool.lock() { if g.is_none() { *g = Some(Arc::new(ProbePool::new(self.cfg.max_probe_workers, "fabd-place-probe"))); } }
    }
    pub fn stop_placement_probes(&self) { if let Some(pool) = self.placement_pool.lock().ok().and_then(|mut g| g.take()) { pool.shutdown_nowait(); } }

    pub fn watch(&self, nodes: &[String], wake: Arc<dyn Fn() + Send + Sync>) {
        if !self.cfg.node_watch_calls || self.cfg.ssh_cmd.is_empty() { return; }
        let want: HashSet<&str> = nodes.iter().map(String::as_str).collect();
        let to_close: Vec<Arc<NodeWatchChannel>> = self.watches.lock().map(|mut g| {
            let drop_keys: Vec<String> = g.keys().filter(|k| !want.contains(k.as_str())).cloned().collect();
            drop_keys.into_iter().filter_map(|k| g.remove(&k)).collect()
        }).unwrap_or_default();
        for ch in to_close { ch.close(); }
        for host in nodes {
            if !self.watches.lock().map(|g| g.get(host).is_none_or(|c| c.is_ended())).unwrap_or(false) { continue; }
            let Ok(mut tried) = self.watch_tried.lock() else { return };
            // A node whose channel never said it serves (no python3, or no node at all) is asked twenty times as rarely.
            if tried.get(host).is_some_and(|(at, ch)| at.elapsed() < self.cfg.channel_timings.suspect * if ch.calls_v1() { 1 } else { 20 }) { continue; }
            if let Some(ch) = self.spawn_watch(host, Arc::clone(&wake)) { tried.insert(host.clone(), (Instant::now(), ch)); }
        }
    }

    fn spawn_watch(&self, host: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Arc<NodeWatchChannel>> {
        if self.dial.contact.lent(host).is_some() { return None; } // nothing of fab's is installed there to watch with
        let mut cmd = ssh_base_cmd(&self.dial, host, &self.cfg.node_root, &watch_sh(), &[]).ok()?;
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None).ok()?;
        let mut child = cmd.spawn().ok()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            stop_group(&mut child);
            return None;
        };
        let child_arc = Arc::new(Mutex::new(Some(child)));
        let kill_child = Arc::clone(&child_arc);
        let channel = Arc::new(NodeWatchChannel::new(
            Box::new(stdin),
            Arc::new(move || {
                if let Ok(mut slot) = kill_child.lock() {
                    if let Some(c) = slot.as_mut() {
                        let _ = fleetd_infra::isolation::kill_process_group(c.id());
                        let _ = c.kill();
                    }
                }
            }),
            self.cfg.channel_timings,
        ));
        if let Some(prev) = self.watches.lock().ok().and_then(|mut g| g.insert(host.to_owned(), Arc::clone(&channel))) {
            prev.close();
        }
        let (watches, host_owned, ch_reader, reader_child) = (Arc::clone(&self.watches), host.to_owned(), Arc::clone(&channel), Arc::clone(&child_arc));
        if thread::Builder::new().name(format!("fabd-watch-{host}")).spawn(move || {
            let (mut reader, mut buf) = (BufReader::new(stdout), Vec::new());
            while let Ok(true) = read_watch_line_bounded(&mut reader, &mut buf, WATCH_LINE_MAX_BYTES) {
                if buf.starts_with(b"REPLY ") { ch_reader.answer(&buf); }
                else if buf.starts_with(b"WATCHING") { ch_reader.set_calls_v1(buf.split(|&b| b.is_ascii_whitespace()).any(|w| w == b"calls-v1")); wake(); }
            }
            cleanup_watch_child(&reader_child, &watches, &host_owned, &ch_reader);
        }).is_err() {
            cleanup_watch_child(&child_arc, &self.watches, host, &channel);
        }
        Some(channel)
    }

    pub fn watch_ready(&self, host: &str) -> bool {
        self.watches.lock().ok().and_then(|g| g.get(host).cloned()).is_some_and(|ch| ch.calls_v1() && !ch.is_ended() && ch.unanswered_count() == 0)
    }
    pub fn close_watches(&self) {
        for ch in self.watches.lock().map(|mut g| g.drain().map(|(_, c)| c).collect::<Vec<_>>()).unwrap_or_default() { ch.close(); }
    }

    fn call_watch_with(cfg: &NodeRunnerConfig, watches: &Mutex<HashMap<String, Arc<NodeWatchChannel>>>, host: &str, script: &str, args: &[&str], timeout: Option<Duration>) -> Option<Result<SshOutput, FabError>> {
        if !cfg.node_watch_calls { return None; }
        let ch = watches.lock().ok().and_then(|g| g.get(host).cloned())?;
        if !ch.calls_v1() || ch.is_ended() { return None; }
        let script = format!("{}{}", env_sh(&cfg.node_root), script);
        if script.len() >= MAX_ARG_STRLEN { return None; } // the watcher runs it as one argument; ssh feeds it over stdin
        let reply = ch.call(&script, args, timeout.unwrap_or(cfg.ssh_timeout))?;
        let rc = reply.rc.filter(|&c| c != 255)?;
        if rc == WATCH_OUTPUT_LIMIT_RC {
            // The command answered; retrying via direct SSH would bypass the capture limit.
            return Some(Err(FabError::internal(format!("watch call on {host}: {WATCH_OUTPUT_LIMIT_MSG}"))));
        }
        Some(Ok(SshOutput { rc, stdout: String::from_utf8_lossy(&reply.stdout).into_owned(), stderr: String::from_utf8_lossy(&reply.stderr).trim().to_owned(), via_watch: true }))
    }

    fn ssh_with(cfg: &NodeRunnerConfig, dial: &Dial, host: &str, script: &str, args: &[&str], opts: SshCallOpts<'_>) -> Result<SshOutput, FabError> {
        let cmd = ssh_fed_cmd(dial, host, &cfg.node_root, script, args)?;
        run_ssh_fed(cmd, host, opts.stdin_bytes, opts.timeout.unwrap_or(cfg.ssh_timeout), ErrorCode::Internal)
    }

    pub fn ssh_read(&self, host: &str, script: &str, args: &[&str], timeout: Option<Duration>) -> Result<SshOutput, FabError> {
        if let Some(done) = Self::call_watch_with(&self.cfg, &self.watches, host, script, args, timeout) { return done; }
        self.ssh(host, script, args, SshCallOpts { timeout, ..SshCallOpts::default() })
    }
    pub fn ssh(&self, host: &str, script: &str, args: &[&str], opts: SshCallOpts<'_>) -> Result<SshOutput, FabError> { Self::ssh_with(&self.cfg, &self.dial, host, script, args, opts) }

    /// Run `script` on `host` under an explicit per-node `node_root` (or the executor default when `None`).
    pub(crate) fn ssh_in_root(
        &self,
        host: &str,
        node_root: Option<&str>,
        script: &str,
        args: &[&str],
        opts: SshCallOpts<'_>,
    ) -> Result<SshOutput, FabError> {
        let root = node_root.filter(|r| !r.is_empty()).unwrap_or(&self.cfg.node_root);
        let cmd = ssh_fed_cmd(&self.dial, host, root, script, args)?;
        run_ssh_fed(cmd, host, opts.stdin_bytes, opts.timeout.unwrap_or(self.cfg.ssh_timeout), ErrorCode::Internal)
    }

    /// Remove one ended input's kept blobs (and `.x` copies) and legacy tars from `host`'s hot store.
    pub(crate) fn drop_input_on_node(
        &self,
        host: &str,
        node_root: Option<&str>,
        blobs: &[String],
        tars: &[String],
    ) -> Result<(u64, u64), FabError> {
        let mut payload = Vec::new();
        for sha in blobs {
            validate_sha256_hex(sha)?;
            push_nul(&mut payload, &[b"B", sha.as_bytes()]);
        }
        for sha in tars {
            validate_sha256_hex(sha)?;
            push_nul(&mut payload, &[b"T", sha.as_bytes()]);
        }
        if payload.is_empty() {
            return Ok((0, 0));
        }
        let out = self.ssh_in_root(
            host,
            node_root,
            DROP_INPUT_SH,
            &[],
            SshCallOpts { stdin_bytes: Some(&payload), ..SshCallOpts::default() },
        )?;
        if out.rc != 0 {
            return Err(input_ssh_error(host, "input-drop", &out));
        }
        let line = out.stdout.trim();
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() == 3 && parts[0] == "DROPPED" {
            if let (Ok(bn), Ok(tn)) = (parts[1].parse::<u64>(), parts[2].parse::<u64>()) {
                return Ok((bn, tn));
            }
        }
        Err(FabError::internal(format!("input-drop on {host} returned unexpected output: {line}")))
    }

    /// Stream an attempt's collected artifact tar from `host` (fast dir when `root` is `None`, else verified cold root).
    pub(crate) fn fetch_artifacts_tar_raw(
        &self,
        host: &str,
        node_root: Option<&str>,
        attempt_key: &str,
        root: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        fetch_artifacts_tar_with(&self.dial, host, node_root.filter(|r| !r.is_empty()).unwrap_or(&self.cfg.node_root), attempt_key, (root, None), max_bytes, self.cfg.ssh_timeout)
    }

    pub fn read_op(&self, host: &str, op: NodeReadOp<'_>, timeout: Option<Duration>) -> Result<SshOutput, FabError> {
        match op {
            NodeReadOp::Lookup { keys } => {
                for key in keys { valid_remote_key(key)?; }
                self.ssh_read(host, &lookup_sh(), keys, timeout)
            }
            NodeReadOp::PlaceProbe => {
                let (script, limit) = placement_probe_script(&self.cfg, self.cache_credit(), timeout.unwrap_or(self.cfg.ssh_timeout), "", false);
                self.ssh_read(host, &script, &[&limit], timeout)
            }
            NodeReadOp::Capacity | NodeReadOp::Vitals => self.ssh_read(host, &probe_script_at(&self.cfg, self.cache_credit(), timeout.unwrap_or(self.cfg.ssh_timeout), ""), &[], timeout),
            NodeReadOp::LogWindow { key, offset, limit } => { valid_remote_key(key)?; let (o, l) = (offset.to_string(), limit.to_string()); self.ssh_read(host, READ_LOG_WINDOW_SH, &[key, &o, &l], timeout) }
            NodeReadOp::LogTail { key, limit } => { valid_remote_key(key)?; let l = limit.to_string(); self.ssh_read(host, READ_LOG_TAIL_SH, &[key, &l], timeout) }
            NodeReadOp::Qualification { key } => { valid_remote_key(key)?; self.ssh_read(host, READ_QUAL_SH, &[key], timeout) }
            NodeReadOp::HasArtifacts { key } => { valid_remote_key(key)?; self.ssh_read(host, HAS_ARTIFACTS_SH, &[key], timeout) }
        }
    }

    /// `held`: the boot whose tool readings each host need not say again (`probe_script_at`); empty asks them.
    pub fn place_probe(&self, hosts: &[String], requires: &[String], timeout: Option<Duration>, held: &str, drives: bool) -> BTreeMap<String, Result<SshOutput, FabError>> {
        let (cfg, dial, watches, reqs) = (Arc::clone(&self.cfg), self.dial.clone(), Arc::clone(&self.watches), requires.to_vec());
        let (script, limit) = placement_probe_script(&cfg, self.cache_credit(), timeout.unwrap_or(cfg.ssh_timeout), held, drives);
        self.place_probe_with(hosts, move |host| {
            if reqs.is_empty() {
                if let Some(done) = Self::call_watch_with(&cfg, &watches, host, &script, &[&limit], timeout) { return done; }
                Self::ssh_with(&cfg, &dial, host, &script, &[&limit], SshCallOpts { timeout, ..SshCallOpts::default() })
            } else {
                let refs: Vec<&str> = reqs.iter().map(String::as_str).collect();
                Self::ssh_with(&cfg, &dial, host, REQUIRE_PROBE_SH, &refs, SshCallOpts { timeout, ..SshCallOpts::default() })
            }
        })
    }

    pub fn place_probe_with<F>(&self, hosts: &[String], f: F) -> BTreeMap<String, Result<SshOutput, FabError>>
    where F: Fn(&str) -> Result<SshOutput, FabError> + Send + Sync + 'static {
        if hosts.is_empty() { return BTreeMap::new(); }
        if hosts.len() == 1 { return BTreeMap::from([(hosts[0].clone(), f(&hosts[0]))]); }
        let shared = self.placement_pool.lock().ok().and_then(|g| g.clone());
        let scoped = shared.is_none().then(|| Arc::new(ProbePool::new(hosts.len().min(self.cfg.max_probe_workers), "fabd-place-probe")));
        let pool = shared.as_ref().or(scoped.as_ref()).expect("probe pool");
        let (f_arc, state, expected) = (Arc::new(f), Arc::new((Mutex::new(BTreeMap::new()), Condvar::new())), hosts.len());
        for host in hosts {
            let (h, func, st) = (host.clone(), Arc::clone(&f_arc), Arc::clone(&state));
            if !pool.submit(move || { let res = func(&h); if let Ok(mut g) = st.0.lock() { g.insert(h, res); st.1.notify_all(); } }) {
                let res = f_arc(host);
                if let Ok(mut g) = state.0.lock() { g.insert(host.clone(), res); }
            }
        }
        let mut g = state.0.lock().unwrap_or_else(|e| e.into_inner());
        while g.len() < expected { g = state.1.wait(g).unwrap_or_else(|e| e.into_inner()); }
        let out = std::mem::take(&mut *g);
        drop(g);
        if let Some(p) = scoped { p.shutdown_wait(); }
        out
    }
}

impl Drop for NodeRunner { fn drop(&mut self) { self.stop_placement_probes(); self.close_watches(); } }

pub const DOCKER_WITNESS: &str = "docker-witness";

pub const SANDBOX_SH: &str = concat!(
    fab_read_sh!(),
    work_volume_sh!(),
    cache_volume_sh!(),
    crate::no_sync::no_sync_sh!(),
    r#"L=$(getent passwd "$(id -u)" 2>/dev/null | cut -d: -f6); [ -n "$L" ] || L=${FABD_LOGIN_HOME:-$HOME}
case "$1" in /*) R=$1;; *) R=$L/$1;; esac
# The submitter's env (JOB_ENV_SH) goes to the job and to nothing that runs out here: it crosses in a file of the job's
# room, and bwrap reads it as --setenv words from a descriptor, so no other login reads it off a command line. JP is the
# PATH the job gets; this shell's own stays the node login's, and names bwrap and every other program run here.
JP=$PATH; J=(); declare -A JV=()
if [ -n "${FAB_INTERNAL_JOB_ENV:-}" ]; then
  { exec {JF}<"$FAB_INTERNAL_JOB_ENV"; } 2>/dev/null || { echo 'fabd-node: refused before work: the job env could not be read' >&2; exit 97; }
  rm -f -- "$FAB_INTERNAL_JOB_ENV"
  while IFS= read -r -d '' k <&"$JF" && IFS= read -r -d '' v <&"$JF"; do
    case "$k" in PATH) JP=$v;; *) J+=(--setenv "$k" "$v"); JV[$k]=$v;; esac
  done
  exec {JF}<&-
fi
A=(--dev-bind / / --die-with-parent --new-session --tmpfs /run --tmpfs /tmp --tmpfs /var/tmp --tmpfs /dev/shm)
S=/etc/ssh/ssh_config.d
if [ -d "$S" ]; then
  A+=(--tmpfs "$S")
  for f in "$S"/*; do
    [ -f "$f" ] && [ -r "$f" ] || continue
    { exec {fd}<"$f"; } 2>/dev/null || continue
    A+=(--perms 0644 --file "$fd" "$S/${f##*/}")
  done
  A+=(--remount-ro "$S")
fi
A+=(--unshare-pid --proc /proc)
IFS=: read -ra HIDE <<< "$3"
for h in "${HIDE[@]}"; do [ -n "$h" ] && [ -d "$h" ] && A+=(--tmpfs "$h"); done
[ -n "$L" ] && [ -d "$L" ] && A+=(--tmpfs "$L")
IFS=: read -ra KEEP <<< "$2"; KB=()
for k in "${KEEP[@]}"; do
  [ -n "$k" ] || continue
  case "$k" in /*) ;; *) k=$L/$k;; esac
  for g in $k; do
    [ -e "$g" ] || continue
    if [ -n "${FAB_TARGET_PROFILES:-}" ]; then
      physical=$(readlink -m -- "$g"); target=$(readlink -m -- "$CARGO_TARGET_DIR")
      case "$physical/" in "$target/"*) echo 'fabd-node: profile keep alias refused' >&2; exit 97;; esac
      case "$target/" in "$physical/"*) echo 'fabd-node: profile keep ancestor refused' >&2; exit 97;; esac
    fi
    A+=(--ro-bind "$g" "$g"); KB+=("$g")
    case "$g" in */bin) JP=$g:$JP;; esac
  done
done
[ -n "${JV[FAB_PYTHON_BIN]-}" ] && JP=${JV[FAB_PYTHON_BIN]}:$JP
FAB_DOCKER_BIN=${JV[FAB_DOCKER_BIN]-}
# A docker-granted job runs the node's docker CLI through a job-local producer that writes each
# launch whose work runs outside the job's cgroup (a container's processes, an image build in the daemon) to the job's
# launch witness (DOCKER_WITNESS) before it runs. fabd's observe probe reads the witness, and the job's CPU readings, which
# miss that work, never shrink its grant (unmetered). Routing, not a boundary: an absolute docker path or the API socket
# is never witnessed. What it creates (a container, network or volume) carries the job, its attempt and this node root as
# labels, which node gc's class docker removes it by once that attempt is over (nodejob.docker_launch; a caller's own
# fab.keep-until label holds an object longer). A container also gets the job's cores as its --cpus (DOCKER_LEAST_CPUS): it
# runs beside the job's cgroup, never in it (Docker's systemd driver cannot enter a user manager's subtree), so nothing
# else bounds it. The cap is each container's own and is read as it is created from /run/fab-grant (written on resize
# and grant_round growth), floored by DOCKER_LEAST_CPUS.
case ",$6," in *,docker,*)
  _FD=$(PATH=$JP; type -P docker) || _FD=  # looked up as the job would, never run here
  case "$_FD" in "${FAB_JOB_SCRATCH:-/nonexistent}"/*) _FD=;; esac
  if [ -n "${FAB_JOB_SCRATCH:-}" ] && [ -n "$_FD" ] && mkdir -p "$FAB_JOB_SCRATCH/docker-bin"; then
    { printf '#!%s\nD=%q\nW=%q\nJ=%q\nA=%q\nR=%q\nK=%q\nC=%q\n' "$BASH" "$_FD" "$FAB_JOB_SCRATCH/docker-witness" "${FAB_JOB_ID:-}" "${FAB_ATTEMPT_ID:-}" "$R" "${FAB_CORES:-1}" "${FAB_DOCKER_LEAST_CPUS:-0}"; cat <<'_FAB_DOCKER_SHIM'
"#,
    docker_words_sh!(),
    r#"at=0
_fab_docker_words "$@"
if [ -n "$k" ] && ! printf '%s\n' "$k" >> "$W"; then
  echo "fab: refused: this docker launch's witness ($W) could not be written; unwitnessed, its work would read as none of this job's use" >&2
  exit 125
fi
case "$w1:$w2" in
  run:*|create:*) at=$p1;;
  container:run|container:create|network:create|volume:create) at=$p2;;
esac
V=("$@")
case "$w1:$w2" in rm:*|container:rm|container:remove)
  # A container's anonymous volumes carry no label and outlive a plain rm, unknown to node gc: they go with it (-v), if
  # every container named here is this attempt's own.
  [ "$w1" = rm ] && at=$p1 || at=$p2
  N=(); for a in "${V[@]:at}"; do case "$a" in -*) ;; *) N+=("$a");; esac; done
  own=
  if [ -n "$A" ] && [ "${#N[@]}" -gt 0 ]; then
    # Prefix each line with '=' so command substitution cannot strip a trailing empty line from an unlabelled container.
    mine=$("$D" "${V[@]:0:p1-1}" container inspect -f '={{index .Config.Labels "fab.attempt"}}' "${N[@]}" 2>/dev/null)
    own=$A; while IFS= read -r a; do [ "$a" = "=$A" ] || own=; done <<< "$mine"
  fi
  exec "$D" "${V[@]:0:at}" ${own:+-v} "${V[@]:at}";;
esac
[ "$at" -gt 0 ] || exec "$D" "$@"
O=("${V[@]:0:at}"); i=$at
[ -z "$A" ] || O+=("--label=fab.job=$J" "--label=fab.attempt=$A" "--label=fab.root=$R")
if [ -n "$k" ] && [ "$C" -gt 0 ]; then
  # The grant as it stands (a resize writes it), else the one the job started with.
  g=; { read -r g < /run/fab-grant; } 2>/dev/null
  case "$g" in ''|*[!0-9]*) g=$K;; esac
  if [ "$g" -lt "$C" ]; then  # never past the node's own CPUs, which docker refuses
    g=$C; n=$(getconf _NPROCESSORS_ONLN 2>/dev/null) && [ "$n" -ge 1 ] && [ "$n" -lt "$g" ] && g=$n
  fi
  cap=$((g * 1000)); own=$cap; said=; q=0; p=100000
  milli() {  # M: a CPU count in thousandths, 0 for none or for a word that is no plain number
    local f; M=0
    [[ $1 =~ ^([0-9]{0,6})(\.([0-9]*))?$ ]] && f=${BASH_REMATCH[3]}000 && M=$((10#0${BASH_REMATCH[1]} * 1000 + 10#${f:0:3}))
  }
  # The caller's own options, up to the image: its CPU limits come out, and the least of them and the cap goes in.
  es_config=
  while [ "$i" -lt "${#V[@]}" ]; do
    a=${V[i]}; f=; s=1
    case "$a" in
      --) break;;
      --*=*) f=${a%%=*}; v=${a#*=};;
      --detach|--disable-content-trust|--help|--init|--interactive|--no-healthcheck|--oom-kill-disable|--privileged|--publish-all|--quiet|--read-only|--rm|--sig-proxy|--tty|--use-api-socket) ;;
      --*) f=$a; v=${V[i+1]-}; s=2;;
      -?*) a=${a#-}; while case "$a" in [ditPq]*) :;; *) false;; esac; do a=${a:1}; done
        f=-${a:0:1}; v=${a:1}; v=${v#=}
        if [ "${#a}" -eq 1 ]; then s=2; v=${V[i+1]-}; fi;;
      *) break;;
    esac
    # An env file or custom configuration may set GeoIP. Never read the file or override the caller.
    case "$f" in
      --env-file|--entrypoint|--volumes-from) es_config=1;;
      -e|--env) case "${v%%=*}" in ingest.geoip.downloader.enabled|ES_SETTING_INGEST_GEOIP_DOWNLOADER_ENABLED|ES_PATH_CONF) es_config=1;; esac;;
      -v|--volume) dest=${v#*:}; [ "${dest%%:*}" = /usr/share/elasticsearch/data ] || es_config=1;;
      --mount) case ",$v," in *,dst=/usr/share/elasticsearch/data,*|*,target=/usr/share/elasticsearch/data,*|*,destination=/usr/share/elasticsearch/data,*) ;; *) es_config=1;; esac;;
    esac
    case "$f" in
      --cpus) milli "$v"; [ "$M" -le 0 ] || [ "$M" -ge "$own" ] || own=$M; [ "$M" -le "$cap" ] || said="$f $v";;
      --cpu-quota) q=$v;;
      --cpu-period) p=$v;;
      *) O+=("${V[@]:i:s}");;
    esac
    i=$((i + s))
  done
  image=$i; [ "${V[image]-}" != -- ] || image=$((image + 1))
  if [ -z "$es_config" ] && [ "$((image + 1))" -eq "${#V[@]}" ]; then
    ref=${V[image]%%@*}
    case "${ref%:*}" in
      elasticsearch|docker.io/elasticsearch|docker.io/library/elasticsearch|docker.elastic.co/elasticsearch/elasticsearch)
        if [[ ${ref##*:} =~ ^(7\.(1[4-9]|[2-9][0-9])|([89]|[1-9][0-9]+)\.[0-9]+)(\.[0-9]+)?$ ]]; then
          O+=(--env=ingest.geoip.downloader.enabled=false)
        fi;;
    esac
  fi
  if [[ $q =~ ^[1-9][0-9]{0,11}$ ]]; then
    [[ $p =~ ^[1-9][0-9]{0,11}$ ]] || p=100000
    M=$((q * 1000 / p)); [ "$M" -ge "$own" ] || own=$((M > 10 ? M : 10)); [ "$M" -le "$cap" ] || said="--cpu-quota $q"
  fi
  O+=("--cpus=$((own / 1000)).$(printf %03d $((own % 1000)))")
  [ -z "$said" ] || echo "fab: this container gets $g CPUs, its job's share, not its $said; more --cores gives the job's containers more" >&2
fi
exec "$D" "${O[@]}" "${V[@]:i}"
_FAB_DOCKER_SHIM
    } > "$FAB_JOB_SCRATCH/docker-bin/docker" && chmod 700 "$FAB_JOB_SCRATCH/docker-bin/docker" && FAB_DOCKER_BIN=$FAB_JOB_SCRATCH/docker-bin
  fi;;
esac
[ -n "${FAB_DOCKER_BIN:-}" ] && JP=$FAB_DOCKER_BIN:$JP
# The node's link slots (LINK_SLOTS_SH): their cc stays first, ahead of the kept */bin above.
[ -n "${FAB_LINK_SLOTS:-}" ] && [ -x "$R/link-slots/bin/cc" ] && JP=$R/link-slots/bin:$JP
HR=$(readlink -f "$R/hot" 2>/dev/null) || HR=
case "$HR/" in /|"$R"/*) HR=;; esac
[ -n "$HR" ] && [ -d "$HR" ] && A+=(--tmpfs "$HR")
[ -d "$R" ] && A+=(--tmpfs "$R")
IN_HIDE=()
for _in_real in "$R/hot/blobs" "$R/hot/input"; do
  _ir=$(readlink -f -- "$_in_real" 2>/dev/null) || _ir=
  case "$_ir/" in ""|/|"$R"/*) continue;; esac
  [ -n "$HR" ] && case "$_ir/" in "$HR"/*) continue;; esac
  if [ -d "$_ir" ]; then A+=(--tmpfs "$_ir"); IN_HIDE+=("$_ir"); fi
done
# A room on the overflow volume (SPILL_ROOM_SH) sits beside the other rooms there: their directory is hidden as the node
# root is, and this job's room is bound back at its usual path below.
SPILL=; SP=$(readlink -f -- "${FAB_JOB_SCRATCH:-/}" 2>/dev/null) || SP=
case "$SP" in /*/fab-spill/*) SP=${SP%/*}; case "$SP/" in "$R"/*) ;; *) [ -d "$SP" ] && { A+=(--tmpfs "$SP"); SPILL=$SP; };; esac;; esac
if [ -z "$SPILL" ] && _WV=$(_fab_work_vol "$R/hot" 2>/dev/null); then
  _SP="${_WV#* }/fab-spill"
  case "$_SP/" in "$R"/*) _SP=;; esac
  [ -n "$HR" ] && case "$_SP/" in "$HR"/*) _SP=;; esac
  [ -n "$_SP" ] && [ -d "$_SP" ] && { A+=(--tmpfs "$_SP"); SPILL=$_SP; }
fi
# Cache folders node gc moved to the overflow volume (held_moves) are links in the repo's cache, bound with it below. All of
# them are hidden there but this repo's, bound whole and by the name it has outside: a folder moved while this job waits for its
# home's lock is found too.
CV=$(_fab_cache_vol "$R/hot" "$R") && [ -d "$CV" ] && [ ! -L "$CV" ] && {
  A+=(--tmpfs "$CV"); [ -n "$4" ] && mkdir -p -- "$CV/$4" && A+=(--bind "$CV/$4" "$CV/$4"); }
# A mirror node gc moved to the node's cold tier (disk.cold_mirrors_pct) is a link at its hot path: the directory its cold
# copy sits in is hidden like the node root, so the job sees only its own repository's mirror, bound back below.
declare -A CMH=()
for m in "$R"/hot/mirrors/*.git; do
  [ -L "$m" ] || continue
  c=$(readlink -f -- "$m") && [ -d "$c" ] || continue
  c=${c%/*}
  [ -n "$c" ] && [ -z "${CMH[$c]:-}" ] || continue
  CMH[$c]=1; A+=(--tmpfs "$c")
done
[ -d "$R/runtime" ] && A+=(--ro-bind "$R/runtime" "$R/runtime")
[ -d "$R/link-slots" ] && A+=(--ro-bind "$R/link-slots" "$R/link-slots")  # a job locks a slot, never removes one
[ -d "$R/hot/mirrors/$4.git" ] && A+=(--ro-bind "$R/hot/mirrors/$4.git" "$R/hot/mirrors/$4.git")
case "$HOME" in
  "$R"/home) O=$R/open-home/$4; mkdir -p "$O" || exit 97
    if [ -n "${FAB_TARGET_PROFILES:-}" ]; then
      physical=$(readlink -m -- "$O"); target=$(readlink -m -- "$CARGO_TARGET_DIR")
      case "$physical/" in "$target/"*) echo 'fabd-node: profile home alias refused' >&2; exit 97;; esac
      case "$target/" in "$physical/"*) echo 'fabd-node: profile home ancestor refused' >&2; exit 97;; esac
    fi
    A+=(--bind "$O" "$HOME");;
  *) O=;;
esac
T=
[ "${FAB_JOB_TMPFS_MB:-0}" -gt 0 ] 2>/dev/null && [ -n "${FAB_JOB_SCRATCH:-}" ] && [ -d "$FAB_JOB_SCRATCH/tmp" ] && T=${TMPDIR:-$FAB_JOB_SCRATCH/tmp}
# A directory the submitter's env names is never bound for it. One in this job's room or caches is bound below whoever names
# it, one the job sees anyway needs no bind, and one in a hidden directory is refused by name: an empty stand-in would read
# as a cold build nobody can explain. Under the sandbox's own tmp it is made, empty, and said so; a TMPDIR there takes the
# job's sized tmpfs.
MK=()
for k in HOME TMPDIR CARGO_HOME CARGO_TARGET_DIR RUSTUP_HOME ELAN_HOME SCCACHE_DIR npm_config_store_dir pnpm_config_store_dir FAB_CACHE_HOME COREPACK_HOME; do
  case "${JV[$k]-}" in /*) ;; *) continue;; esac
  p=$(realpath -ms -- "${JV[$k]}") && q=$(readlink -m -- "$p") || { echo "fabd-node: refused before work: $k names no path" >&2; exit 97; }
  for m in "${FAB_JOB_SCRATCH:-}" "${FAB_JOB_DURABLE:-}" "$HOME" "${TMPDIR:-}" "${CARGO_HOME:-}" "${npm_config_store_dir:-}" "${pnpm_config_store_dir:-}" "${FAB_CACHE_HOME:-}" "${KB[@]}"; do
    [ -n "$m" ] && case "$p/" in "${m%/}"/*) continue 2;; esac
  done
  for m in "${KB[@]}"; do case "$m/" in "$p"/*) continue 2;; esac; done  # it holds a kept directory, as the login's .rustup does
  for m in "$L" "$R" "$HR" "$SPILL" "${IN_HIDE[@]}" "${HIDE[@]}"; do
    [ -n "$m" ] && [ -d "$m" ] || continue
    m=${m%/}
    case "$p/:$q/" in "$m"/*|*:"$m"/*)
      echo "fabd-node: refused before work: this job's env sets $k to $p, in $m, which the sandbox hides from every job: it would find an empty directory there. Unset $k (fab gives each job its own, and a Rust job a warm target), or name a directory under /tmp, empty at each start" >&2; exit 97;;
    esac
  done
  case "$p" in
    /tmp/?*) if [ "$k" = TMPDIR ] && [ -n "$T" ]; then T=$p; continue; fi;;
    /var/tmp/?*|/dev/shm/?*) ;;
    *) continue;;
  esac
  MK+=(--dir "$p")
  echo "fabd-node: $k $p is this job's own, in its private tmp: empty at each start, in memory, gone at its end$([ "$k" = CARGO_TARGET_DIR ] && echo '. So every build in it is cold; unset CARGO_TARGET_DIR for a warm target')"
done
LT=; LP=
if [ -n "${FAB_LAYERS:-}" ]; then
  _tm=; [ -z "${FAB_TARGET_MOUNT:-}" ] || _tm=$(readlink -m -- "$FAB_TARGET_MOUNT")
  _cm=; [ -z "${CARGO_TARGET_DIR:-}" ] || _cm=$(readlink -m -- "$CARGO_TARGET_DIR")
  _pm=$(readlink -m -- "$PWD/node_modules")
  _pm2=; [ -z "${FAB_CHECKOUT_MOUNT:-}" ] || _pm2=$(readlink -m -- "$FAB_CHECKOUT_MOUNT/node_modules")
  while IFS='|' read -r _ld _lb _lu _lw; do
    [ -n "$_lw" ] || continue
    _ldm=$(readlink -m -- "$_ld")
    if { [ -n "$_tm" ] && [ "$_ldm" = "$_tm" ]; } || { [ -n "$_cm" ] && { [ "$_ldm" = "$_cm" ] || [ "$_lu" = "$CARGO_TARGET_DIR" ]; }; }; then LT=1; fi
    if [ "$_ldm" = "$_pm" ] || { [ -n "$_pm2" ] && [ "$_ldm" = "$_pm2" ]; }; then LP=1; fi
  done <<< "$FAB_LAYERS"
fi
for p in "${FAB_JOB_SCRATCH:-}" "${FAB_JOB_DURABLE:-}" "$HOME" "${TMPDIR:-}" "${CARGO_TARGET_DIR:-}" "${CARGO_HOME:-}" "${npm_config_store_dir:-}" "${pnpm_config_store_dir:-}" "${FAB_CACHE_HOME:-}"; do
  q=${p%/}
  [ -n "$q" ] || continue
  # The job's RAM tmp hangs on a directory only this sandbox holds (bwrap makes $T in its private /tmp), never on
  # the host's short name: a tmpfs mounted there is detached when anything on the node removes that name, and the
  # job is left a dead directory.
  [ -n "$T" ] && [ "$q" = "${T%/}" ] && continue
  [ -n "$LT" ] && [ "$p" = "${CARGO_TARGET_DIR:-}" ] && continue  # a job sees its layer through the mount alone
  case "$L/" in "$q"/*) continue;; esac
  case "$R/" in "$q"/*) continue;; esac
  [ -n "$HR" ] && case "$HR/" in "$q"/*) continue;; esac
  [ -n "$O" ] && [ "$p" = "$HOME" ] && continue
  if [ -n "${FAB_TARGET_PROFILES:-}" ]; then
    [ "$p" = "$CARGO_TARGET_DIR" ] && continue
    physical=$(readlink -m -- "$p")
    target=$(readlink -m -- "$CARGO_TARGET_DIR")
    case "$physical/" in "$target/"*) echo 'fabd-node: profile view alias refused' >&2; exit 97;; esac
    case "$target/" in "$physical/"*) echo 'fabd-node: profile view ancestor refused' >&2; exit 97;; esac
  fi
  case "$p/" in "$R"/*) mkdir -p "$p";; esac
  [ -e "$p" ] && A+=(--bind "$p" "$p")
done
if [ -n "$T" ]; then
  A+=(--perms 0700 --size "$((FAB_JOB_TMPFS_MB * 1048576))" --tmpfs "$T")
  # Isolated-home build/tool caches default to $HOME/.cache on the hot disk and are deleted at job exit anyway;
  # route them onto the job's RAM tmpfs when unoverridden. Open-home jobs keep their persistent ~/.cache.
  if [ "${FAB_HOME_PROFILE:-}" = isolated-v1 ]; then
    [ -n "${JV[GOCACHE]-${GOCACHE:-}}" ] || A+=(--setenv GOCACHE "$T/gocache")
    if [ "${JV[XDG_CACHE_HOME]-${XDG_CACHE_HOME:-}}" = "${JV[HOME]-${HOME:-}}/.cache" ]; then
      A+=(--setenv XDG_CACHE_HOME "$T/xdg-cache")
    fi
  fi
fi
# Cross-mount imports are copies. Keep the content store separate and move only this test's disposable virtual
# store. Never bind a shared writable package into a checkout. An .npmrc keeps it in place only by saying where
# the packages lie: every other one did too.
if [ -n "${FAB_PNPM_TMP:-}" ] && [ -z "$LP" ] && [ "${FAB_HOME_PROFILE:-}" = isolated-v1 ] &&
   [ ! -L pnpm-lock.yaml ] && [ -f pnpm-lock.yaml ] && [ ! -L .npmrc ] &&
   { [ ! -e .npmrc ] || { [ -f .npmrc ] && [ -r .npmrc ] && LC_ALL=C awk '
       /^[[:space:]]*([#;]|$)/ { next }
       /^[[:space:]]*node-linker[[:space:]]*=[[:space:]]*isolated[[:space:]]*$/ { next }
       !/^[[:space:]]*[a-zA-Z0-9_-]+[[:space:]]*=/ { exit 1 }
       tolower($0) ~ /^[[:space:]]*(virtual[-_]?store[-_]?dir|modules[-_]?dir|node[-_]?linker)[[:space:]]*=/ { exit 1 }
     ' .npmrc; }; } &&
   [ -z "${JV[npm_config_virtual_store_dir]+x}${JV[NPM_CONFIG_VIRTUAL_STORE_DIR]+x}${npm_config_virtual_store_dir+x}${NPM_CONFIG_VIRTUAL_STORE_DIR+x}" ]; then
  if [ "$FAB_PNPM_TMP" = ram ] && [ -n "$T" ]; then
    A+=(--setenv npm_config_virtual_store_dir "$T/pnpm")
    echo "fabd-node: pnpm packages in this test's private RAM tmp ($FAB_JOB_TMPFS_MB MiB)"
  else
    echo "fabd-node: pnpm packages stay on disk: no verified room in private tmp (${FAB_JOB_TMPFS_MB:-0} MiB)"
  fi
fi
A+=("${MK[@]}")
[ -z "${FAB_CACHE_RAM:-}" ] || A+=(--bind "$FAB_CACHE_RAM" "$FAB_CACHE_RAM")  # over the sandbox's own /dev/shm (crate::cache_ram)
if [ -n "${FAB_JOB_SCRATCH:-}" ] && [ -n "${FAB_INPUT_DIR:-}" ] && [ "$FAB_INPUT_DIR" = "$FAB_JOB_SCRATCH/input/data" ] && [ -d "$FAB_INPUT_DIR" ]; then
  A+=(--ro-bind "$FAB_INPUT_DIR" "$FAB_INPUT_DIR")
fi
if [ -n "${FAB_JOB_SCRATCH:-}" ] && [ -n "${FAB_INPUT_MANIFEST:-}" ] && [ "$FAB_INPUT_MANIFEST" = "$FAB_JOB_SCRATCH/input/manifest.json" ] && [ -f "$FAB_INPUT_MANIFEST" ]; then
  A+=(--ro-bind "$FAB_INPUT_MANIFEST" "$FAB_INPUT_MANIFEST")
fi
for v in ${FAB_VOLUME_BINDS:-}; do
  m=${v%%:*}; p=$(readlink -f -- "${v#*:}") && [ -d "$p" ] || { echo "fabd-node: refused before work: volume ${v#*:} is not a directory here" >&2; exit 97; }
  for protected in "$L" "$R" "$HR" "${IN_HIDE[@]}"; do
    [ -n "$protected" ] || continue
    protected=$(readlink -m -- "$protected")
    case "$p/" in "$protected"/*) echo "fabd-node: refused before work: volume $p sits under the node login's home or fab's node root" >&2; exit 97;; esac
    case "$protected/" in "$p"/*) echo "fabd-node: refused before work: volume $p holds the node login's home or fab's node root" >&2; exit 97;; esac
  done
  case "$m" in
    ro) A+=(--ro-bind "$p" "${v#*:}");;
    rw) A+=(--bind "$p" "${v#*:}"); FAB_NO_SYNC=;;  # a volume outlasts the job
    *) echo "fabd-node: refused before work: volume mode $m is not ro or rw" >&2; exit 97;;
  esac
done
if [ -n "${FAB_TARGET_PROFILES:-}" ]; then
  A+=(--tmpfs "$CARGO_TARGET_DIR")
  for profile in $FAB_TARGET_PROFILES; do
    case "$profile" in */*) A+=(--dir "$CARGO_TARGET_DIR/${profile%/*}");; esac
    A+=(--bind "$CARGO_TARGET_DIR/$profile" "$CARGO_TARGET_DIR/$profile")
  done
fi
[ "$5" = none ] && A+=(--unshare-net)
A+=(--setenv FAB_JOB_NETWORK "$5")
A+=(--setenv FAB_JOB_PID private)
case ",$6," in *,docker,*) [ -S /var/run/docker.sock ] && A+=(--bind /var/run/docker.sock /run/docker.sock)
  [ -f "${FAB_INTERNAL_GRANT:-}" ] && A+=(--ro-bind "$FAB_INTERNAL_GRANT" /run/fab-grant);;  # its docker front reads it
esac
fixed() {
  local m ok= h protected name=$1 path=$2
  shift 2
  m=$(readlink -m -- "$path")
  case "$path" in /*) ;; *) m=;; esac
  for h in "${HIDE[@]}" /tmp; do [ -n "$h" ] && [ -d "$h" ] && case "$m/" in "${h%/}"/?*) ok=1;; esac; done
  [ -n "$ok" ] || { echo "fabd-node: refused before work: $name $path is not an absolute path under a hidden directory (job.sandbox_hide) or /tmp" >&2; exit 97; }
  for protected in "$L" "$R" "$HR" "${IN_HIDE[@]}" "$PWD" "${TMPDIR:-}" "$@"; do
    [ -n "$protected" ] || continue
    case "$m/" in "$protected"/*) echo "fabd-node: refused before work: $name $m sits under the login's home, the node root, the checkout, TMPDIR or the other fixed path" >&2; exit 97;; esac
    case "$protected/" in "$m"/*) echo "fabd-node: refused before work: $name $m holds the login's home, the node root, the checkout, TMPDIR or the other fixed path" >&2; exit 97;; esac
  done
  F=$m
}
C=$PWD
if [ -n "${FAB_CHECKOUT_MOUNT:-}" ]; then
  fixed job.checkout_mount "$FAB_CHECKOUT_MOUNT"
  A+=(--bind "$PWD" "$F" --setenv FAB_CHECKOUT "$F" --setenv FAB_CHECKOUT_HOST "$PWD" --setenv PWD "$F")
  C=$F
  echo "fabd-node: checkout bound at $F (job.checkout_mount); host path $PWD"
fi
if [ -n "${FAB_TARGET_MOUNT:-}" ] && [ -n "${CARGO_TARGET_DIR:-}" ]; then
  fixed job.sccache_mount "$FAB_TARGET_MOUNT" "${FAB_CHECKOUT_MOUNT:+$C}"
  [ -n "$LT" ] || A+=(--bind "$CARGO_TARGET_DIR" "$F")
  A+=(--setenv CARGO_TARGET_DIR "$F" --setenv FAB_TARGET_HOST "$CARGO_TARGET_DIR")
  # One word for CARGO_HOME on every node, for the compile cache's wrapper: its own path differs by node.
  [ -z "${CARGO_HOME:-}" ] || A+=(--symlink "$CARGO_HOME" "${F%/*}/cargo-home")
  echo "fabd-node: target bound at $F (job.sccache_mount); host path $CARGO_TARGET_DIR (cargo builds there also with --target-dir, which moves only the finished files; to build cold in a folder of your own: CARGO_BUILD_BUILD_DIR=DIR cargo ... --target-dir DIR)"
  # A warm slot keeps each build script's output, and one may name the cache it filled (ort-sys: a link search path under
  # XDG_CACHE_HOME). A cache that ends with its job leaves the slot's next build a path that is gone, so the slot has its
  # own, at one path for every job. huggingface_hub writes its login under the cache: that stays the job's. At the slot's cap the cache goes first (_sw_cache).
  if [ "${FAB_HOME_PROFILE:-}" = isolated-v1 ] && [ "${JV[XDG_CACHE_HOME]-${XDG_CACHE_HOME:-}}" = "${JV[HOME]-${HOME:-}}/.cache" ] &&
     { [ -n "$LT" ] || case "$CARGO_TARGET_DIR/" in "${FAB_JOB_SCRATCH:-/}"/*) false;; esac; }; then
    A+=(--setenv XDG_CACHE_HOME "$F/.fab-cache")
    JC=$XDG_CACHE_HOME; [ -z "$T" ] || JC=$T/xdg-cache
    [ -n "${JV[HF_HOME]-${HF_HOME:-}}" ] || A+=(--setenv HF_HOME "$JC/huggingface")
    # Go's cache stays too: empty at each start, a job's test built Go from nothing.
    [ -n "${JV[GOCACHE]-${GOCACHE:-}}" ] || A+=(--setenv GOCACHE "$F/.fab-cache/go-build")
  fi
  # Only the checkout's own builds go in that target. Cargo reads its config from the directory it runs in up to /,
  # then CARGO_HOME: the directory above the checkout names the target as the build directory, and CARGO_HOME names
  # one per workspace in the job's room.
  P=${C%/*}
  if [ -z "${FAB_CHECKOUT_MOUNT:-}" ] || [ -z "${FAB_JOB_SCRATCH:-}" ] || ! [ -d "${CARGO_HOME:-}" ]; then
    echo "fabd-node: other trees this job builds share its target: no bound checkout, room or CARGO_HOME to tell them apart by"
  elif case "${TMPDIR:-/tmp}/" in "$P"/*) :;; *) false;; esac; then
    echo "fabd-node: other trees this job builds share its target: the checkout's parent $P (job.checkout_mount) holds TMPDIR"
  else
    D=$FAB_JOB_SCRATCH/cargo-config
    # Another job of this repo may write in the same CARGO_HOME while this one starts.
    [ ! -L "$CARGO_HOME/config.toml" ] || rm -f -- "$CARGO_HOME/config.toml"
    # job.rustc_ram_temps_min_gb: a debug compile's codegen objects live seconds, so they go to RAM, the job's RAM tmp
    # when it has one (its size is what the job's limits and its tmp reading are of; beside it they would be read as
    # its use), else /dev/shm, and only the output reaches the target. A wrapper named in the config above the
    # checkout, never in the environment: the repo's own rustc-wrapper and a job's RUSTC_WRAPPER both win over it, and
    # cargo hashes neither into a unit, so a warm slot stays warm as this goes on or off. Anything it is unsure of (a
    # build script's probe, a check, a release build, an output it cannot name, little free RAM) is the plain rustc
    # call. It stands beside the job's first cargo, on the job's PATH, so a check of the wrappers a build may use
    # finds this one there.
    RW=
    case "${FAB_RUSTC_RAM_GB:-0}" in 0|''|*[!0-9]*) ;; *)
      CG=; while IFS= read -r L; do case "$L" in 0::*) CG=/sys/fs/cgroup${L#0::};; esac; done < /proc/self/cgroup
      mkdir -p "$D/bin" && { printf '#!%s\nMIN_GB=%q\nCG=%q\nAT=%q\n' "$BASH" "$FAB_RUSTC_RAM_GB" "$CG" "${T:-/dev/shm}"; cat <<'_FAB_RUSTC_EOF'
case "${CARGO_CRATE_NAME:+c}: $* " in c:*" --emit="*link*" --out-dir "*/debug/*) ;; *) exec "$@";; esac
out=; emit=; name=; extra=; kind=; test=0; p=
for a in "$@"; do
  case "$p" in
    --out-dir) out=$a;;
    --crate-name) name=$a;;
    --crate-type) [ -z "$kind" ] || exec "$@"; kind=$a;;
    --target) case "$a" in *-linux-*) ;; *) exec "$@";; esac;;
    -C) case "$a" in extra-filename=*) extra=${a#*=};; split-debuginfo=*) exec "$@";; esac;;
  esac
  case "$a" in
    --emit=*) emit=${a#*=};;
    --test) test=1;;
    -o|--target=*|-Cextra-filename=*|-Csplit-debuginfo=*) exec "$@";;
  esac
  p=$a
done
case "$test:$kind" in
  1:*|0:bin) link=$name$extra;;
  0:lib|0:rlib) link=lib$name$extra.rlib;;
  0:proc-macro) link=lib$name$extra.so;;
  *) exec "$@";;
esac
outs=; IFS=,
for a in $emit; do
  case "$a" in
    link) outs=$outs,link=$out/$link;;
    metadata) outs=$outs,metadata=$out/lib$name$extra.rmeta;;
    dep-info) outs=$outs,dep-info=$out/$name$extra.d;;
    *) unset IFS; exec "$@";;
  esac
done
unset IFS
t=$AT/fab-rustc.$$
mkdir -m 700 -- "$t" 2>/dev/null || exec "$@"
on_disk() { rm -rf -- "$t"; exec "$@"; }
# Compiles that start together all find the same room: each keeps 256 MiB for itself and for every other one running now, by
# its directory here. One that was killed left its own, which goes.
n=1
for d in "$AT"/fab-rustc.*; do
  p=${d##*.}
  case "$p" in "$$"|''|*[!0-9]*) continue;; esac
  if [ -d "/proc/$p" ]; then n=$((n + 1)); else rm -rf -- "$d"; fi
done
need=$((n * 268435456))
kb=0
while read -r k v _; do [ "$k" = MemAvailable: ] && { kb=$v; break; }; done < /proc/meminfo
# What it writes there is charged to the job's unit and to the slice of all jobs, and no writeback frees it: with less than an
# eighth of either's bound free beside that, page cache apart, the temps stay on disk, whatever the node has free.
while [ -n "${CG#/sys/fs/cgroup}" ]; do
  for f in high max; do
    m=max; [ ! -r "$CG/memory.$f" ] || read -r m < "$CG/memory.$f"
    case "$m" in ''|*[!0-9]*) continue;; esac
    u=0; while read -r k v; do case "$k" in anon) u=$((u + v));; shmem) u=$((u + v)); break;; esac; done < "$CG/memory.stat"
    [ "$((m - u))" -ge "$((m / 8 + need))" ] || on_disk "$@"
  done
  CG=${CG%/*}
done
[ "$kb" -ge "$((MIN_GB * 1048576 + need / 1024))" ] || on_disk "$@"
# The tmpfs has a size too, and the job's own files are in it: a quarter of it stays free for them.
a=0; b=1; s=1; read -r a b s < <(stat -f -c '%a %b %S' -- "$AT" 2>/dev/null)
[ "$((a * s))" -ge "$((b * s / 4 + need))" ] || on_disk "$@"
call=(); p=
for a in "$@"; do
  case "$p:$a" in --out-dir:*) call+=("$t"); p=;; *:--emit=*) call+=("--emit=${outs#,}"); p=;; *) call+=("$a"); p=$a;; esac
done
"${call[@]}"
rc=$?
rm -rf -- "$t"
exit "$rc"
_FAB_RUSTC_EOF
      } > "$D/bin/rustc-ram" && chmod 755 "$D/bin/rustc-ram" && RW="rustc-wrapper = \"$D/bin/rustc-ram\"" ||
        { RW=; echo "fabd-node: compile temps stay on disk: $D/bin/rustc-ram could not be written (job.rustc_ram_temps_min_gb)"; };;
    esac
    mkdir -p "$D" &&
      printf '[build]\nbuild-dir = "%s"\n%s\n' "$F" "$RW" > "$D/checkout.toml" &&
      # The home's own config stands first in the same file, whole: cargo before config-include drops an `include`
      # without a word. A home that says something of `build`, which no second [build] may join, is included.
      { if _fab_read "$CARGO_HOME/config.toml" "$CARGO_HOME" > "$D/home.toml" && [ -s "$D/home.toml" ]; then
          if grep -qE "^[[:space:]]*(\\[[[:space:]]*)?[\"']?build[\"']?[[:space:]]*[].=]" "$D/home.toml"; then printf 'include = ["%s"]\n' "$D/home.toml"
          else cat -- "$D/home.toml" && echo; fi
        fi &&
        printf '[build]\nbuild-dir = "%s/{workspace-path-hash}"\n' "$FAB_JOB_SCRATCH/other-trees"; } > "$D/other-trees.toml" ||
      { echo "fabd-node: refused before work: the job's cargo config could not be written in $D" >&2; exit 97; }
    A+=(--ro-bind "$D/checkout.toml" "$P/.cargo/config.toml" --bind "$D/other-trees.toml" "$CARGO_HOME/config.toml")
    # Neither file sees every tree: cargo reads its config from where it runs, so a copy named by --manifest-path and
    # one made inside the checkout read the checkout's. So the job's first cargo is this one: it finds the manifest as
    # cargo does, and one the checkout did not come with builds in the room. Then it runs the next cargo after itself
    # on PATH, or the one that was there when the job started. What it needs is written in it, not read from the job's
    # environment, which a test may clear.
    _FC=$(PATH=$JP; type -P cargo) || _FC=
    if [ -n "$_FC" ]; then
      { mkdir -p "$D/bin" && find . -path ./.git -prune -o -name Cargo.toml -printf "$C/%P\n" > "$D/manifests" &&
        { printf '#!%s\nSELF=%q\nNEXT=%q\nOWN=%q\nROOM=%q\n' "$BASH" "$D/bin/cargo" "$_FC" "$D/manifests" "$FAB_JOB_SCRATCH/other-trees/{workspace-path-hash}"
          cat <<'_FAB_CARGO_EOF'
real=; past=; m=; w=; set -f; IFS=:
for p in $PATH; do
  c=${p:-.}/cargo
  if [ "$c" -ef "$SELF" ]; then past=1
  elif [ -n "$past" ] && [ -f "$c" ] && [ -x "$c" ]; then real=$c; break; fi
done
unset IFS; set +f
for a in "$@"; do
  [ "$w" = --manifest-path ] && m=$a
  case "$a" in --) break;; --manifest-path=*) m=${a#*=};; esac
  w=$a
done
if [ -z "$m" ]; then
  d=$(pwd -P)
  while [ -n "$d" ] && ! [ -f "$d/Cargo.toml" ]; do d=${d%/*}; done
  [ -z "$d" ] || m=$d/Cargo.toml
fi
if [ -n "$m" ] && [ -z "${CARGO_BUILD_BUILD_DIR:-}" ] && ! grep -Fxq -- "$(readlink -m -- "$m")" "$OWN"; then
  export CARGO_BUILD_BUILD_DIR="$ROOM"
fi
exec "${real:-$NEXT}" "$@"
_FAB_CARGO_EOF
        } > "$D/bin/cargo" && chmod 755 "$D/bin/cargo"; } ||
        { echo "fabd-node: refused before work: the job's cargo could not be written in $D" >&2; exit 97; }
    fi
    [ ! -d "$D/bin" ] || JP=$D/bin:$JP
  fi
fi
# A job's own layers over shared folders (crate::layers), each a line: where the job sees it, the base, the layer,
# overlayfs' own folder. With the layer in memory, what cargo builds of a tree beside the checkout lies there too:
# one test's toy crates wrote 650 MB to a drive.
while IFS='|' read -r d b u w; do
  [ -n "$w" ] || continue
  A+=(--overlay-src "$b" --overlay "$u" "$w" "$d")
  case "$u" in "${FABD_SHM_ROOT:-/dev/shm}"/*) [ -L "$FAB_JOB_SCRATCH" ] || ! mkdir -p -- "${u%/*}/other-trees" "$FAB_JOB_SCRATCH/other-trees" || A+=(--bind "${u%/*}/other-trees" "$FAB_JOB_SCRATCH/other-trees");; esac
done <<< "${FAB_LAYERS:-}"
# fabd's filler of a project's packages (crate::pkg_base) runs outside packages' build scripts: of the project it sees its
# install input alone, never the mirror, a cache or a store, whose bytes are no part of the base's name.
if [ -n "${FAB_PKG_VIEW:-}" ]; then
  case "$FAB_PKG_VIEW" in "${FABD_SHM_ROOT:-/dev/shm}"/*) A+=(--bind "$FAB_PKG_VIEW" "$FAB_PKG_VIEW");; esac  # it installs in memory, over the sandbox's own /dev/shm
  declare -A PMH=()
  for d in "$R/hot/mirrors/$4.git" "${FAB_CACHE_HOME:-}" "${CARGO_HOME:-}" "${npm_config_store_dir:-}" "${pnpm_config_store_dir:-}" "${CV:-}"; do
    d=${d%/}
    [ -n "$d" ] && [ -d "$d" ] || continue
    for p in "$d" "$(readlink -f -- "$d")"; do
      [ -n "$p" ] && [ "$p" != / ] && [ -d "$p" ] && [ -z "${PMH[$p]:-}" ] || continue
      PMH[$p]=1; A+=(--tmpfs "$p")
    done
  done
fi
A+=(--chdir "$C")
# A job that builds offline, or whose network is closed below, on a node that never fetched a source its lock file names
# (CARGO_FETCH_ENV): what is missing, by lock file. Read here only where the file is the checkout's own, no link out of it. A
# source the checkout's cargo config replaces (a vendored one) is never missing; a fetch that failed is asked again in ten minutes.
# A git source is held when its revision is checked out: one held from another address reads as held, and cargo says so itself.
FL=(); read -r FS FD <<< "${FAB_CARGO_FETCH:-}"
if [ -n "$FD" ] && [ -d "${CARGO_HOME:-}" ]; then
  FT=$(pwd -P)
  _own_file() { [ -f "$1" ] && [ ! -L "$1" ] && case "$(readlink -f -- "$1")" in "$FT"/*) :;; *) false;; esac; }
  for d in $FD; do
    away=; case "$d" in */Cargo.lock) d=${d%/Cargo.lock}; away=1;; esac
    _own_file "$d/Cargo.lock" && [ -f "$d/Cargo.toml" ] || continue
    FC=(); x=$d
    while [ -z "$away" ]; do
      for p in "$x/.cargo/config.toml" "$x/.cargo/config"; do _own_file "$p" && FC+=("$p"); done
      case "$x" in .) break;; */*) x=${x%/*};; *) x=.;; esac
    done
    FM=$( { shopt -s nullglob; printf '%s\n' "$CARGO_HOME"/git/db/* "$CARGO_HOME"/git/checkouts/*/*/.cargo-ok "$CARGO_HOME"/registry/cache/*/*.crate; } | awk '
      { s = $0 }
      t == "H" { n = split(s, p, "/"); if (p[n - 1] == "db") db[p[n]] = 1; else if (p[n] != ".cargo-ok") have[p[n]] = 1
        else if (p[n - 2] in db) at[substr(p[n - 1], 1, 7)] = at[substr(p[n - 1], 1, 7)] " " p[n - 1] }
      t == "C" { conf = conf s "\n"; if (s ~ /^[ \t]*replace-with/) swap = 1 }
      t == "L" && s ~ /^(name|version|source) = / {
        k = substr(s, 1, 1); v = s; sub(/^[^"]*"/, "", v); sub(/"[ \t]*$/, "", v)
        if (k == "n") name = v; else if (k == "v") ver = v
        else if (v ~ /^git[+]/) {
          sub(/^git[+]/, "", v); rev = v; sub(/.*#/, "", rev); url = v; sub(/[?#].*/, "", url)
          if (swap && index(conf, url)) next
          n = split(at[substr(rev, 1, 7)], p, " "); ok = 0
          for (i = 1; i <= n; i++) if (index(rev, p[i]) == 1) ok = 1
          if (!ok && !(url in said)) { said[url] = 1; print url }
        } else if (!swap && !((name "-" ver ".crate") in have)) reg++
      }
      END { if (reg) print reg " crates of a registry" }' t=H - t=C "${FC[@]}" t=L "$d/Cargo.lock" 2>/dev/null | sed -E 's|//[^/@ ]*@|//|' | awk 'NR < 4 { o = o (NR > 1 ? ", " : "") $0 } END { if (NR > 3) o = o " and " NR - 3 " more"; print o }')
    [ -n "$FM" ] || continue
    FK=$(sha256sum < "$d/Cargo.lock"); FK=${FK:0:16}
    if [ -n "$(find "$CARGO_HOME/.fab-fetch-$FK" -maxdepth 0 -type f -mmin -10 2>/dev/null)" ]; then
      echo "fabd-node: $d/Cargo.lock names what this node has not fetched ($FM); a fetch failed here within the last 10 minutes, so none is tried now"
      continue
    fi
    echo "fabd-node: this job builds offline and $d/Cargo.lock names what this node has not fetched ($FM): cargo fetch --locked first, $FS s shared by all lock files"
    FL+=("$d" "$FK")
  done
fi
# job.userns: bwrap runs from a copy, started by the node's helper (node.userns_helper), so AppArmor's /usr/bin/bwrap
# profile does not strip capabilities inside the job's nested user namespace. Mounts, pids and network stay identical.
UH=; UB=
case ",$6," in *,userns=*)
  UH=${6##*userns=}; UH=${UH%%,*}; UB=${FAB_JOB_SCRATCH:-}/userns-bwrap
  [ -n "${FAB_JOB_SCRATCH:-}" ] && [ -x "$UH" ] && mkdir -p "$FAB_JOB_SCRATCH" && rm -f -- "$UB" && cp -- "$(command -v bwrap)" "$UB" && chmod 755 "$UB" ||
    { echo "fabd-node: refused before work: userns=sandboxed starts the job through $UH (node.userns_helper), which this node cannot run now" >&2; exit 97; }
  echo "fabd-node: this job may start a sandbox of its own inside fabd's (job.userns)";;
esac
shift 6
# job.view (crate::job_view): off, the box as the lines above leave it; report, the same, watched (job_view.pl); enforce, the
# root holds what its list names in place of the box, then every bind and hide above as it stood.
VM=; VK=; VL=; read -r VM VK VL <<< "${FAB_JOB_VIEW:-off}"; VR=${FAB_JOB_VIEW_RECORD:-}
if [ "$VM" = enforce ]; then
  V=(); declare -A VS=()
  for g in $VL "$PWD"; do
    [ -e "$g" ] || [ -L "$g" ] || continue
    a=$g; while [ -n "$a" ]; do [ -z "${VS[$a]:-}" ] || continue 2; a=${a%/*}; done
    VS[$g]=1
    if [ -L "$g" ]; then V+=(--symlink "$(readlink -- "$g")" "$g"); else V+=(--dev-bind "$g" "$g"); fi
  done
  A=("${V[@]}" "${A[@]:3}" --remount-ro /)
  echo "fabd-node: job.view enforce: of the node this job sees its list ($VK) and no other path; job.view_paths adds one"
elif [ "$VM" = report ]; then
  # The devices closed already (job_view.rs CLOSED, sent as -/PATH): of a folder nothing is left, a file nobody may open. Read
  # without globbing, so no file of the checkout stands in for a word.
  read -ra VC <<< "$VL"
  for g in "${VC[@]}"; do
    case "$g" in -/*) ;; *) continue;; esac
    for p in ${g#-}; do
      [ -e "$p" ] && [ ! -L "$p" ] || continue
      case " $VL " in *" $p "*) continue;; esac
      if [ -d "$p" ]; then A+=(--tmpfs "$p"); else exec {KF}</dev/null; A+=(--perms 0000 --ro-bind-data "$KF" "$p"); fi
    done
  done
fi
unset SSH_AUTH_SOCK SSH_AGENT_PID DBUS_SESSION_BUS_ADDRESS XDG_RUNTIME_DIR FAB_VOLUME_BINDS FAB_CHECKOUT_MOUNT FAB_TARGET_MOUNT FAB_RUSTC_RAM_GB FAB_TARGET_RAM FAB_LAYERS FAB_PKG_VIEW FAB_CARGO_FETCH FAB_PNPM_TMP FAB_JOB_VIEW FAB_JOB_VIEW_RECORD FAB_INTERNAL_JOB_ENV FAB_INTERNAL_GRANT FAB_DOCKER_LEAST_CPUS
# First, so a word this script sets for the job stands over the submitter's.
D=${FAB_JOB_SCRATCH:-}; { [ -n "$D" ] && [ -d "$D" ]; } || D=/tmp
D=$(mktemp "$D/.fab-setenv.XXXXXX") && printf '%s\0' "${J[@]}" --setenv PATH "$JP" > "$D" && exec {JF}<"$D" && { [ "${#FL[@]}" = 0 ] || exec {JG}<"$D"; } && rm -f -- "$D" ||
  { echo "fabd-node: refused before work: the job's env could not be written for bwrap" >&2; exit 97; }
A=(--args "$JF" "${A[@]}")
W=(); [ -z "$O" ] || W=("#,
    "fl",
    "ock",
    r#" -s "$O")
B=bwrap; if [ -n "$UH" ]; then W+=("$UH"); B=$UB; fi
# The fetch, in the job's own box with the network open: from / and not the checkout, so that no config, wrapper or toolchain
# path the source brings runs with a network its job is not given. What comes of it is a word in the log, never the job's end.
if [ "${#FL[@]}" -gt 0 ]; then
  G=(); for a in "${A[@]:2}"; do [ "$a" = --unshare-net ] || G+=("$a"); done
  IFS= read -r -d '' FV <<'_FAB_FETCH_EOF'
by=$1 at=$2; shift 2; cd / || exit 0
unset CARGO_NET_OFFLINE RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER
export GIT_TERMINAL_PROMPT=0 GIT_ASKPASS=/bin/false CARGO_TERM_COLOR=never
own=${RUSTUP_TOOLCHAIN:-}
# One allowance across all lock files, not another quarter of the job for each one.
SECONDS=0
while [ $# -gt 1 ]; do
  d=$1 mark=$CARGO_HOME/.fab-fetch-$2; shift 2
  tc=$own; x=$d
  while [ -z "$tc" ]; do
    for f in "$at/$x/rust-toolchain.toml" "$at/$x/rust-toolchain"; do
      [ -z "$tc" ] && [ -f "$f" ] || continue
      tc=$(sed -nE 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"([^"]*)".*/\1/p' "$f" | head -n 1)
      [ -n "$tc" ] || tc=$(sed -n '1{/^[A-Za-z0-9._-]*$/p}' "$f")
    done
    case "$x" in .) break;; */*) x=${x%/*};; *) x=.;; esac
  done
  case "$tc" in ''|*[!A-Za-z0-9._-]*) unset RUSTUP_TOOLCHAIN;; *) export RUSTUP_TOOLCHAIN=$tc;; esac
  start=$SECONDS; left=$((by - start))
  if [ "$left" -le 0 ]; then echo "fabd-node: the $by s for fetching sources are up; the job runs without the rest"; break; fi
  if e=$(timeout -k 1 "$left" cargo fetch --locked --manifest-path "$at/$d/Cargo.toml" 2>&1 >/dev/null </dev/null); then
    rm -f -- "$mark"; echo "fabd-node: fetched what $d/Cargo.lock names in $((SECONDS - start)) s; the next job here finds it"
  else
    rc=$?; rm -f -- "$mark"; : > "$mark"
    [ "$rc" != 124 ] || e="$e"$'\n'"not done after $left s"
    echo "fabd-node: could not fetch what $d/Cargo.lock names (exit $rc, $((SECONDS - start)) s); the job runs without it. A source that needs a login is never fetched here. cargo said:"
    printf '%s\n' "$e" | grep -vE '^[[:space:]]*(Updating|Downloading|Downloaded|Blocking)?[[:space:]]*$|^ +(Updating|Downloading|Downloaded) ' | tail -n 8 | sed -E 's|//[^/@ ]*@|//|g; s/^/  /'
  fi
done
_FAB_FETCH_EOF
  "${W[@]}" "$B" --args "$JG" "${G[@]}" -- "$BASH" -c "$FV" fab-fetch "$FS" "$C" "${FL[@]}" || :
  exec {JG}<&-
fi
_fab_no_sync; unset FAB_NO_SYNC  # after the fetch: what that writes is the node's cargo cache
if [ "$VM" = report ] && [ -n "$VR" ]; then
  if [ -x /usr/bin/perl ]; then
    IFS= read -r -d '' VP <<'_FAB_VIEW_PL'
"#,
    include_str!("job_view.pl"),
    r#"_FAB_VIEW_PL
    exec /usr/bin/perl -e "$VP" -- "$VK $VL" "$VR" "${#W[@]}" "${W[@]}" "$B" "${A[@]}" -- "$@"
  fi
  echo "fabd-node: job.view report: which paths outside its list this job used is unknown: this node has no /usr/bin/perl"
fi
exec "${W[@]}" "$B" "${A[@]}" -- "$@""#,
);

/// The start of a job no sandbox wraps (job.sandbox none, or job.unsandboxed): its submitter's env, from the file
/// REMOTE_RUN_SH wrote it to, then the job. A sandboxed one's is read by SANDBOX_SH, which hands it to bwrap alone.
const JOB_ENV_SH: &str = r#"FAB_INTERNAL_F=$FAB_INTERNAL_JOB_ENV; unset FAB_INTERNAL_JOB_ENV
{ exec 4<"$FAB_INTERNAL_F"; } 2>/dev/null || { echo 'fabd-node: refused before work: the job env could not be read' >&2; exit 97; }
rm -f -- "$FAB_INTERNAL_F"
while IFS= read -r -d '' FAB_INTERNAL_K <&4 && IFS= read -r -d '' FAB_INTERNAL_V <&4; do export -- "$FAB_INTERNAL_K=$FAB_INTERNAL_V"; done
exec 4<&-; unset FAB_INTERNAL_F FAB_INTERNAL_K FAB_INTERNAL_V
mkdir -p -- "$HOME" "$TMPDIR" "$CARGO_HOME" "$npm_config_store_dir" "$pnpm_config_store_dir" "$FAB_CACHE_HOME" "$COREPACK_HOME" 2>/dev/null
exec "$@"
"#;

const UNSANDBOXED_SH: &str = r#"echo "fabd-node: no sandbox (job.unsandboxed): this job runs with the node login's authority, in its unit's cgroup"
unset SSH_AUTH_SOCK SSH_AGENT_PID FAB_JOB_TMPFS_MB FAB_RUSTC_RAM_GB FAB_PNPM_TMP FAB_JOB_VIEW FAB_JOB_VIEW_RECORD
export FAB_JOB_TMP_ON_DISK="unsandboxed job: no sandbox mounts a tmpfs for it"
exec "$@"
"#;

pub const DEFAULT_SCCACHE_MOUNT: &str = "/tmp/fab-sccache";

/// The env word that tells the runner to compile this job through sccache, its value what goes through it (outside or all) and the cache size setting: the engine's alone, given to a Rust job of a project whose `ci.compile_cache` is not off; a last word `default` where the project names none, so a node without sccache says nothing to a job nobody asked for.
pub const COMPILE_CACHE_ENV: &str = "FAB_COMPILE_CACHE";
/// The env word that has SANDBOX_SH look, before a job that builds offline or with its network closed, whether the node holds what the job's lock files name, and fetch it if not: the most seconds a fetch takes, then the folders of the checkout to look in.
pub(crate) const CARGO_FETCH_ENV: &str = "FAB_CARGO_FETCH";
/// The most seconds that fetch takes of a job, which is never more than a quarter of the wall it has left.
const CARGO_FETCH_MAX_S: u64 = 300;

/// A folder of the checkout as CARGO_FETCH_ENV may name it: inside it, one word, nothing a shell reads.
fn plain_dir(dir: &str) -> bool {
    !dir.is_empty() && !dir.starts_with(['/', '-']) && dir.split('/').all(|p| p != "..")
        && dir.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

/// CARGO_FETCH_ENV's word for a job of command `argv`: None where it builds with the network, or runs no cargo it names. The
/// folders are the checkout's own and those the command goes to by name.
pub(crate) fn cargo_fetch_word(argv: &[String], offline_env: bool, closed: bool, wall_s: u64) -> Option<String> {
    const DIRS_MAX: usize = 4;
    let words: Vec<&str> = argv.iter().flat_map(|w| w.split(|c: char| c.is_whitespace() || ";&|()\"'".contains(c))).filter(|w| !w.is_empty()).collect();
    let offline = offline_env || words.iter().any(|w| matches!(*w, "--offline" | "--frozen") || *w == "CARGO_NET_OFFLINE=true");
    if wall_s < 4 || !(closed || (offline && words.iter().any(|w| w.rsplit('/').next() == Some("cargo")))) { return None; }
    let mut dirs = vec![".".to_owned()];
    // A job asked in a subfolder is submitted as a script that goes to its first operand.
    let rerouted = argv.get(4).filter(|_| argv.get(2).is_some_and(|s| s.starts_with("cd \"$1\"")));
    let named = words.windows(2).filter(|w| matches!(w[0], "cd" | "-C" | "--manifest-path")).map(|w| w[1])
        .chain(words.iter().filter_map(|w| w.strip_prefix("--manifest-path="))).chain(rerouted.map(String::as_str));
    for dir in named {
        let dir = dir.strip_suffix("Cargo.toml").unwrap_or(dir).trim_start_matches("./").trim_end_matches('/');
        if plain_dir(dir) && dirs.len() < DIRS_MAX && !dirs.iter().any(|d| d == dir) { dirs.push(dir.to_owned()); }
    }
    for lock in words.iter().filter(|_| words.contains(&"cp")).filter(|w| w.rsplit('/').next() == Some("Cargo.lock")) {
        let dir = lock.strip_suffix("Cargo.lock").unwrap_or(lock).trim_start_matches("./").trim_end_matches('/');
        let entry = format!("{}/Cargo.lock", if dir.is_empty() { "." } else { dir });
        if plain_dir(if dir.is_empty() { "." } else { dir }) && dirs.len() < DIRS_MAX && !dirs.contains(&entry) { dirs.push(entry); }
    }
    Some(format!("{} {}", (wall_s / 4).min(CARGO_FETCH_MAX_S), dirs.join(" ")))
}
/// Each sccache server's size bound, not a shared filesystem quota.
pub const DEFAULT_SCCACHE_CACHE_SIZE: &str = "20G";

pub fn fixed_mounts(checkout_mount: &str, sccache_mount: &str, target: &CargoTarget) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut checkout = checkout_mount.trim_end_matches('/').to_owned();
    let root = sccache_mount.trim_end_matches('/');
    if !root.is_empty() && matches!(target, CargoTarget::Warm { .. } | CargoTarget::Room) {
        if checkout.is_empty() { checkout = format!("{root}/src"); }
        out.push(("FAB_TARGET_MOUNT".to_owned(), format!("{root}/target")));
    }
    if !checkout.is_empty() { out.push(("FAB_CHECKOUT_MOUNT".to_owned(), checkout)); }
    out
}

const DEFAULT_SANDBOX_HOME_KEEP: &[&str] = &[
    ".cache/ms-playwright", ".local/bin", ".local/lib", ".local/share/uv/python",
    ".cargo/bin", ".rustup/toolchains", ".rustup/settings.toml",
    ".elan/bin", ".elan/toolchains", ".local/share/fab-dev-tools", ".local/share/fab-jvm",
    ".local/go-*", "node-*", "zig-*", ".pyenv", ".nvm", "/home/linuxbrew", "/run/systemd/resolve",
];

const DEFAULT_SANDBOX_HIDE: &[&str] = &["/work", "/scratch", "/mnt", "/models", "/media", "/home", "/var/log"];

fn sandbox_list_setting(setting: Option<&Value>, fallback: Option<&Value>, defaults: &[&str]) -> Vec<String> {
    setting
        .or(fallback)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)).collect())
        .unwrap_or_else(|| defaults.iter().map(|s| (*s).to_owned()).collect())
}

pub(crate) fn sandbox_keep(setting: Option<&Value>, fallback: Option<&Value>) -> String {
    sandbox_list_setting(setting, fallback, DEFAULT_SANDBOX_HOME_KEEP).join(":")
}

pub(crate) fn sandbox_hide(setting: Option<&Value>, fallback: Option<&Value>, state_root: &Path) -> String {
    let mut items = sandbox_list_setting(setting, fallback, DEFAULT_SANDBOX_HIDE);
    if state_root.is_absolute() {
        let root = state_root.to_string_lossy().into_owned();
        if !items.contains(&root) {
            items.push(root);
        }
    }
    items.join(":")
}

/// Whether the project's config doc `fab` section requires an explicit docker ask (`fab.docker_requires_ask`).
/// Per project, like the other fab project config: true (the default, no doc or no key), docker only with the ask;
/// false, a granted principal's every job has docker without asking. The ask-without-grant refusal is unconditional in
/// both modes. Project `config.set` refuses a doc whose value is not a boolean.
pub fn docker_requires_ask(doc: Option<&Value>) -> Result<bool, FabError> {
    let Some(fab) = doc.and_then(|d| d.get("fab")) else { return Ok(true) };
    let fab = fab.as_object().ok_or_else(|| FabError::bad_request("fab must be an object"))?;
    match fab.get("docker_requires_ask") {
        None => Ok(true),
        Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("fab.docker_requires_ask must be true or false")),
    }
}

/// Project `config.set` and the launch path use the same decoder. Only the job's
/// own sandbox resolves the tool name; it is never a command on the scheduler.
pub(crate) fn failure_debug(doc: &Value) -> Result<Option<(&str, u64)>, FabError> {
    let Some(fab) = doc.get("fab") else { return Ok(None) };
    let fab = fab.as_object().ok_or_else(|| FabError::bad_request("fab must be an object"))?;
    let Some(test) = fab.get("test") else { return Ok(None) };
    let test = test.as_object().ok_or_else(|| FabError::bad_request("fab.test must be an object"))?;
    let enabled = match test.get("failure_debug") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("fab.test.failure_debug must be true or false"))?,
    };
    let cap = match test.get("failure_debug_cap_s") {
        None => 60,
        Some(v) => v.as_u64().filter(|s| (1..=3600).contains(s))
            .ok_or_else(|| FabError::bad_request("fab.test.failure_debug_cap_s must be 1..3600 seconds"))?,
    };
    let tool = match test.get("failure_debug_bin") {
        None => "fab-test-debug",
        Some(v) => v.as_str().filter(|s| s.starts_with(|c: char| c.is_ascii_alphanumeric()) && s.len() <= 255
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
            .ok_or_else(|| FabError::bad_request("fab.test.failure_debug_bin must be one executable name on PATH"))?,
    };
    Ok(enabled.then_some((tool, cap)))
}

/// Wrapper for `sh` scripts that enables `-o pipefail` via `exec` when the host's `/bin/sh` supports it
/// (e.g. dash >= 0.5.12, bash), falls back to `bash --posix -o pipefail` on hosts where `/bin/sh` is an older
/// dash without `pipefail` (e.g. Ubuntu 22.04), and runs nothing where neither has it: a repeat believes the exit of a
/// piped line because it was started with pipefail (reds_first). It rewrites no script body and no `$0`/`$@`.
pub const SH_PIPEFAIL_WRAP: &str = r#"s=$1; shift; if ("$s" -o pipefail -c :) 2>/dev/null; then exec "$s" -o pipefail "$@"; elif (bash --posix -o pipefail -c :) 2>/dev/null; then exec bash --posix -o pipefail "$@"; else echo "fab: nothing ran: neither $s nor bash has pipefail here, and a piped test line is not run without it" >&2; exit 97; fi"#;

/// True if any pipeline in `script` invokes `grep`/`egrep`/`fgrep`/`rg` in a stage before the last stage
/// (e.g. `cargo test 2>&1 | grep -E 'panicked|error' | tail -5`), where a passing run with 0 matches makes
/// `grep` exit 1 and `pipefail` would turn a green run red. Quote-aware so `|` inside `'...'`/`"..."` is not a stage split.
fn has_mid_pipe_grep(script: &str) -> bool {
    let bytes = script.as_bytes();
    let (mut i, n) = (0usize, bytes.len());
    let (mut in_s, mut in_d, mut esc) = (false, false, false);
    let mut seg_start = 0usize;
    let mut stages: Vec<&str> = Vec::new();
    let is_grep_stage = |s: &str| {
        for tok in s.split_whitespace() {
            if tok.contains('=') && !tok.starts_with('-') { continue; }
            let cmd = tok.trim_start_matches(['(', '{', '!']).rsplit('/').next().unwrap_or("");
            if cmd.is_empty() { continue; }
            return matches!(cmd, "grep" | "egrep" | "fgrep" | "rg");
        }
        false
    };
    while i < n {
        let b = bytes[i];
        if esc { esc = false; i += 1; continue; }
        if !in_s && b == b'\\' { esc = true; i += 1; continue; }
        if !in_d && b == b'\'' { in_s = !in_s; i += 1; continue; }
        if !in_s && b == b'"' { in_d = !in_d; i += 1; continue; }
        if !in_s && !in_d {
            if b == b'|' && bytes.get(i + 1) != Some(&b'|') && (i == 0 || bytes[i - 1] != b'|') {
                stages.push(&script[seg_start..i]);
                i += if bytes.get(i + 1) == Some(&b'&') { 2 } else { 1 };
                seg_start = i;
                continue;
            }
            if matches!(b, b';' | b'\n')
                || (b == b'&' && bytes.get(i + 1) == Some(&b'&'))
                || (b == b'|' && bytes.get(i + 1) == Some(&b'|'))
            {
                if stages.iter().any(|s| is_grep_stage(s)) { return true; }
                stages.clear();
                i += if matches!(b, b'&' | b'|') { 2 } else { 1 };
                seg_start = i;
                continue;
            }
        }
        i += 1;
    }
    stages.iter().any(|s| is_grep_stage(s))
}

/// Returns true when an inline shell `-c` script pipes a test runner into a consumer and does not use
/// patterns that `pipefail` breaks on green runs (`| head`, `| grep -q`, mid-pipe `grep`/`rg`, or `set -e` with a pipe inside `$(...)`).
fn should_pipefail_script(script: &str, shell_has_e: bool) -> bool {
    use fleetd_infra::regex::Regex;
    use std::sync::LazyLock;
    static SINGLE_PIPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^|])\|(?:[^|]|$)").unwrap());
    static TEST_RUNNER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:cargo\s+(?:\+\S+\s+)?(?:test|nextest)|go\s+test|pytest|vitest|jest|node\s+--test)\b").unwrap()
    });
    static EARLY_CLOSE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[^|])\|&?\s*(?:/\S+/)?(?:head\b|(?:[ef]?grep|rg)\b[^|\n;&]*(?:\s-[A-Za-z]*q[A-Za-z]*\b|\s--quiet\b|\s--silent\b))").unwrap()
    });
    static SET_E: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[;&\n\s])set\s+(?:-[A-Za-z]*e[A-Za-z]*\b|-o\s+errexit\b)").unwrap()
    });
    static SUBSHELL_PIPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$\([^)]*[^|]\|[^|][^)]*\)").unwrap()
    });
    if !SINGLE_PIPE.is_match(script) || !TEST_RUNNER.is_match(script) { return false; }
    if EARLY_CLOSE.is_match(script) || has_mid_pipe_grep(script) { return false; }
    if (shell_has_e || SET_E.is_match(script)) && SUBSHELL_PIPE.is_match(script) { return false; }
    true
}

pub(crate) fn with_pipefail(argv: &mut Vec<String>) {
    let Some(shell) = argv.first().and_then(|s| s.rsplit('/').next()) else { return };
    if argv.len() < 3 || !matches!(shell, "bash" | "sh") { return; }
    let mut i = 1usize;
    let mut insert_at = 1usize;
    let mut has_e = false;
    let mut script_idx: Option<usize> = None;
    if shell == "bash" {
        // GNU bash requires `--long` options to precede short options like `-o pipefail`.
        while i < argv.len() {
            match argv[i].as_str() {
                "--help" | "--version" | "--dump-strings" | "--dump-po-strings" | "--noexec" => return,
                "--rcfile" | "--init-file" => { i = (i + 2).min(argv.len()); insert_at = i; }
                s if s.starts_with("--") && s.len() > 2 => { i += 1; insert_at = i; }
                _ => break,
            }
        }
    }
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" || (!arg.starts_with('-') && !arg.starts_with('+')) { break; }
        if matches!(arg, "-o" | "+o") {
            let opt = argv.get(i + 1).map(String::as_str);
            if opt == Some("pipefail") { return; }
            if arg == "-o" && opt == Some("errexit") { has_e = true; }
            i += 2;
            continue;
        }
        if matches!(arg, "-O" | "+O") { i += 2; continue; }
        let flags = &arg[1..];
        if flags.is_empty() { break; }
        if flags.contains('n') { return; }
        let minus = arg.starts_with('-');
        if minus && flags.contains('e') { has_e = true; }
        let has_c = minus && flags.contains('c');
        if flags.ends_with('o') {
            let opt = argv.get(i + 1).map(String::as_str);
            if opt == Some("pipefail") { return; }
            if minus && opt == Some("errexit") { has_e = true; }
            i += 2;
            if has_c { script_idx = Some(i); break; }
            continue;
        }
        i += 1;
        if has_c { script_idx = Some(i); break; }
    }
    let Some(script) = script_idx.and_then(|idx| argv.get(idx)) else { return };
    if !should_pipefail_script(script, has_e) { return; }
    if shell == "bash" {
        argv.splice(insert_at..insert_at, ["-o".to_owned(), "pipefail".to_owned()]);
    } else {
        let sh = argv[0].clone();
        let orig = std::mem::take(argv);
        argv.reserve(orig.len() + 4);
        argv.extend([sh, "-c".to_owned(), SH_PIPEFAIL_WRAP.to_owned(), "fab-pipefail".to_owned()]);
        argv.extend(orig);
    }
}

#[cfg(test)]
mod left_behind_tests {
    /// The whole ending as a job runs it: the scope given by name, looked up, its processes ended, the line written. Only the two
    /// kernel paths in the script's text are a made folder here; a job can set neither, and cgroup.procs holds this test's own.
    #[test]
    fn a_command_that_leaves_a_loop_behind_ends_with_its_exit_code() {
        let dir = std::env::temp_dir().join(format!("fab-left-{}", std::process::id()));
        let at = "/fab.slice/fab-att_x.scope";
        let procs = dir.join(&at[1..]).join("cgroup.procs");
        std::fs::create_dir_all(procs.parent().unwrap()).unwrap();
        let own = dir.join("self-cgroup");
        std::fs::write(&own, format!("0::{at}\n")).unwrap();
        let script = include_str!("failure_debug.sh");
        assert!(script.contains("/proc/self/cgroup") && script.contains("/sys/fs/cgroup"));
        let script = script.replace("/proc/self/cgroup", own.to_str().unwrap()).replace("/sys/fs/cgroup", dir.to_str().unwrap());
        let run = |scope: &str, left_s: &str, command: &str| {
            // Not the compile cache server of the job this test runs in, which the ending asks to stop, nor that job's own build.
            let out = std::process::Command::new("bash").env_remove("SCCACHE_SERVER_UDS").env_remove("FAB_JOB_SCRATCH")
                .args(["-c", &script, "x", "", "5", "9999999999", "", "", "", "", scope, left_s, "1", "sh", "-c", command, "sh"])
                .arg(&procs).output().unwrap();
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let (code, log) = run("fab-att_x.scope", "3", "(for i in $(seq 200); do sleep 0.2; done) & echo $! >>\"$1\"; (trap '' TERM; exec sleep 40) & echo $! >>\"$1\"; (sleep 1; echo late) & echo $! >>\"$1\"; echo said; exit 3");
        // A cgroup of another name is never looked at: with no grace, a look would end the sleep and say so.
        std::fs::write(&procs, "").unwrap();
        let other = run("fab-att_y.scope", "0", "sleep 1 & echo $! >>\"$1\"; echo said");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(code, Some(3), "{log}");
        // What it still wrote in the grace is kept; the one that ended by itself is not counted.
        assert!(log.starts_with("said\nlate\n[fab] 2 processes the command left behind were ended: "), "{log}");
        assert_eq!(other, (Some(0), "said\n".to_owned()));
    }
}

#[cfg(test)]
mod pipefail_tests {
    use super::{with_pipefail, SH_PIPEFAIL_WRAP};

    fn run(args: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        with_pipefail(&mut v);
        v
    }

    #[test]
    fn with_pipefail_only_wraps_safe_piped_test_runner_inline_scripts() {
        assert_eq!(
            run(&["bash", "-lc", "cargo test -p app 2>&1 | tail -8"]),
            vec!["bash", "-o", "pipefail", "-lc", "cargo test -p app 2>&1 | tail -8"]
        );
        assert_eq!(
            run(&["bash", "-c", "go test ./... | grep FAIL"]),
            vec!["bash", "-o", "pipefail", "-c", "go test ./... | grep FAIL"]
        );
        assert_eq!(
            run(&["bash", "-c", "cargo test 2>&1 | grep -E 'panicked|error'"]),
            vec!["bash", "-o", "pipefail", "-c", "cargo test 2>&1 | grep -E 'panicked|error'"]
        );
        assert_eq!(
            run(&["sh", "-c", "pytest tests/ | tail -20"]),
            vec!["sh", "-c", SH_PIPEFAIL_WRAP, "fab-pipefail", "sh", "-c", "pytest tests/ | tail -20"]
        );
        // Never touched: | head, | grep -q, mid-pipe grep/rg, set -e + $(... | ...), script files, non-runner pipes, || only, no pipe.
        for unchanged in [
            vec!["bash", "-lc", "cargo test -p app 2>&1 | head -3"],
            vec!["bash", "-lc", "cargo test -p app 2>&1 | grep -q ok"],
            vec!["bash", "-lc", "cargo test -p app 2>&1 | grep -Fq ok"],
            vec!["bash", "-lc", "cargo test 2>&1 | grep -E 'panicked|error' | tail -5"],
            vec!["bash", "-lc", "cargo test 2>&1 | rg 'panicked|FAILED' | tail -5"],
            vec!["bash", "-c", "set -e; n=$(grep a b | cut -d: -f2); cargo test -p app | tail -5"],
            vec!["bash", "-ec", "n=$(grep a b | cut -d: -f2); cargo test -p app | tail -5"],
            vec!["bash", "wallet-gui/mobile/scripts/build-apk.sh"],
            vec!["sh", "scripts/land-secrets-check", "a", "b"],
            vec!["bash", "-c", "cargo build 2>&1 | tail -5"],
            vec!["bash", "-c", "cargo test -p app || echo fail"],
            vec!["bash", "-c", "cargo test -p app"],
            vec!["bash", "+o", "pipefail", "-c", "cargo test -p app | tail -5"],
        ] {
            let want: Vec<String> = unchanged.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(run(&unchanged), want, "{unchanged:?}");
        }
    }
}

/// `build_sandbox_argv` ends in the untouched command. Insert the debugger there,
/// never outside the sandbox, and skip it rather than exceed the existing frame budget.
#[allow(clippy::too_many_arguments)]
pub(crate) fn with_failure_debug(boxed: &mut Vec<String>, argc: usize, tool: &str, cap: u64, deadline: u64, before: crate::reds_first::Before, attempt: &str, config: &FabConfig) {
    let prefix = ["bash".into(), "-c".into(), include_str!("failure_debug.sh").into(),
        "fab-failure-debug".into(), tool.into(), cap.to_string(), deadline.to_string(),
        before.again, before.say, before.names, if before.counted { "1" } else { "" }.into(),
        format!("fab-{attempt}.scope"), LEFT_BEHIND_GRACE_S.to_string(), kill_grace_s(config).to_string()];
    let bytes = boxed.iter().chain(&prefix).map(|a| a.len() as u64 + 1).sum::<u64>();
    if bytes <= extra_u64(config, "job.max_argv_bytes", DEFAULT_MAX_ARGV_BYTES) {
        let at = boxed.len() - argc;
        boxed.splice(at..at, prefix);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn box_node_argv(
    sandbox: &str,
    node_root: &str,
    keep: &str,
    hide: &str,
    key: &str,
    node_network: &str,
    isolated_network: Option<&str>,
    unsandboxed: bool,
    docker: bool,
    userns_helper: Option<&str>,
    argv: &[String],
) -> Result<Vec<String>, FabError> {
    if sandbox == "none" {
        return Ok(argv.to_vec());
    }
    if unsandboxed {
        let mut out = vec![
            "sh".into(),
            "-c".into(),
            UNSANDBOXED_SH.into(),
            "fabd-unsandboxed".into(),
        ];
        out.extend(argv.iter().cloned());
        return Ok(out);
    }
    if sandbox != "bwrap" {
        return Err(FabError::bad_request(format!("job.sandbox '{sandbox}' is not none or bwrap")));
    }
    let mut out = build_sandbox_argv(node_root, keep, hide, key, node_network, isolated_network, docker, argv)?;
    if let Some(helper) = userns_helper {
        let grants = &mut out[SANDBOX_GRANTS_AT];
        if !grants.is_empty() { grants.push(','); }
        grants.push_str(&format!("userns={helper}"));
    }
    Ok(out)
}

/// Where `build_sandbox_argv` places `SANDBOX_SH`'s `$6` grants word: after bash, -c, script, name and five arguments.
const SANDBOX_GRANTS_AT: usize = 9;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobIsolation {
    pub network: String,
    pub pid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<Value>,
}

/// Effective sandbox network word: a job's `isolated_network: "none"` narrows `shared` to `none` and never widens `none`.
pub fn sandbox_network(node_network: &str, isolated_network: Option<&str>) -> Result<String, FabError> {
    if !matches!(node_network, "shared" | "none") { return Err(FabError::bad_request(format!("job.sandbox_network '{node_network}' is not shared or none"))); }
    Ok(if isolated_network == Some("none") { "none" } else { node_network }.to_owned())
}

/// Namespaces fabd's bwrap sandbox gives this job (`{network, pid}`, and the `view` receipt beside them), or `None` outside
/// bwrap (`job.sandbox != bwrap` or unsandboxed).
pub fn job_isolation(sandbox: &str, node_network: &str, isolated_network: Option<&str>, unsandboxed: bool, view: Option<Value>) -> Result<Option<JobIsolation>, FabError> {
    if sandbox != "bwrap" || unsandboxed { return Ok(None); }
    Ok(Some(JobIsolation { network: sandbox_network(node_network, isolated_network)?, pid: "private".to_owned(), view }))
}

/// What a person does where no sandbox can take the network away.
const WITHOUT_ISOLATION: &str = "Nothing ran. Leave --isolated-network out to run the job with the network on, or send it to a machine that has the sandbox";

/// Refusal reason when a job's `isolated_network` ask cannot be granted (checked at submit AND again before launch).
#[allow(clippy::too_many_arguments)]
pub fn isolation_refusal(sandbox: &str, node_network: &str, isolated_network: Option<&str>, executor: Option<&str>, unsandboxed: bool, docker: bool, hub_ports: &[u16], is_land: bool) -> Option<(ErrorCode, String)> {
    let ask = isolated_network?;
    if ask != "none" { return Some((ErrorCode::BadRequest, "isolated_network asks only for none: a job may narrow its node's network, never widen it".to_owned())); }
    if is_land { return Some((ErrorCode::BadRequest, "isolated_network none is for a direct job, not a land supervisor".to_owned())); }
    if let Some(ex) = executor.filter(|e| matches!(*e, "local" | "local-process")) {
        return Some((ErrorCode::ExecutorRefused, format!("{ex} runs no fabd sandbox, so it cannot take a job's network away. {WITHOUT_ISOLATION}")));
    }
    if !hub_ports.is_empty() { return Some((ErrorCode::BadRequest, "hub ports require a direct node job with shared loopback networking".to_owned())); }
    if sandbox != "bwrap" || unsandboxed { return Some((ErrorCode::ExecutorRefused, format!("only a job in Fab's sandbox can run without a network, and {}. {WITHOUT_ISOLATION}", if unsandboxed { "this job asked to run outside it" } else { "there is none here: it needs Linux with bubblewrap, and job.sandbox set to bwrap" }))); }
    if docker { return Some((ErrorCode::BadRequest, "isolated_network none: the docker socket starts containers on the node's network".to_owned())); }
    if !matches!(node_network, "shared" | "none") { return Some((ErrorCode::BadRequest, format!("job.sandbox_network '{node_network}' is not shared or none"))); }
    None
}

/// Build the `bash -c SANDBOX_SH fabd-sandbox ...` command vector (`NodeRunner._boxed` / `_network`).
#[allow(clippy::too_many_arguments)]
pub fn build_sandbox_argv(node_root: &str, keep: &str, hide: &str, key: &str, node_network: &str, isolated_network: Option<&str>, docker: bool, argv: &[String]) -> Result<Vec<String>, FabError> {
    let net = sandbox_network(node_network, isolated_network)?;
    let grants = if docker { "docker" } else { "" }.to_owned();
    let mut out = vec!["bash".into(), "-c".into(), SANDBOX_SH.into(), "fabd-sandbox".into(), node_root.into(), keep.into(), hide.into(), key.into(), net, grants];
    out.extend(argv.iter().cloned());
    Ok(out)
}


pub(crate) const DEFAULT_COMPUTE_SLICE: &str = "fab.slice";
const DEFAULT_DOCKER_SLICE: &str = "fab-docker.slice";
pub(crate) const DEFAULT_BROWSERS_DIR: &str = ".cache/ms-playwright";

pub(crate) fn valid_browsers_dir(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'+' | b':' | b'@' | b'-'))
        && !value.split('/').any(|part| part == "..")
}

/// Resolve `node.browsers_dir` from `FabConfig` (`DEFAULT_BROWSERS_DIR` when unset, `None` when explicitly invalid).
pub(crate) fn configured_browsers_dir(cfg: &FabConfig) -> Option<String> {
    match cfg.extra.get("node.browsers_dir").and_then(Value::as_str) {
        Some(s) => valid_browsers_dir(s).then(|| s.to_owned()),
        None => Some(DEFAULT_BROWSERS_DIR.to_owned()),
    }
}
const DEFAULT_LAUNCH_TIMEOUT_S: u64 = 900;
const DEFAULT_SHIP_TRIES: u64 = 2;
/// node.ship_link_tries: the pushes one ship may make while the ssh link to the node is refused at connect (a link drop: a
/// cable moved, a switch restarted), and node.ship_link_wait_ms the wait before each next push. 6 x 5 s rides out a ~25 s drop.
const DEFAULT_SHIP_LINK_TRIES: u64 = 6;
const DEFAULT_SHIP_LINK_WAIT_MS: u64 = 5000;
/// The most source pushes the hub packs at once over every node; and one push per (node, repo mirror) at a time, so
/// the next finds the objects there and sends a delta or nothing.
const SHIPS_AT_ONCE: usize = 4;
/// How often a ship waiting its turn looks at its cancel, a handoff and its time limit (a turn given up wakes it at once).
const SHIP_WAIT_LOOK: Duration = Duration::from_millis(250);
const DEFAULT_SSH_CONNECT_TIMEOUT_S: u64 = 10;
/// `ssh.server_alive_interval_s` x `ssh.server_alive_count_max`: an attempt's session that stops answering ends (exit
/// 255, node quarantine) instead of holding the job RUNNING to its timeout. 0 leaves ssh's own setting.
const DEFAULT_SSH_SERVER_ALIVE_INTERVAL_S: u64 = 15;
const DEFAULT_SSH_SERVER_ALIVE_COUNT_MAX: u64 = 4;
/// `node.kill_grace_s`: TERM to KILL on a cancel or a lost session's stop.
pub(crate) const DEFAULT_KILL_GRACE_S: u64 = 1;
/// How long what a job's ended command left running has to end by itself, its output still kept (failure_debug.sh).
const LEFT_BEHIND_GRACE_S: u64 = 5;
pub(crate) fn kill_grace_s(config: &FabConfig) -> u64 {
    extra_u64(config, "node.kill_grace_s", DEFAULT_KILL_GRACE_S)
}
/// `node.lifeline_adopt_grace_s`: how long a node attempt outlives its lost session for a restarted fabd to adopt it (LIFELINE_SH, REMOTE_ADOPT_SH) before it is stopped as a lost session's attempt; 0 stops it at once.
pub const DEFAULT_LIFELINE_ADOPT_GRACE_S: u64 = 1800;
/// `node.log_stream_poll_ms`: how often an attempt's session copies new bytes of its node log to the hub.
pub const DEFAULT_LOG_STREAM_POLL_MS: u64 = 500;
/// `node.adopt_probe_retries`: how often an attempt probe (`node_attempt`, REMOTE_ADOPT_SH) is asked again after
/// ssh exits 255 or the call cannot run, 1 s, 2 s, 4 s... apart, before the probe's error stands. A restarted fabd
/// probes every RUNNING attempt at once, twice each (`recover_orphans` and `adopt_attempt`), and a node's sshd past
/// MaxStartups resets the surplus.
pub const DEFAULT_ADOPT_PROBE_RETRIES: u64 = 3;
/// `node.adopt_ssh_per_node`: the most attempt probes one node is asked at once; the rest wait their turn. Below sshd's
/// MaxStartups start (10), so a restart's burst never reaches the refusals.
pub const DEFAULT_ADOPT_SSH_PER_NODE: u64 = 4;
/// How many seconds a node's shared ssh master (ControlMaster) outlives its last short call.
pub const SSH_PERSIST_S: u64 = 60;
const SSH_CONTROL_DIR_BYTES: usize = 107 - 1 - 40 - 17;

/// The argv of the short calls: `own` with a shared master per node (ControlMaster=auto under `control_dir`,
/// ControlPersist `persist_s`), each option only when `own` names none of its own (ssh keeps the first value it reads).
/// No master when `persist_s` is 0, there is no control directory, or it is too long for a socket path.
pub(crate) fn shared_dial(own: &[String], control_dir: Option<&Path>, persist_s: u64) -> Vec<String> {
    let Some((prog, rest)) = own.split_first() else { return Vec::new() };
    let Some(dir) = control_dir.filter(|d| persist_s > 0 && d.as_os_str().len() <= SSH_CONTROL_DIR_BYTES) else { return own.to_vec() };
    let named = |opt: &str| rest.iter().any(|a| a.to_ascii_lowercase().contains(&opt.to_ascii_lowercase())) || rest.iter().any(|a| a == "-S");
    let mut out = vec![prog.clone()];
    for (opt, value) in [("ControlMaster", "auto".to_owned()), ("ControlPath", format!("{}/%C", dir.display())), ("ControlPersist", persist_s.to_string())] {
        if !named(opt) { out.extend(["-o".to_owned(), format!("{opt}={value}")]); }
    }
    out.extend(rest.iter().cloned());
    out
}

fn ssh_control_dir(data_dir: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let here = data_dir.join("run").join("ssh");
    if here.as_os_str().len() > SSH_CONTROL_DIR_BYTES { return None; }
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&here).ok()?;
    Some(here)
}
/// The shared ssh masters of this state root that still run, by the title OpenSSH gives them (`ssh: SOCKET [mux]`): a master
/// detaches from the call that opened it, so it is no child of fabd's. Each was asked to leave (SharedMasters::drain) and
/// does once its last channel closes; one that has not is sent SIGTERM. -> how many were.
pub(crate) fn end_ssh_masters(data_dir: &Path) -> usize {
    let title = format!("ssh: {}/", data_dir.join("run").join("ssh").display());
    let running = || -> Vec<(u32, u64)> {
        fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| { // fail-open-allow: what cannot be read is gone or not ours; the service manager ends what is left
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let line = fs::read(e.path().join("cmdline")).ok()?; // fail-open-allow: a process that ended while it is read is gone
            let line = String::from_utf8_lossy(&line);
            (line.starts_with(&title) && line.contains(" [mux]")).then_some(())?;
            Some((pid, u64::try_from(fleetd_infra::proc::process_starttime(pid)?).ok()?))
        }).collect()
    };
    let pids = |of: &[(u32, u64)]| of.iter().map(|(pid, _)| *pid).collect::<Vec<_>>();
    let half = fleetd_infra::proc::EXIT_TAIL / 2;
    if fleetd_infra::proc::gone_within(&pids(&running()), half).is_empty() { return 0; }
    let late = running();
    for (pid, started) in &late { let _ = fleetd_infra::proc::signal_verified(*pid, *started, 15); }
    let left = fleetd_infra::proc::gone_within(&pids(&late), half);
    if !left.is_empty() { eprintln!("fabd: stop: shared ssh masters {left:?} still run after SIGTERM"); }
    late.len()
}

const DEFAULT_TARGET_SLOTS_MAX: u64 = 4;
const DEFAULT_TARGET_SLOT_POLL_MS: u64 = 500;
const DEFAULT_TARGET_SLOT_WAIT_MAX_S: u64 = 120;
const DEFAULT_TARGET_SLOT_CAP_MEASURE_S: u64 = 60;
/// REMOTE_RUN_SH _ct_order: a job tries the free warm slot whose last checkout is closest to its
/// own commit first, reading every slot's distance (the project's own crates to rebuild, then the files a git tree diff names) within this many seconds; a
/// distance it cannot read is the lowest free slot.
const SLOT_CLOSEST_S: u64 = 2;
/// Only among slots whose last release left at least this percent of what the fullest
/// left. A slot that built one crate of a near tree is colder than a whole build of a far one, and placement charged this
/// job a slot holding about what the repo's slots hold (JobEngine::next_slots).
pub(crate) const SLOT_CLOSEST_MIN_PCT: u64 = 50;
/// REMOTE_RUN_SH _ct_settle: how many seconds a job's end waits for the processes its command left, so the slot's
/// next job may keep its checkout's times.
const SLOT_SETTLE_S: u64 = 5;
/// SLOT_SWEEP_SH at release: the newest units kept per crate unit and config (0: no sweep).
const DEFAULT_WARM_SLOT_KEEP_PER_CRATE: u64 = 1;
const DEFAULT_GC_KEEP_GENERATIONS: u64 = 2;
/// `node.warm_slot_stamp_mtimes` (REMOTE_RUN_SH _ct_stamp): a warm slot's checkout keeps the times of the files the slot's
/// last checkout had, and every other file reads newer than any build there; off, the checkout keeps git archive's times.
const DEFAULT_WARM_SLOT_STAMP_MTIMES: bool = true;
const DEFAULT_CPU_WEIGHT_PER_CORE: u64 = 100;
/// `job.weight_by_claim`: a scope's CPUWeight follows its claim (engine::CpuClaim): the cores admission holds for it (an elastic grant's least, else its grant) x `job.cpu_weight_per_core` x its class's [`CPU_WEIGHT_CLASS_FACTOR`], and its IOWeight is `job.io_weight_held` for a grant held whole, else `job.io_weight_elastic`.
const DEFAULT_WEIGHT_BY_CLAIM: bool = true;
/// `job.io_weight_held`: the IOWeight of a scope whose grant admission holds whole (CpuClaim::least None: a gate, land work, quiet work, an exact or fixed ask).
const DEFAULT_IO_WEIGHT_HELD: u64 = 1000;
/// `job.io_weight_elastic`: the IOWeight of an elastic grant's scope, systemd's default 100.
const DEFAULT_IO_WEIGHT_ELASTIC: u64 = 100;
/// By how much a class's scope outweighs its cores: a land or p0 job sharing a node with bulk work wins the CPU when both want it.
const CPU_WEIGHT_CLASS_FACTOR: [(&str, f64); 7] =
    [("land", 10.0), ("keeper", 10.0), ("gate-authority", 10.0), ("push-proof", 10.0), ("p0", 10.0), ("normal", 1.0), ("background", 0.2)];

const DEFAULT_CPU_BURST: bool = true;
/// How a scope of each class shares its node's CPU: `job.cpu_burst`, `job.weight_by_claim` and
/// [`CPU_WEIGHT_CLASS_FACTOR`]. The runner starts scopes by it, and admission asks it which
/// running scopes give back the cores they use past their grants (JobEngine::burst_given_back).
#[derive(Debug, Clone)]
pub(crate) struct CpuShare { burst: bool, pub(crate) weight_by_claim: bool, per_core: u64 }

impl CpuShare {
    pub(crate) fn read(config: &FabConfig) -> Self {
        let on = |key: &str, default: bool| config.extra.get(key).and_then(Value::as_bool).unwrap_or(default);
        Self {
            burst: on("job.cpu_burst", DEFAULT_CPU_BURST),
            weight_by_claim: on("job.weight_by_claim", DEFAULT_WEIGHT_BY_CLAIM),
            per_core: extra_u64(config, "job.cpu_weight_per_core", DEFAULT_CPU_WEIGHT_PER_CORE).max(1),
        }
    }

    /// [`CPU_WEIGHT_CLASS_FACTOR`] of the class: an empty class reads `normal`, a class it does not name 1, and every
    /// class 1 while `job.weight_by_claim` is false.
    pub(crate) fn factor(&self, class: &str) -> f64 {
        if !self.weight_by_claim { return 1.0; }
        CPU_WEIGHT_CLASS_FACTOR.iter().find(|(c, _)| *c == if class.is_empty() { "normal" } else { class }).map_or(1.0, |(_, f)| *f)
    }

    pub(crate) fn weight(&self, cores: u32, claim: &CpuClaim) -> u64 {
        let claimed = match claim.least { Some(least) if self.weight_by_claim => least.min(cores), _ => cores };
        let w = f64::from(claimed.max(1)) * self.per_core as f64 * self.factor(&claim.class);
        // `as` saturates (an infinite weight reads u64::MAX, NaN 0), and the clamp keeps systemd's bounds.
        (w.round() as u64).clamp(1, 10_000)
    }

    pub(crate) fn bursts(&self, claim: &CpuClaim) -> bool {
        self.burst && self.factor(&claim.class) <= self.factor("normal")
    }

    /// A scope capped only because its class outweighs normal (`land`, `p0`): eligible to follow idle CPUs
    /// (`idle_cap_round`), and only while `job.cpu_burst` is on.
    pub(crate) fn capped_by_weight(&self, claim: &CpuClaim) -> bool {
        self.burst && self.factor(&claim.class) > self.factor("normal")
    }
}

pub(crate) const DEFAULT_CPU_QUOTA_PERCENT_PER_CORE: u64 = 125;
/// Each container a job creates through its docker front (SANDBOX_SH) may use its job's grant (`--cpus`), or this
/// many where the grant is smaller; a smaller limit of the caller's stands and a larger one is lowered.
pub const DOCKER_LEAST_CPUS: u64 = 2;
/// The engine's word for it to SANDBOX_SH, on a docker job.
pub(crate) const DOCKER_LEAST_CPUS_ENV: &str = "FAB_DOCKER_LEAST_CPUS";
/// `job.tasks_max`: per-job cgroup task ceiling (`TasksMax` / `pids.max`), bounding processes and threads together
/// so a runaway fork loop stops at its own bound instead of exhausting the node. 0 means no bound (`infinity`).
pub const TASKS_MAX: &str = "job.tasks_max";
pub const DEFAULT_TASKS_MAX: u64 = 16_384;
pub const MAX_TASKS_MAX: u64 = 1_000_000;
/// `job.tasks_max` is what a job of up to this many cores may hold; a wider one may hold that much more ([`task_bound`]).
const TASKS_MAX_CORES: u64 = 32;
/// A job's bound where it may hold `cores`: `job.tasks_max`, or a thirty-second of it a core when that is more (512 a core as
/// shipped), never over [`MAX_TASKS_MAX`]; 0 (no bound) stays 0.
pub(crate) fn task_bound(tasks_max: u64, cores: u32) -> u64 {
    tasks_max.max((tasks_max / TASKS_MAX_CORES).saturating_mul(u64::from(cores))).min(MAX_TASKS_MAX)
}
/// Internal supervisor-only env marker carrying effective `job.tasks_max` from `JobEngine` into executors (stripped before child env).
pub(crate) const INTERNAL_TASKS_MAX_ENV: &str = "FAB_INTERNAL_TASKS_MAX";

/// What a scope held for a waiting gate may use per granted core (`Executor::hold_attempt`): job.cpu_quota_percent_per_core,
/// never under 100 (0 sets none there, and a hold always caps). Past 100 a held job that uses its grant reads past it, so the
/// grant round grows it back once the gate has gone (its GROW asks use at job.grant_release_grow_share of its claim).
pub(crate) fn hold_percent_per_core(config: &FabConfig) -> u64 {
    config.extra.get("job.cpu_quota_percent_per_core").and_then(Value::as_u64).unwrap_or(DEFAULT_CPU_QUOTA_PERCENT_PER_CORE).max(100)
}
/// The node's lock command GATE_HOLD_SH holds its gate-hold.lock with (util-linux; the scheduler's own locks are the base
/// crate's, so the name is not spelled in this crate, as fabd_node.rs REMOTE_LOCK_CMD).
pub(crate) const GATE_LOCK_CMD: &str = concat!("fl", "ock");
const DEFAULT_GATE_ISOLATION: bool = true;
const DEFAULT_TEST_SHARD_TIMEOUT_S: u64 = 60;
pub const DEFAULT_RESIZE_MIN_INTERVAL_S: f64 = 1.0;
const DOOR_ASK_MAX_BYTES: usize = 4096;

/// The hub's word that placement put this attempt's room on its node's overflow volume (engine SCRATCH_VOLUME_KEY,
/// placement.disk_overflow): the runner makes the room there (SPILL_ROOM_SH) before anything is shipped into it. Never
/// forwarded to the job.
pub(crate) const INTERNAL_SCRATCH_VOLUME_ENV: &str = "FAB_INTERNAL_SCRATCH_VOLUME";
/// INTERNAL_SCRATCH_VOLUME_ENV's one value.
pub(crate) const SCRATCH_VOLUME_OVERFLOW: &str = "overflow";
/// The hub's word for a spilled job's warm target (engine SpillTarget): a land gate's `in_place <wait s> <min held bytes>` (a slot
/// holding at least that much on the hot store, else one on the overflow volume) or `overflow <wait s>`, the wait
/// placement.spill_warm_wait_s; any other job's `idle <min held bytes>` (0: none on the hot store), which waits for no slot
/// and makes none. Read only beside INTERNAL_SCRATCH_VOLUME_ENV and a Warm target; never forwarded to the job.
pub(crate) const INTERNAL_SPILL_TARGET_ENV: &str = "FAB_INTERNAL_SPILL_TARGET";

/// The hub's word for the kind of build a job is, then for all builds like it (`build_kind`); the run script keeps what each kind uses (_ct_used). Never forwarded.
pub(crate) const INTERNAL_BUILD_KIND_ENV: &str = "FAB_INTERNAL_BUILD_KIND";

/// One kind of build: the job's kind (kind_identity), or for the builds like it the crates it tests or its program, with what its own env tells cargo and rustc, 16 hex.
pub(crate) fn build_kind(kind: &str, env: &BTreeMap<String, String>) -> String {
    let own = env.iter().filter(|(k, _)| k.starts_with("CARGO") || k.starts_with("RUST")).map(|(k, v)| format!("\0{k}={v}")).collect::<String>();
    fleetd_infra::crypto::sha256_hex(format!("{kind}{own}").as_bytes())[..16].to_owned()
}

/// (Minimum bytes already held in place, wait s, only a slot that is there). Zero means overflow, including old in-place
/// words without a minimum.
fn spill_target_word(req: &ExecutionRequest) -> Option<(u64, u64, bool)> {
    if req.env.get(INTERNAL_SCRATCH_VOLUME_ENV).map(String::as_str) != Some(SCRATCH_VOLUME_OVERFLOW) { return None; }
    let (arm, rest) = req.env.get(INTERNAL_SPILL_TARGET_ENV)?.split_once(' ')?;
    let (wait, minimum) = rest.split_once(' ').unwrap_or((rest, ""));
    let wait = wait.parse().ok()?;
    match arm {
        "in_place" => Some((minimum.parse().unwrap_or(0), wait, false)),
        "overflow" => Some((0, wait, false)),
        "idle" => Some((rest.parse().ok()?, 0, true)),
        _ => None,
    }
}

/// The room of an attempt placement put on its node's overflow volume (`$1`, the attempt): made at
/// `<work volume>/fab-spill/<attempt>` (_fab_work_vol) and linked at the room's usual path, `$R/hot/jobs/<attempt>`, so every
/// script that reaches a room by its key (the shipped tree and input, the run, lookup, observe, cancel, adopt) reaches
/// this one, and the job's Cargo target in it (`<room>/target`) is on that volume too. Made once, before anything is
/// shipped; again for the same attempt it answers the same room. No room is made, and the attempt fails as infra, when
/// the node reads no overflow volume beside its hot store or the usual path already holds a room on the hot store.
const SPILL_ROOM_SH: &str = concat!(work_volume_sh!(), r#"# FAB_SPILL_ROOM
H="$R/hot"; J="$H/jobs/$1"
WV=$(_fab_work_vol "$H") || { echo "fabd-node: no overflow volume beside the hot store reads on this node" >&2; exit 3; }
S="${WV#* }/fab-spill/$1"
mkdir -p -m 700 -- "$H/jobs" "$S" && chmod 700 -- "$H/jobs" "$S" || { echo "fabd-node: could not make the room $S" >&2; exit 4; }
if [ -L "$J" ]; then
  [ "$(readlink -- "$J")" = "$S" ] || { echo "fabd-node: $J links elsewhere than $S" >&2; exit 5; }
elif [ -e "$J" ]; then echo "fabd-node: $J already holds a room on the hot store" >&2; exit 5
else ln -s -- "$S" "$J" || { echo "fabd-node: could not link $J to $S" >&2; exit 4; }
fi
printf 'spill %s\n' "$S"
"#);
/// Internal supervisor-only env marker carrying effective `artifact.error_exit` from `JobEngine` into executors (stripped before child env).
pub(crate) const INTERNAL_ARTIFACT_ERROR_EXIT_ENV: &str = "FAB_INTERNAL_ARTIFACT_ERROR_EXIT";
pub(crate) const INTERNAL_SCRATCH_ASK_GB_ENV: &str = "FAB_INTERNAL_SCRATCH_ASK_GB";
/// The most a job's `MemoryMax` may become for a mounted memory folder its env names (MEM_HOLD_SH `_mem_folder`); none
/// for a job with a limit of its own.
pub(crate) const INTERNAL_FOLDER_MAX_ENV: &str = "FAB_INTERNAL_FOLDER_MAX";
/// The size in MB of a sandboxed job's RAM tmp (crate::job_tmp, stamped as it was placed): REMOTE_RUN_SH hands it on and
/// SANDBOX_SH mounts it on TMPDIR; 0 or unset leaves TMPDIR in the job's scratch on disk. A job's own env never names it.
pub(crate) const JOB_TMPFS_ENV: &str = "FAB_JOB_TMPFS_MB";
pub(crate) const PNPM_TMP_ENV: &str = "FAB_PNPM_TMP";
/// Why a job's tmp is on disk, in the job's own environment beside a JOB_TMPFS_ENV of 0.
pub(crate) const JOB_TMP_ON_DISK_ENV: &str = "FAB_JOB_TMP_ON_DISK";
/// Marker `JobEngine` puts in `FAB_HOME_PROFILE` when `isolated_home == false` (stripped by `NodeRunnerExecutor`).
pub(crate) const OPEN_HOME_MARKER: &str = "open";
/// Cooldown after a failed/timed-out silence-watchdog observe SSH probe to a host, preventing K*timeout stalls.
const OBSERVE_HOST_COOLDOWN_MS: u64 = 15_000;

fn extra_u64(config: &FabConfig, key: &str, default: u64) -> u64 {
    config.extra.get(key).and_then(Value::as_u64).unwrap_or(default)
}

/// The executor's ssh argv: the configured one with ConnectTimeout and ServerAlive options first (ssh keeps the first
/// value it reads), each only when the configured argv does not already name it.
fn dial_argv(config: &FabConfig, base: &[String]) -> Vec<String> {
    let Some((prog, rest)) = base.split_first() else { return Vec::new() };
    let mut out = vec![prog.clone()];
    for (opt, key, default) in [
        ("ConnectTimeout", "ssh.connect_timeout_s", DEFAULT_SSH_CONNECT_TIMEOUT_S),
        ("ServerAliveInterval", "ssh.server_alive_interval_s", DEFAULT_SSH_SERVER_ALIVE_INTERVAL_S),
        ("ServerAliveCountMax", "ssh.server_alive_count_max", DEFAULT_SSH_SERVER_ALIVE_COUNT_MAX),
    ] {
        let v = extra_u64(config, key, default);
        if v > 0 && !rest.iter().any(|a| a.to_ascii_lowercase().contains(&opt.to_ascii_lowercase())) {
            out.extend(["-o".to_owned(), format!("{opt}={v}")]);
        }
    }
    out.extend(rest.iter().cloned());
    out
}

const LIFELINE_SH: &str = concat!(include_str!("warm_writes.sh"), r#"
_fab_nap() {  # sleep $1 s; a read that times out on a pipe nobody writes, so no process per nap where bash allows it
  # The braces keep 2>/dev/null to the open: on a bare exec it would silence this shell's stderr for good.
  if [ -z "${_FAB_NAPFD:-}" ]; then { exec {_FAB_NAPFD}<> <(:); } 2>/dev/null || _FAB_NAPFD=-; fi
  if [ "$_FAB_NAPFD" = - ]; then sleep "$1"; else read -r -t "$1" -u "$_FAB_NAPFD" _ 2>/dev/null; fi
  return 0
}
_fab_tree() {  # the pids of $@ that live, and of every process below them
  cat /proc/[0-9]*/stat 2>/dev/null | awk -v r="$*" '{pid=$1;sub(/.*\) /,"");ppid[pid]=$2;seen[pid]=1} END{n=split(r,a," ");for(i=1;i<=n;i++)if(a[i] in seen)want[a[i]]=1;ch=1;while(ch){ch=0;for(p in ppid)if((ppid[p] in want)&&!(p in want)){want[p]=1;ch=1}}for(p in want)print p}'
}
_fab_stop() {  # $1 attempt, $2 node.kill_grace_s: stop its scope and TERM its payload's process tree, then KILL that tree as
  # it stands after the grace, and whatever its scope still holds (a systemd that did not answer stops nothing)
  local _p= _k= _g=
  _fab_writes "$_LOG/$1" "$1"
  if [ -S "${XDG_RUNTIME_DIR:-}/systemd/private" ] && command -v systemctl >/dev/null 2>&1; then
    systemctl --user stop --no-block -- "fab-$1.scope" 2>/dev/null
  fi
  [ -r "$_LOG/$1.pid" ] && read -r _p < "$_LOG/$1.pid" 2>/dev/null
  case "$_p" in *[!0-9]*) _p=;; esac
  _k=$(_fab_tree $_p)
  [ -n "$_k" ] && kill -TERM $_k 2>/dev/null
  sleep "$2"
  _k="$_k $(_fab_tree ${_k:-$_p})"
  [ -n "${_k// /}" ] && kill -KILL $_k 2>/dev/null
  [ -r "$_LOG/$1.cgroup" ] && read -r _g < "$_LOG/$1.cgroup" 2>/dev/null
  case "$_g" in *..*) ;; /sys/fs/cgroup/*/"fab-$1.scope") [ -w "$_g/cgroup.kill" ] && printf '1\n' > "$_g/cgroup.kill" 2>/dev/null;; esac
  return 0
}
_fab_watch() {  # stdin: a lifeline. $1 attempt, $2 the adoption this session holds ("" for the run's own session),
  # $3 node.kill_grace_s, $4 node.lifeline_adopt_grace_s
  local _l _a _n=0
  while IFS= read -r _l; do :; done
  trap '' TERM
  while :; do
    _a=; [ -r "$_LOG/$1.adopt" ] && read -r _a < "$_LOG/$1.adopt" 2>/dev/null
    [ "$_a" = "$2" ] || return 0  # a restarted fabd adopted the attempt: its session watches it now
    [ -e "$_LOG/$1.exit" ] && return 0
    [ -e "$_LOG/$1.kill-intent" ] && break
    [ "$_n" -lt "$4" ] || break
    sleep 1; _n=$((_n + 1))
  done
  if [ ! -e "$_LOG/$1.kill-intent" ]; then
    # The payload ended by itself and the run is only finishing (artifacts, the target sweep): nothing is left to stop, and
    # a mark now would make the exit it is about to write read as a stop's.
    _a=; [ -r "$_LOG/$1.pid" ] && read -r _a < "$_LOG/$1.pid" 2>/dev/null
    case "$_a" in ''|*[!0-9]*) ;; *) [ -e "/proc/$_a" ] || return 0;; esac
    printf 'lost\n' > "$_LOG/$1.kill-intent" 2>/dev/null
  fi
  _fab_stop "$1" "$3"
}
_fab_stream() {  # $1 attempt, $2 its run's pid, $3 the adoption this session holds ("-": no check), $4 node.log_stream_poll_ms:
  # the node's log to stdout until the run ends; 1 when stdout is gone or another session adopted the attempt
  local _f _a _s _ms="$4"
  case "$_ms" in ''|*[!0-9]*|0) _ms=500;; esac
  _s="$((_ms / 1000)).$(printf '%03d' $((_ms % 1000)))"
  exec {_f}<"$_LOG/$1.log" || return 1
  while kill -0 "$2" 2>/dev/null && [ ! -e "$_LOG/$1.exit" ]; do
    cat <&"$_f" || { exec {_f}<&-; return 1; }
    if [ "$3" != - ]; then
      _a=; [ -r "$_LOG/$1.adopt" ] && read -r _a < "$_LOG/$1.adopt" 2>/dev/null
      [ "$_a" = "$3" ] || { exec {_f}<&-; return 1; }
    fi
    _fab_nap "$_s"
  done
  cat <&"$_f"; _a=$?
  exec {_f}<&-
  return "$_a"
}
"#);

/// A restarted fabd's re-adoption of a node attempt its last process ran (LIFELINE_SH). `probe` answers what the node
/// holds of it: ALIVE (its run still runs), EXIT <rc> <log|nolog> (it ended on its own; nolog: a run from before the
/// node log, whose output the hub already holds), or ENDED <why> (gone, or a stop ended it). `attach` takes an ALIVE
/// attempt over (a new .adopt, a lifeline watcher of its own) and streams its node log from the start, or streams an
/// exited one's, then reports `FABD-ADOPT <state>` on stderr.
const REMOTE_ADOPT_SH: &str = r#"
ATT="$1"; MODE="$2"; GRACE="$3"; AGRACE="$4"; POLL="$5"
case "$ATT" in ''|*[!A-Za-z0-9_.-]*|-*|*..*) exit 2;; esac
case "$GRACE" in ''|*[!0-9]*) GRACE=1;; esac
case "$AGRACE" in ''|*[!0-9]*) AGRACE=0;; esac
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"; export XDG_RUNTIME_DIR
_LOG="$HOME/fab/logs"; umask 077
_M=; [ -r "$_LOG/$ATT.mpid" ] && read -r _M < "$_LOG/$ATT.mpid" 2>/dev/null
_fab_alive() {  # the run REMOTE_RUN_SH started for this attempt still runs: its pid, its argv naming the attempt
  case "$_M" in ''|*[!0-9]*) return 1;; esac
  [ -r "/proc/$_M/cmdline" ] && tr '\0' '\n' 2>/dev/null < "/proc/$_M/cmdline" | grep -Fxq -- "$ATT"
}
_fab_state() {
  local _rc= _ki=
  [ -r "$_LOG/$ATT.kill-intent" ] && read -r _ki < "$_LOG/$ATT.kill-intent" 2>/dev/null
  if [ -e "$_LOG/$ATT.exit" ]; then
    read -r _rc < "$_LOG/$ATT.exit" 2>/dev/null
    case "$_rc" in ''|*[!0-9]*) echo "ENDED exit-unread"; return 0;; esac
    if [ -n "$_ki" ]; then echo "ENDED stopped-$_ki"
    elif [ -f "$_LOG/$ATT.log" ]; then echo "EXIT $_rc log"
    else echo "EXIT $_rc nolog"; fi
  elif [ -n "$_ki" ]; then echo "ENDED stopping-$_ki"
  elif _fab_alive; then echo ALIVE
  elif [ -z "$1" ]; then _fab_state again  # it may have written its exit and ended since the look for one above
  elif [ -r "$_LOG/$ATT.boot" ] && read -r _old < "$_LOG/$ATT.boot" && [ -n "$_old" ] &&
       read -r _now < /proc/sys/kernel/random/boot_id && [ -n "$_now" ] && [ "$_old" != "$_now" ]; then
    echo "ENDED rebooted $_now"
  else echo "ENDED gone"; fi
}
S=$(_fab_state "")
[ "$MODE" = attach ] || { printf '%s\n' "$S"; exit 0; }
case "$S" in ALIVE|"EXIT "*" log") ;; *) printf 'FABD-ADOPT %s\n' "$S" >&2; exit 0;; esac
GEN=-; WPID=
exec 3<&0 </dev/null
if [ "$S" = ALIVE ]; then
  GEN="$(date +%s).$$"
  printf '%s\n' "$GEN" > "$_LOG/$ATT.adopt"
  { _fab_watch "$ATT" "$GEN" "$GRACE" "$AGRACE"; } <&3 >/dev/null 2>&1 &
  WPID=$!
fi
exec 3<&-
printf 'FABD-ADOPT READY\n' >&2
if _fab_stream "$ATT" "$_M" "$GEN" "$POLL"; then
  [ -n "$WPID" ] && kill "$WPID" 2>/dev/null
  printf 'FABD-ADOPT %s\n' "$(_fab_state "")" >&2
else
  printf 'FABD-ADOPT ENDED superseded\n' >&2  # this session's watcher stays: it ends on its own lifeline
fi
exit 0
"#;

const DOOR_SH: &str = r#"
_fab_room_dir() {  # $1 the job's room: prints the directory fabd made for it, or fails
  # A room on the hot store is that directory. A room on the overflow volume is fabd's own link (SPILL_ROOM_SH) to
  # <work volume>/fab-spill/<attempt>: one link, to a directory (never a link) of fab's own, in a fab-spill directory
  # (never a link) of fab's own. Any other link names no room fabd made.
  local _t _p
  if [ ! -L "$1" ]; then [ -d "$1" ] || return 1; printf '%s\n' "$1"; return 0; fi
  _t=$(readlink -- "$1" 2>/dev/null) || return 1
  case "$_t" in */./*|*/../*|*//*) return 1;; /*/fab-spill/"${1##*/}") ;; *) return 1;; esac
  _p=${_t%/*}
  [ ! -L "$_t" ] && [ -d "$_t" ] && [ -O "$_t" ] && [ ! -L "$_p" ] && [ -d "$_p" ] && [ -O "$_p" ] || return 1
  printf '%s\n' "$_t"
}
_fab_said() {  # $1 the job's room, $2 the door's answer: replaces its resize.said, never written through a planted name
  local _d _t
  _d=$(_fab_room_dir "$1") || return 1
  _t="$_d/resize.said.tmp.$BASHPID.$RANDOM"
  ( set -C; printf '%s\n' "$2" > "$_t" ) 2>/dev/null || return 1
  mv -f -T -- "$_t" "$_d/resize.said" 2>/dev/null && return 0
  rm -f -- "$_t" 2>/dev/null; return 1
}
_fab_door() {  # $1 the job's room, $2 its FIFO, $3 the fd the run holds it on, $4 job.resize_min_interval_s, $5 bytes kept
  local LC_ALL=C _l= _p _x= _n _r _s=0 _rc _d
  local -a _w
  # The room is resolved once (_fab_room_dir); from then on the door stays open only while the room still names it.
  _d=$(_fab_room_dir "$1") || _d=
  while :; do
    if [ -z "$_d" ] || [ -L "$_d" ] || [ ! -d "$_d" ] || [ ! "$1" -ef "$_d" ]; then
      echo "fabd-node: \$FAB_RESIZE's directory is not the room fabd made; the job's resize door is closed"; return 0
    fi
    if [ -L "$2" ] || [ ! -p "$2" ] || [ ! "$2" -ef "/proc/$BASHPID/fd/$3" ]; then
      echo "fabd-node: \$FAB_RESIZE is no longer the FIFO fabd made; the job's resize door is closed"; return 0
    fi
    _p=
    IFS= read -r -t "$4" -n "$5" -u "$3" _p; _rc=$?
    [ "$_rc" -ne 0 ] && [ "$_rc" -le 128 ] && return 0  # the read end failed: no door left to read
    if [ "$_rc" -ne 0 ] || [ "${#_p}" -ge "$5" ]; then  # no end of line yet: "1" may be half of "16"
      [ -z "$_x" ] || continue
      _l=$_l$_p
      [ -n "$_l" ] || continue  # a quiet interval
      [ -z "$_p" ] || [ "${#_l}" -ge "$5" ] || continue  # its rest may come
      _x=1; _l="INVALID '${_l:0:40}' is not one whole line of less than $5 bytes"
      echo "fabd-node: the job's ask on \$FAB_RESIZE: $_l"; _fab_said "$_d" "$_l"
      _fab_nap "$4"; continue
    fi
    if [ -n "$_x" ]; then _x=; _l=; continue; fi  # the end of a line that was refused
    read -r -a _w <<< "$_l$_p"; _l=
    [ "${#_w[@]}" -gt 0 ] || continue
    _n=${_w[${#_w[@]}-1]}; _r=0
    [ "${#_w[@]}" -gt 1 ] && [ "${_w[${#_w[@]}-2]}" = release ] && _r=1
    case "$_n" in
      ''|*[!0-9]*|??????????*)
        _l="INVALID '${_n:0:40}' is not a whole number of cores"
        echo "fabd-node: the job asked \$FAB_RESIZE for ${_n:0:40} cores: $_l"
        _fab_said "$_d" "$_l";;
      *)
        _n=$((10#$_n)); _s=$((_s + 1))
        printf '%s %s %s\n' "$_s" "$_n" "$_r" > "$_LOG/$ATT.resize-ask.tmp" && mv -f -- "$_LOG/$ATT.resize-ask.tmp" "$_LOG/$ATT.resize-ask"
        if [ "$_r" = 1 ]; then _l="release $_n"; else _l=$_n; fi
        echo "fabd-node: the job asked \$FAB_RESIZE for $_l cores; fabd answers at its next look at this job";;
    esac
    _l=; _fab_nap "$4"
  done
}
"#;

/// The engine's answer to a door ask (`Executor::answer_door`, DOOR_SH): `$1` the attempt, `$2` the ask's seq, `$3` its
/// count, `$4` the answer line. The line goes to the job's log while it runs and to `$FAB_RESIZE.said`, and the seq to
/// `$_LOG/$ATT.resize-done`, so the observe probe stops reporting that ask.
const REMOTE_DOOR_ANSWER_SH: &str = r#"
ATT="$1"; SEQ="$2"; N="$3"; LINE="$4"; _LOG="$HOME/fab/logs"; umask 077
case "$ATT" in ''|*[!A-Za-z0-9_.-]*|-*|*..*) exit 2;; esac
case "$SEQ" in ''|*[!0-9]*) exit 2;; esac
LINE=${LINE//[$'\n\r']/ }
[ -e "$_LOG/$ATT.exit" ] || printf 'fabd-node: the job asked $FAB_RESIZE for %s cores: %s\n' "$N" "$LINE" >> "$_LOG/$ATT.log" 2>/dev/null
_fab_said "$R/hot/jobs/$ATT" "$LINE"
printf '%s\n' "$SEQ" > "$_LOG/$ATT.resize-done.tmp" && mv -f -- "$_LOG/$ATT.resize-done.tmp" "$_LOG/$ATT.resize-done"
"#;

const EXIT_COST_SH: &str = r#"
# A block device's kernel name ($1 major:minor): sets NM, "-" for none.
_fab_devname() {
  local T S
  NM=-
  while IFS== read -r T S; do [ "$T" != DEVNAME ] || NM=$S; done 2>/dev/null < "${FABD_SYS_ROOT:-/sys}/dev/block/$1/uevent"
  case "$NM" in ''|*[!A-Za-z0-9_-]*) NM=-;; esac
}
_fab_waits() {  # $1 a cgroup folder, what it says as it ends: "cpu io io_full memory memory_full drives", the first five stall
  # microseconds, drives "maj:min:name:rbytes:wbytes,..." of its io.stat; "-" for one unread; nothing when none reads
  local F K T S U O= D= V NM R W
  for F in cpu io memory; do
    S=-; U=-
    while read -r K _ _ _ T; do case "$K $T" in "some total="*) S=${T#total=};; "full total="*) U=${T#total=};; esac; done 2>/dev/null < "$1/$F.pressure"
    case $F in cpu) O=$S;; *) O="$O $S $U";; esac
  done
  while read -r K V; do
    R=-; W=-; N=-
    for T in $V; do case "$T" in rbytes=*) R=${T#*=};; wbytes=*) W=${T#*=};; esac; done
    _fab_devname "$K"
    [ "$R$W" = -- ] || D="$D${D:+,}$K:$NM:$R:$W"
  done 2>/dev/null < "$1/io.stat"
  [ "$O ${D:--}" = "- - - - - -" ] || printf '%s %s\n' "$O" "${D:--}"
}
_fab_cost() {
  local G= U= K V
  [ -r "$1" ] && read -r G < "$1" 2>/dev/null
  if [ -n "$G" ] && [ -r "$G/cpu.stat" ]; then
    # To its end, never a break: the cgroup can go between a read and bash's seek back to the line after it, and bash
    # then keeps the rest of the file for the next `read` of any file. Its errors are turned off before it is opened:
    # gone between the two, it is no reading, and nothing for the job's log.
    while read -r K V; do [ "$K" != usage_usec ] || U=$V; done 2>/dev/null < "$G/cpu.stat"
  fi
  # The scope's own last reading, taken INSIDE it before the unit went (.fab-launch, "$5" of its argv, passed as $4).
  # systemd removes an empty scope's cgroup as its last process exits, so `wait` returning can already be too late for the
  # read above; the launcher cannot be. Read only when the scope's own counter is not there, and after it: it counts what
  # this scope ran, the scope's own figure to the end. An empty $4 is no reading, never a path.
  if [ -z "$U" ] && [ -n "${4:-}" ] && [ -r "$4" ]; then
    read -r U 2>/dev/null < "$4"
  fi
  case "$U" in ''|*[!0-9]*) U=;; esac
  if [ -z "$U" ] && [ -n "$2" ]; then
    V=$(systemctl --user show -p CPUUsageNSec --value "$2.scope" 2>/dev/null)
    case "$V" in ''|*[!0-9]*|????????????????????*) ;; *) U=$((V / 1000));; esac
  fi
  [ -n "$U" ] && printf '%s\n' "$U" > "$3" 2>/dev/null
  # Its waits, the same way: the launcher's reading stands; a cgroup made by hand has no launcher and is still there.
  [ -s "${3%.cost}.waits" ] || [ -z "$G" ] || _fab_waits "$G" > "${3%.cost}.waits" 2>/dev/null
  return 0
}
"#;

/// node.link_slots: at most that many links run at once on the node, over every job it runs, while compiles run as wide as
/// each job's grant. FAB_LINK_SLOTS is the engine's word (JobEngine::link_slots): the slots, the longest wait in seconds, and
/// the poll in ms. `_fab_links` keeps one directory on the node, `$R/link-slots`: a file per slot, the line's head (`turn`)
/// and `bin/cc`, which goes first on the job's PATH. rustc links through the first `cc` on PATH unless told otherwise
/// (rustc_codegen_ssa back/link.rs linker_and_flavor), so that cc passes a compile straight to the next cc on PATH, and for
/// a link takes one slot's file lock and becomes that cc with the lock open: it ends with the linker however the linker
/// ends, in any pid or network namespace. One link at a time looks for a free slot, the rest wait behind it in the kernel.
/// node.link_slot_wait_max_s bounds a stall, never the line: the head links without a slot only when its looks over that
/// long, the last one past it, found none free, and the next head then waits as long again, so a stuck holder lets one link
/// past the slots per wait. A waiter's own take of a slot between two of the head's looks is not seen (the cc's comment).
///
/// PATH, not CARGO_TARGET_<triple>_LINKER: cargo hashes that linker into every unit's fingerprint (1.96
/// fingerprint/mod.rs, calculate_normal), so it would rebuild every warm target slot as it is turned on and again as it is
/// turned off, and sccache hashes every CARGO_* variable but a named few. Neither reads PATH.
///
/// The directory has one path for every job, and stays in a sandbox's view once made: a CMakeCache.txt in a warm slot keeps
/// the path of the cc it found. Everything here fails open: a node that cannot hold it, a stalled node's head of the line
/// and a recipe that names its own linker all link, unbounded; the log says so for the first two.
const LINK_SLOTS_SH: &str = r##"
_fab_links() {  # $1 the node root: makes its slots ready and puts their cc first on the job's PATH (_JPATH), or unsets FAB_LINK_SLOTS
  local d="$1/link-slots" n= w= p= i=0 t
  read -r n w p _ <<< "${FAB_LINK_SLOTS:-}"
  case "$n:$w:$p" in ::) return 0;; *[!0-9:]*|0:*|:*|*::*|*:) unset FAB_LINK_SLOTS; return 0;; esac
  ( PATH=$_JPATH; type -P cc ) >/dev/null || { unset FAB_LINK_SLOTS; return 0; }  # no cc here: nothing links through one
  t="$d/bin/.cc.$ATT"
  if mkdir -p -- "$d/bin" 2>/dev/null && { [ -r "$d/turn" ] || { : >> "$d/turn"; } 2>/dev/null; } &&
      while [ "$i" -lt "$n" ]; do [ -r "$d/slot.$i" ] || { : >> "$d/slot.$i"; } 2>/dev/null || break; i=$((i + 1)); done && [ "$i" = "$n" ] &&
      _fab_links_cc "$d" "$t"; then
    export FAB_LINK_SLOTS; _JPATH="$d/bin:$_JPATH"
    return 0
  fi
  rm -f -- "$t" 2>/dev/null
  unset FAB_LINK_SLOTS
  echo "fabd-node: link slots: $d cannot be made ready, so this job's links run without the node's limit (node.link_slots)"
}
_fab_links_cc() {  # $1 the directory, $2 a name of this run's own: $1/bin/cc reads as below, replaced whole when it differs
  local lock
  lock=$(type -P "$_GH_LOCK") || return 1
  [ -r "$1/bin/cc" ] && _fab_links_text "$lock" | cmp -s - "$1/bin/cc" && [ -x "$1/bin/cc" ] && return 0
  { _fab_links_text "$lock" > "$2"; } 2>/dev/null && chmod 755 -- "$2" && mv -f -T -- "$2" "$1/bin/cc" 2>/dev/null
}
_fab_links_text() {
  printf '#!%s\nLOCK=%q\n' "$BASH" "$1"
  cat <<'_FAB_CC_EOF'
# fab's cc (node.link_slots): the next cc on PATH, behind one of the node's link slots when the call links.
# The next is past this one, and past the one it last became: a cc that looks on PATH for the next itself (ccache under
# the name cc) comes back here, and would be handed to itself for ever.
d=${0%/*}/..; real=; seen=; was=${FAB_LINK_CC:-}
set -f; IFS=:
for p in $PATH; do
  c=${p:-.}/cc
  [ -f "$c" ] && [ -x "$c" ] || continue
  if [ "$c" -ef "$0" ]; then [ -n "$seen" ] || real=; seen=1
  elif [ "$c" = "$was" ]; then real=; was=
  else real=${real:-$c}; fi
done
unset IFS; set +f
export FAB_LINK_CC=$real
[ -n "$real" ] || { echo "cc: command not found (fab's link slot cc found no other on PATH)" >&2; exit 127; }
# A link names its output and stops at no earlier step; a long rustc link names everything in one @file.
link=; out=; was=
for a in "$@"; do
  [ "$was" != -o ] || out=$a
  was=$a
  case "$a" in
    -c|-S|-E|-M|-MM|-fsyntax-only|'-###') link=; break;;
    -o*|@*) link=1;;
  esac
done
v=${FAB_LINK_SLOTS:-}; n=${v%% *}; v=${v#* }; w=${v%% *}; ms=${v##* }
case "$n:$w:$ms" in *[!0-9:]*|:*|*::*|*:) link=;; esac
# A cc that calls cc again already holds its slot.
[ -n "$link" ] && [ -z "${FAB_LINK_HELD:-}" ] || exec "$real" "$@"
export FAB_LINK_HELD=1
[ "$w" -gt 0 ] || w=1
us() { U=${EPOCHREALTIME/[!0-9]/}; }
us; t0=$U; end=; got=; turn=; slot=; q=
left() {
  us; [ "$U" -lt "$end" ] || return 1
  local remaining=$(((end - U + 999) / 1000))
  if [ -n "${1:-}" ] && [ "$1" -lt "$remaining" ]; then remaining=$1; fi
  printf -v L '%d.%03d' $((remaining / 1000)) $((remaining % 1000))
}
take() {  # one look at every slot: 0 holding one
  local i=0
  while [ "$i" -lt "$n" ]; do
    if [ -r "$d/slot.$i" ] && exec {slot}<"$d/slot.$i"; then
      "$LOCK" -xn "$slot" && return 0
      exec {slot}<&-
    fi
    i=$((i + 1))
  done
  return 1
}
[ -n "${FAB_JOB_SCRATCH:-}" ] && { exec {q}>>"$FAB_JOB_SCRATCH/link-queue" && "$LOCK" -s "$q"; } 2>/dev/null
if [ -r "$d/turn" ] && exec {turn}<"$d/turn"; then
  if "$LOCK" -xn "$turn" || until "$LOCK" -E 75 -x -w "$w" "$turn"; do [ "$?" = 75 ] || break; take && { got=1; break; }; done; [ -z "$got" ]; then
    us; end=$((U + w * 1000000))
    while :; do
      take && { got=1; break; }
      left "$ms" || { take && got=1; break; }  # one last look: a head off the CPU past its deadline saw an old line
      sleep "$L"
    done
  fi
fi
[ -n "$turn" ] && exec {turn}<&-
[ -n "$q" ] && { exec {q}>&-; } 2>/dev/null
us
[ -n "${FAB_JOB_SCRATCH:-}" ] && { case "$out" in ''|/*) ;; *) out=$PWD/$out;; esac; printf '%s %s %s %s\n' "$((U - t0))" "${got:-0}" "${EPOCHREALTIME/,/.}" "$out" >> "$FAB_JOB_SCRATCH/link-waits"; } 2>/dev/null
exec "$real" "$@"
_FAB_CC_EOF
}
_fab_links_said() {  # the job's one line on its links: what they waited, and any that ran without a slot
  local f="$SCRATCH/link-waits" n w
  [ -n "${FAB_LINK_SLOTS:-}" ] && [ -f "$f" ] && [ ! -L "$f" ] || return 0
  read -r n w _ <<< "$FAB_LINK_SLOTS"
  _fab_read "$f" "$SCRATCH" | awk -v s="$n" -v w="$w" 'function links(c) { return c (c == 1 ? " link" : " links") }
    { n++; t += $1; if ($1 > m) m = $1; if ($2 != 1) o++ }
    END { if (!n) exit
      printf "fabd-node: link slots: %s waited %.1f s in total for this node'\''s %d slot%s (node.link_slots), the longest %.1f s", links(n), t / 1e6, s, s == 1 ? "" : "s", m / 1e6
      if (o) printf "; %s ran without a slot (node.link_slot_wait_max_s %d)", links(o), w
      print "" }'
}
"##;

/// `_fab_room_rm`: removes $SCRATCH, the room of attempt $ATT, for its run (REMOTE_RUN_SH), for a launch that never
/// reached one (DROP_UNSTARTED_ROOM_SH), and for a cancelled attempt whose monitor is gone (REMOTE_CANCEL_SH).
/// Respects `.fab-keep` (inside the room or `logs/$ATT.keep`).
macro_rules! room_rm_sh {
    () => {
r#"
# The room goes when the run ends. One placement put on the overflow volume is a link (SPILL_ROOM_SH): its directory
# there goes with it, and nothing else a link names.
_fab_room_rm() {
  local D=$SCRATCH P="${_LOG:-$HOME/fab/logs}/$ATT.quota-pending"
  if [ -e "$P" ] || [ -L "$P" ]; then return 0; fi
  if [ -e "${_LOG:-$HOME/fab/logs}/$ATT.keep" ] || [ -L "${_LOG:-$HOME/fab/logs}/$ATT.keep" ]; then return 0; fi
  if [ -L "$SCRATCH" ]; then
    D=$(readlink -- "$SCRATCH")
    case "$D" in /*/fab-spill/"$ATT") ;; *) rm -f -- "$SCRATCH" 2>/dev/null; return 0;; esac
    if [ -e "$D/.fab-keep" ] || [ -L "$D/.fab-keep" ]; then return 0; fi
    rm -f -- "$SCRATCH" 2>/dev/null
  else
    if [ -e "$D/.fab-keep" ] || [ -L "$D/.fab-keep" ]; then return 0; fi
  fi
  [ -d "$D" ] && [ ! -L "$D" ] || return 0
  find "$D" -type d -exec chmod u+rwx -- {} + 2>/dev/null || true
  rm -rf -- "$D" 2>/dev/null || true
}
"#
    };
}
const ROOM_RM_SH: &str = room_rm_sh!();

/// The env pair that hands the node's scripts `node.spare_checkouts_max`: the engine's alone, dropped from a submitter's env.
pub const SPARE_CHECKOUTS_ENV: &str = "FAB_SPARE_CHECKOUTS";
/// `_fab_spare_checkout`: the checkout of a run that ended stays on the node as the next one of its repo starts
/// from it (CHECKOUT_WT_SH). A checkout is a third of a gigabyte that one job reads; written anew for each, it was
/// a seventh of all bytes a build drive took. At `$_SPARES` of them on the node the oldest goes, and all go where
/// the drive is at its floor. Never one a process may still write in, or one on the overflow volume. A room of 2
/// GiB or more holds what the job added (its own target, node_modules): that goes first, and the tree stays if it
/// is under 2 GiB then. Theirs stays only where no container mounts its room, and any tree only where every name in
/// it is the login's.
const SPARE_CHECKOUT_SH: &str = r#"
_fab_tracked_only() {  # the checkout holds only names its commit holds, and is under 2 GiB; its git is a new one, so nothing the job set in the old is read
  local b; g() { env -i PATH="$PATH" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$WDIR" "$@"; }
  [ -n "$SHA" ] && rm -rf -- "$WDIR/.git" && g init -q --template= && printf '%s/objects\n' "$_NR/hot/mirrors/$RKEY.git" > "$WDIR/.git/objects/info/alternates" &&
    g read-tree "$SHA" && g clean -ffdxq || return 1
  b=$(_ct_bytes "$WDIR"); [ "$b" != - ] && [ "$b" -lt 2147483648 ]
}
_fab_unheld() {  # no container on this node mounts the room; containers that cannot be asked count as one that does
  local room ids src i
  room=$(readlink -m -- "$SCRATCH") || return 1
  for i in 1 2; do  # one that ends between the two asks fails the second
    ids=$(timeout 10 docker ps -q --no-trunc 2>/dev/null) || return 1
    [ -n "$ids" ] || return 0
    src=$(timeout 10 docker inspect -f '{{range .Mounts}}{{println .Source}}{{end}}' $ids 2>/dev/null) || continue
    src=$(set -o pipefail; printf '%s\n' "$src" | sed '/^$/d' | xargs -r -d '\n' readlink -m --) || return 1  # unread is held
    case $'\n'"$src"$'\n' in *$'\n'"$room"$'\n'*|*$'\n'"$room"/*) return 1;; esac
    return 0
  done
  return 1
}
_fab_all_ours() {  # every name in the tree is this login's, once what another user wrote there and can be removed is gone
  local u left wd; u=$(id -u) && wd=$(readlink -m -- "$WDIR") || return 1
  grep -qsF " $wd/" "${FAB_PROC_ROOT:-/proc}/self/mountinfo"; [ "$?" = 1 ] || return 1  # 1 alone is no mount; 2 is a table unread
  find "$WDIR" -xdev -depth ! -user "$u" -delete 2>/dev/null
  left=$(find "$WDIR" -xdev ! -user "$u" -print -quit 2>/dev/null) && [ -z "$left" ]
}
_fab_spare_checkout() {
  local D="$_NR/hot/spare-checkouts" a n i=0 cg="${_MG:-}" pr="${FAB_PROC_ROOT:-/proc}" left=$((${_CT_SETTLE_S:-0} * 5))
  case "$_SPARES:${_ROOM_B:--}" in 0:*|:*|*[!0-9:]*) return 0;; esac
  [ -n "$RKEY" ] && [ "$WDIR" = "$SCRATCH/wt" ] && [ ! -L "$SCRATCH" ] && [ -d "$WDIR" ] && [ ! -L "$WDIR" ] && [ ! -L "$D" ] || return 0
  if [ -n "$UNIT" ]; then
    [ -n "$CG" ] || CG=$(systemctl --user show -p ControlGroup --value "$UNIT.scope" 2>/dev/null || true)
    case "$CG" in *..*) ;; /*) cg="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}$CG";; esac
    [ -n "$cg" ] || return 0
    if [ -e "$cg" ]; then
      grep -qsx 'populated 0' "$cg/cgroup.events" || return 0
    else
      [ "$(systemctl --user show -p ActiveState --value "$UNIT.scope" 2>/dev/null)" = inactive ] || return 0
    fi
  else
    # No user manager, so no scope to ask. A sandboxed job's processes saw its room through the sandbox's own mounts alone:
    # while one is left, a mount table on the node names this room.
    [ -n "$_BOXED" ] && [ -r "$pr/self/mountinfo" ] || return 0
    while [ -n "$(grep -lsF -- "/hot/jobs/$ATT" "$pr"/[0-9]*/mountinfo)" ]; do
      [ "$left" -gt 0 ] || return 0
      left=$((left - 1)); sleep 0.2
    done
  fi
  n=$_SPARES; a=$(df -Pk -- "$SCRATCH" 2>/dev/null | awk 'NR == 2 {print $4}'); case "$a" in ''|*[!0-9]*) return 0;; esac
  [ "$a" -gt $((${_FAB_MIN_FREE_GB:-0} * 1048576)) ] || n=0
  while IFS= read -r a; do i=$((i + 1)); mv -T -- "$a" "$SCRATCH/spare.$i" 2>/dev/null; done < <(ls -1dt -- "$D"/*/* 2>/dev/null | tail -n "+$((n > 0 ? n : 1))")
  [ "$n" -gt 0 ] && { [ -z "${_DOCKER:-}" ] || _fab_unheld; } && _fab_all_ours && { [ "$_ROOM_B" -lt 2147483648 ] || _fab_tracked_only 2>/dev/null; } && mkdir -p -m 700 -- "$D/$RKEY" && rm -rf -- "$WDIR/.git" && printf '%s\n' "$SHA" > "$WDIR/.git" && touch -- "$WDIR" && mv -T -- "$WDIR" "$D/$RKEY/$ATT" 2>/dev/null
  return 0
}
"#;

/// The room of an attempt (`$1`) whose launch ended before its run started: the checkout, the input and the room on the
/// overflow volume shipped for it. A run removes its own room, so one whose run started is left alone.
const DROP_UNSTARTED_ROOM_SH: &str = r#"
ATT="$1"; SCRATCH="$R/hot/jobs/$ATT"
[ -e "$HOME/fab/logs/$ATT.mpid" ] && exit 0
_fab_room_rm
"#;

/// The attempt's run script.
pub(crate) const REMOTE_RUN_SH: &str = concat!(crate::no_sync::slot_torn_sh!(), r#"
_fab_scratch_cap() {  # _FSCAP: the 1024-byte blocks (ulimit -f's unit) this job's files may each reach — the room left
  _FSCAP=; _FSCAPWHY=; local k=$(( ${_FAB_MIN_FREE_GB:-0} * 1048576 )) ask=$(( ${_FAB_SCRATCH_ASK_GB:-0} * 1048576 )) f room
  f=$(df -Pk -- "$SCRATCH" 2>/dev/null | awk 'NR == 2 {print $4}')
  case "$f" in ''|*[!0-9]*) return 0;; esac
  room=$(( f - k ))
  _FSCAP=$(( room > 33554432 ? room : 33554432 ))
  _FSCAPWHY='the room left on this box'
  [ "$room" -gt 33554432 ] || _FSCAPWHY='the 32 GB floor, not the room left on this box'
  if [ "$ask" -gt "$_FSCAP" ]; then _FSCAP=$ask; _FSCAPWHY='what this job asked for with --scratch-gb'; fi
  return 0
}
_fab_run() {
_NR="$R"; _LOG="$HOME/fab/logs"; _OUT="$HOME/fab/out"
umask 077
_L=$(getent passwd "$(id -u)" 2>/dev/null | cut -d: -f6)
[ -n "$_L" ] || _L="${FABD_LOGIN_HOME:-}"
unset FABD_LOGIN_HOME
exec 3<&0 </dev/null
ATT="$1"; JID="$2"; CORES="$3"; SLICE="$4"; WDIR="$5"; PROPS="$6"; GRACE="$7"; ISO="$8"; GATE="$9"; RESV="${10}"; CT="${11}"; INSHA="${12}"; RKEY="${13}"; ISO_HOME="${14}"; SHA="${15}"; SHARD_T="${16}"; ART_CAP="${17}"; AGRACE="${18}"; RGAP="${20}"; RMAX="${21}"; ART_ERR_EXIT="${22}"; shift 22
_RUN=
if [ -d /dev/shm ] && [ -w /dev/shm ]; then
  _RUN="/dev/shm/fab-run-$(id -u)/$ATT.$$"
  mkdir -p -m 700 -- "$_RUN" 2>/dev/null || _RUN=
fi
[ -n "$_RUN" ] || _RUN="$_LOG"
_fab_pack_exit() {  # $1 exit code: atomically write .meta (meta-v1 records) then plain 1-line .exit
  local _rc="$1" _d="${_RUN:-$_LOG}" _l _k
  {
    printf 'meta-v1\n'
    for _k in boot target tmpuse boxio boxcpu; do
      if [ -r "$_LOG/$ATT.$_k" ] && IFS= read -r _l < "$_LOG/$ATT.$_k" 2>/dev/null && [ -n "$_l" ]; then
        printf '%s %s\n' "$_k" "$_l"
      elif [ "$_d" != "$_LOG" ] && [ -r "$_d/$ATT.$_k" ] && IFS= read -r _l < "$_d/$ATT.$_k" 2>/dev/null && [ -n "$_l" ]; then
        printf '%s %s\n' "$_k" "$_l"
      fi
    done
    for _k in cost waits resources kinds slot cargo oomkill view pidsmax targetramfull quota; do
      if [ -r "$_d/$ATT.$_k" ] && IFS= read -r _l < "$_d/$ATT.$_k" 2>/dev/null && [ -n "$_l" ]; then
        printf '%s %s\n' "$_k" "$_l"
      fi
    done
    # checkwrote stands only in $_LOG: CHECKOUT_WT_SH wrote it before the run, in its own ssh command, before $_RUN exists.
    if [ -r "$_LOG/$ATT.checkwrote" ] && IFS= read -r _l < "$_LOG/$ATT.checkwrote" 2>/dev/null && [ -n "$_l" ]; then
      printf 'checkwrote %s\n' "$_l"
    fi
    # foldwrote stands only in $_LOG: _cb_next wrote it when this filler's layer was laid into the project's next
    # shared folder, before this call (its own line in _fab_run).
    if [ -r "$_LOG/$ATT.foldwrote" ] && IFS= read -r _l < "$_LOG/$ATT.foldwrote" 2>/dev/null && [ -n "$_l" ]; then
      printf 'foldwrote %s\n' "$_l"
    fi
    [ ! -e "$_d/$ATT.incremental" ] || printf 'incremental 1\n'
    [ -z "${_HOT:-}" ] || printf 'hotdisk %s\n' "$_HOT"
    if [ -r "$_d/$ATT.hops" ]; then
      while IFS= read -r _l; do
        [ -z "$_l" ] || printf 'hops %s\n' "$_l"
      done < "$_d/$ATT.hops" 2>/dev/null
    fi
  } > "$_LOG/$ATT.meta.tmp" && mv -f -- "$_LOG/$ATT.meta.tmp" "$_LOG/$ATT.meta"
  printf '%s\n' "$_rc" > "$_LOG/$ATT.exit.tmp" && mv -f -- "$_LOG/$ATT.exit.tmp" "$_LOG/$ATT.exit"
}
_fab_clean_run() {  # drop ephemeral staging and, once .exit exists, live-only/packed sidecars (never .quota-pending)
  if [ -n "${_RUN:-}" ] && [ "$_RUN" != "$_LOG" ]; then rm -rf -- "$_RUN" 2>/dev/null || true; fi
  [ -e "$_LOG/$ATT.exit" ] || return 0
  rm -f -- \
    "$_LOG/$ATT.boot" "$_LOG/$ATT.mpid" "$_LOG/$ATT.pid" "$_LOG/$ATT.cgroup" \
    "$_LOG/$ATT.grant" "$_LOG/$ATT.target" "$_LOG/$ATT.warm" "$_LOG/$ATT.lease" \
    "$_LOG/$ATT.written" "$_LOG/$ATT.tmpuse" "$_LOG/$ATT.boxio" "$_LOG/$ATT.boxcpu" "$_LOG/$ATT.gate" "$_LOG/$ATT.booked" \
    "$_LOG/$ATT.adopt" "$_LOG/$ATT.wait" "$_LOG/$ATT.resize-ask" "$_LOG/$ATT.resize-done" \
    "$_LOG/$ATT.writes" "$_LOG/$ATT.unstarted" "$_LOG/$ATT.stamps" "$_LOG/$ATT.stamps".* \
    "$_LOG/$ATT.cgstat" "$_LOG/$ATT.memjob" "$_LOG/$ATT.boxpeak" "$_LOG/$ATT.pids" \
    "$_LOG/$ATT.cost" "$_LOG/$ATT.waits" "$_LOG/$ATT.resources" "$_LOG/$ATT.kinds" \
    "$_LOG/$ATT.hops" "$_LOG/$ATT.hotdisk" "$_LOG/$ATT.slot" "$_LOG/$ATT.incremental" \
    "$_LOG/$ATT.cargo" "$_LOG/$ATT.oomkill" "$_LOG/$ATT.view" "$_LOG/$ATT.pidsmax" \
    "$_LOG/$ATT.targetramfull" "$_LOG/$ATT.quota" "$_LOG/$ATT.checkwrote" "$_LOG/$ATT.foldwrote" 2>/dev/null || true
}
trap '_fab_clean_run' EXIT
case "$AGRACE" in ''|*[!0-9]*) AGRACE=0;; esac
# When this job began: an artifact this job writes is newer than it, a warm slot's older file of the same name is not.
_JB=$(( ${EPOCHSECONDS:-$(date +%s 2>/dev/null || echo 0)} ))
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"; export XDG_RUNTIME_DIR
SCRATCH="$_NR/hot/jobs/$ATT"; DURABLE="$_NR/cold/jobs/$ATT"
mkdir -p -m 755 "$_NR/cold/jobs" 2>/dev/null || true
mkdir -p "$SCRATCH" "$SCRATCH/tmp" "$DURABLE" "$_NR/claims/$ATT" 2>/dev/null || true
chmod 700 -- "$SCRATCH" "$SCRATCH/tmp" "$DURABLE" 2>/dev/null || true
# A job is held to its own scratch: its files may each reach only the most of the room left on this node's build disk
# above the placement floor, the 32 GiB least, and the GB this job asked for, so one job that fills it cannot fill the
# node's shared store. _FSCAPWHY names which of those held it, for the note _fab_file_too_large_end writes.
_fab_scratch_cap
if [ -n "$_L" ]; then
  for _HD in .local/bin .elan/bin .cargo/bin; do
    case ":${PATH:-}:" in *":$_L/$_HD:"*) ;; *) PATH="$_L/$_HD${PATH:+:$PATH}" ;; esac
  done
fi
for _SD in /usr/local/sbin /usr/local/bin /usr/sbin /usr/bin /sbin /bin /snap/bin; do
  case ":${PATH:-}:" in *":$_SD:"*) ;; *) PATH="${PATH:+$PATH:}$_SD" ;; esac
done
export PATH
# The short TMPDIR: /tmp/fabd-<uid>/t-<10 hex of sha256($SCRATCH)>, at most 32 bytes so a unix socket under it
# fits SUN_LEN 107. It is a symlink to the job's own $SCRATCH/tmp on the hot store, so its temp files are counted
# in its scratch and never land on the node's shared /tmp (a tmpfs on some nodes, with a per-uid quota every job
# of the login shares); a sandbox with a RAM tmpfs (FAB_JOB_TMPFS_MB) mounts that on the short name instead. Its
# name is a hash of the run's whole identity on this node (its node root and its WHOLE attempt id: two fabd roots
# on one login share /tmp/fabd-<uid>), never a prefix of the id, and the sibling t-<hash>.owner names the run that
# made it ("<attempt> <pid>"). A tree is removed only by the run its owner file names, and a tree whose owner
# still runs is never replaced: this run refuses (125) instead.
_UID=$(id -u); _TP="/tmp/fabd-$_UID"; _TL=; _TO=; _TME="$ATT $BASHPID"
_TK=$(printf '%s' "$SCRATCH" | sha256sum 2>/dev/null); _TK=${_TK:0:10}
case "$_TK" in *[!0-9a-f]*|'') _TK=;; esac; [ ${#_TK} -eq 10 ] || _TK=
_fab_tl_live() {  # an owner line "<attempt> <pid>" other than this run's, whose process still runs
  local _p=${1##* }
  case "$_p" in ''|*[!0-9]*) return 1;; esac
  [ "$1" != "$_TME" ] && { kill -0 "$_p" 2>/dev/null || [ -e "/proc/$_p" ]; }
}
_fab_tl_drop() {  # remove the short TMPDIR link only when its owner file names this run; anything else is not ours to remove
  local _h=
  [ -n "$_TL" ] || return 0
  [ -r "$_TO" ] && read -r _h < "$_TO" 2>/dev/null
  [ "$_h" = "$_TME" ] || return 0
  [ -L "$_TL" ] && rm -f -- "$_TL" 2>/dev/null
  rm -f -- "$_TO" 2>/dev/null || true
}
mkdir -p -m 700 "$_TP" 2>/dev/null || true
if [ -n "$_TK" ] && [ -d "$_TP" ] && [ ! -L "$_TP" ]; then
  _TU=$(stat -c '%u' -- "$_TP" 2>/dev/null || true)
  _TM=$(stat -c '%a' -- "$_TP" 2>/dev/null || true)
  case "$_TM" in ''|*[!0-7]*) _TM=;; esac
  if [ "$_TU" = "$_UID" ] && [ -n "$_TM" ] && [ $(( 8#$_TM & 8#077 )) -eq 0 ]; then
    _TL="$_TP/t-$_TK"; _TO="$_TL.owner"; _TLK=
    # The look, judge and take below are one claim only under this lock: unheld, no name is taken and TMPDIR stays under
    # $SCRATCH. (braces: on a bare exec 2>/dev/null would last)
    { exec {_TLK}>>"$_TP/.claim.lock"; } 2>/dev/null && "$_GH_LOCK" -w 30 "$_TLK" 2>/dev/null \
      || { echo "fabd-node: NOTE: the short TMPDIR claim lock could not be held; TMPDIR stays under the job's scratch"; _TL=; }
    _TH=; [ -r "$_TO" ] && read -r _TH < "$_TO" 2>/dev/null
    if { [ -e "$_TL" ] || [ -L "$_TL" ]; } && _fab_tl_live "$_TH"; then
      [ -n "$_TLK" ] && exec {_TLK}>&-
      echo "fabd-node: refused: the short TMPDIR $_TL is held by attempt ${_TH% *} (pid ${_TH##* }), which still runs; nothing ran"
      _fab_pack_exit 125
      _fab_room_rm; rm -rf -- "$DURABLE" 2>/dev/null
      rmdir "$_NR/claims/$ATT" 2>/dev/null; exit 125
    fi
    # Gone, or left by a run that no longer runs (its owner names a dead pid, or no owner at all): stale, replaced. A real
    # directory there is an older runner's tree on /tmp itself.
    if [ -d "$_TL" ] && [ ! -L "$_TL" ]; then find "$_TL" -type d -exec chmod u+rwx -- {} + 2>/dev/null || true; fi
    rm -rf -- "$_TL" 2>/dev/null || true
    if [ -d "$SCRATCH/tmp" ] && [ ! -L "$SCRATCH/tmp" ] && ln -s -- "$SCRATCH/tmp" "$_TL" 2>/dev/null \
      && printf '%s\n' "$_TME" > "$_TO" 2>/dev/null; then
      [ -n "$_TLK" ] && exec {_TLK}>&-
    else
      [ -n "$_TLK" ] && exec {_TLK}>&-
      [ -L "$_TL" ] && rm -f -- "$_TL" 2>/dev/null
      _TL=
    fi
  fi
fi
export LANG="${LANG:-C.UTF-8}" TMPDIR="${_TL:-$SCRATCH/tmp}"
unset FAB_JOB_TMPFS_MB FAB_JOB_TMP_ON_DISK FAB_CACHE_RAM
_UN=$(id -un 2>/dev/null || true); [ -n "$_UN" ] && export USER="${USER:-$_UN}" LOGNAME="${LOGNAME:-$_UN}"
_NFH=$(ulimit -Hn 2>/dev/null || true); _NFS=$(ulimit -Sn 2>/dev/null || true)
case "$_NFS" in ''|*[!0-9]*) ;; *)
  if [ "$_NFS" -lt 65536 ]; then
    case "$_NFH" in unlimited) ulimit -Sn 65536 2>/dev/null || true;; ''|*[!0-9]*) ;; *)
      _NFT=65536; [ "$_NFH" -lt "$_NFT" ] && _NFT=$_NFH
      [ "$_NFT" -gt "$_NFS" ] && ulimit -Sn "$_NFT" 2>/dev/null || true;;
    esac
  fi;;
esac
export COREPACK_ENABLE_DOWNLOAD_PROMPT="0" PYTHONDONTWRITEBYTECODE="1" CARGO_INCREMENTAL="0"
[ -n "${FONTCONFIG_FILE+set}" ] || [ ! -r /opt/fab/fonts/fonts.conf ] || export FONTCONFIG_FILE=/opt/fab/fonts/fonts.conf
[ -n "$_L" ] && export RUSTUP_HOME="${RUSTUP_HOME:-$_L/.rustup}"
if [ -n "$RKEY" ]; then
  export CARGO_HOME="$_NR/hot/cargo/$RKEY" npm_config_store_dir="$_NR/hot/pnpm-store/$RKEY" pnpm_config_store_dir="$_NR/hot/pnpm-store/$RKEY" FAB_CACHE_HOME="$_NR/hot/cache/$RKEY"
else
  export CARGO_HOME="$SCRATCH/cargo" npm_config_store_dir="$SCRATCH/pnpm-store" pnpm_config_store_dir="$SCRATCH/pnpm-store" FAB_CACHE_HOME="$SCRATCH/cache"
fi
export FAB_JOBS="$CORES" FAB_THREADS="$CORES" FAB_TEST_SHARD_TIMEOUT_S="${SHARD_T:-60}"
export CARGO_BUILD_JOBS="$CORES" RUST_TEST_THREADS="$CORES" NEXTEST_TEST_THREADS="$CORES"
export PYTHON_CPU_COUNT="$CORES" GOMAXPROCS="$CORES" OMP_NUM_THREADS="$CORES" RAYON_NUM_THREADS="$CORES"
export MAKEFLAGS="-j$CORES" CMAKE_BUILD_PARALLEL_LEVEL="$CORES"
cat > "$SCRATCH/fab-node-cpus.cjs" <<'_FAB_NODE_EOF'
"use strict";
try {
  const n = Number.parseInt(process.env.FAB_THREADS || "", 10);
  if (n > 0) {
    const os = require("node:os");
    const cpus = os.cpus;
    os.availableParallelism = () => n;
    os.cpus = () => cpus().slice(0, n);
    require("node:module").syncBuiltinESMExports();
    if (typeof navigator === "object" && navigator !== null) {
      Object.defineProperty(navigator, "hardwareConcurrency", {value: n, configurable: true});
    }
  }
} catch (_) {}
_FAB_NODE_EOF
export NODE_OPTIONS="--require \"${SCRATCH//\"/\\\"}/fab-node-cpus.cjs\""
if [ "$ISO_HOME" = 1 ]; then
  mkdir -p "$SCRATCH/home" 2>/dev/null || true
  chmod 700 -- "$SCRATCH/home" 2>/dev/null || true
  export HOME="$SCRATCH/home" FAB_HOME_PROFILE="isolated-v1"
  export XDG_CONFIG_HOME="$HOME/.config" XDG_CACHE_HOME="$HOME/.cache" XDG_DATA_HOME="$HOME/.local/share" XDG_STATE_HOME="$HOME/.local/state"
  # Playwright has no download for an Ubuntu newer than its own list ("does not support chromium on ubuntu26.04-x64"), so a
  # job's own `playwright install` ends there; its 24.04 build runs on it. A job that names a platform keeps its own.
  [ -n "${PLAYWRIGHT_HOST_PLATFORM_OVERRIDE:-}" ] || [ "$(uname -m)" != x86_64 ] ||
    case "$(. /etc/os-release 2>/dev/null; echo "${ID:-}:${VERSION_ID:-}")" in ubuntu:2[6-9].*|ubuntu:[3-9]?.*) export PLAYWRIGHT_HOST_PLATFORM_OVERRIDE=ubuntu24.04-x64;; esac
  if [ -z "${PLAYWRIGHT_BROWSERS_PATH:-}" ]; then
    _BDIR="${_BROWSERS_DIR-.cache/ms-playwright}"
    if [ -n "$_BDIR" ]; then
      case "$_BDIR" in /*) _BP="$_BDIR";; *) _BP="${_L:+$_L/${_BDIR#/}}";; esac
      if [ -n "$_BP" ] && [ -d "$_BP" ]; then
        export PLAYWRIGHT_BROWSERS_PATH="$_BP"
        _PW_KEEP="$_NR/hot/ms-playwright"
        if mkdir -p -- "$_PW_KEEP" 2>/dev/null && chmod 1777 -- "$_PW_KEEP" 2>/dev/null; then
          _PW_H=
          for _PW_B in "$_BP"/*; do
            [ -e "$_PW_B" ] || continue
            ln -sfn -- "$_PW_B" "$_PW_KEEP/" 2>/dev/null || true
            case "${_PW_B##*/}" in chromium_headless_shell-*) _PW_H="$_PW_H ${_PW_B##*/}";; esac
          done
          echo "fabd-node: playwright browsers at $_BP, this node holds:${_PW_H:- no headless shell}. Tests find them with nothing installed and PLAYWRIGHT_BROWSERS_PATH unset. Another build: fab run --require browser=chromium_headless_shell-N. An install of your own goes to PLAYWRIGHT_BROWSERS_PATH=\$(mktemp -d); a sandboxed job does not see $_PW_KEEP"
        fi
      elif [ -n "$_BP" ]; then
        echo "fabd-node: this node holds no Playwright browser: a job that needs one asks for it, fab run --require browser=chromium_headless_shell-N"
      fi
    fi
    unset _PW_B _PW_H
  fi
  # Elan reads its toolchains under HOME, so the job's home links the login's Lean releases by name: with none there each
  # job downloaded its own. Links, not ELAN_HOME: a version the login lacks still installs into the job's home.
  for _LT in ${_L:+"$_L"/.elan/toolchains/leanprover--lean4---*}; do
    [ -d "$_LT" ] || continue
    mkdir -p "$HOME/.elan/toolchains" && ln -s -- "$_LT" "$HOME/.elan/toolchains/" 2>/dev/null || true
  done
  unset _LT
else
  unset FAB_HOME_PROFILE
  export HOME="$_NR/home"
fi
unset CARGO_TARGET_DIR FAB_COMPILE_CACHE FAB_LINK_SLOTS FAB_LINK_HELD FAB_LINK_CC FAB_RUSTC_RAM_GB FAB_TARGET_RAM FAB_BASE FAB_PNPM_TMP FAB_INCREMENTAL FAB_JOB_VIEW FAB_JOB_VIEW_RECORD FAB_SPARE_CHECKOUTS RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER SCCACHE_DIR SCCACHE_CACHE_SIZE SCCACHE_SERVER_UDS SCCACHE_SERVER_PORT COREPACK_HOME FAB_MEMORY_PROPS FAB_VOLUME_BINDS FAB_TARGET_PROFILES FAB_INTERNAL_ARTIFACT_ERROR_EXIT FAB_INTERNAL_GRANT FAB_DOCKER_LEAST_CPUS FAB_NO_SYNC FAB_HOT_QUOTA
# fab's own words for this script and SANDBOX_SH (FAB_WORDS), then an empty name; the hub never takes one from a submitter.
while IFS= read -r -d '' _EK <&3 && [ -n "$_EK" ]; do
  IFS= read -r -d '' _EV <&3 || break
  case "$_EK" in FAB_LINK_SLOTS|FAB_COMPILE_CACHE|FAB_JOB_TMPFS_MB|FAB_JOB_TMP_ON_DISK|FAB_PNPM_TMP|FAB_RUSTC_RAM_GB|FAB_INCREMENTAL|FAB_CHECKOUT_MOUNT|FAB_TARGET_MOUNT|FAB_DOCKER_LEAST_CPUS|FAB_JOB_VIEW|FAB_SPARE_CHECKOUTS|FAB_CACHE_RAM|FAB_CARGO_FETCH|FAB_TARGET_RAM|FAB_BASE|FAB_NO_SYNC|FAB_PKG|FAB_HOT_QUOTA) export -- "$_EK=$_EV" ;; esac
done
_SPARES=${FAB_SPARE_CHECKOUTS:-}; unset FAB_SPARE_CHECKOUTS
# The number stands beside the run's own files ($_LOG), not the room: CHECKOUT_WT_SH wrote it there before the job began.
_CW=; [ -r "$_LOG/$ATT.checkwrote" ] && read -r _CW < "$_LOG/$ATT.checkwrote" 2>/dev/null
case "$_CW" in ''|*[!0-9]*) _CW=;; esac
if [ -e "$SCRATCH/checkout-again" ]; then
  [ -n "$_CW" ] && echo "fabd-node: this checkout began as the one an earlier job left here, $_CW bytes (node.spare_checkouts_max)" || echo "fabd-node: this checkout began as the one an earlier job left here (node.spare_checkouts_max)"
elif [ -e "$SCRATCH/checkout-anew" ]; then
  [ -n "$_CW" ] && echo "fabd-node: the checkout an earlier job left here could not be used, so this one was written anew, $_CW bytes (node.spare_checkouts_max)" || echo "fabd-node: the checkout an earlier job left here could not be used, so this one was written anew (node.spare_checkouts_max)"
elif [ -n "$_CW" ]; then
  echo "fabd-node: this checkout was written anew, $_CW bytes (node.spare_checkouts_max)"
fi
case "${FAB_JOB_VIEW:-}" in report\ *) rm -f -- "${_RUN:-$_LOG}/$ATT.view"; export FAB_JOB_VIEW_RECORD="${_RUN:-$_LOG}/$ATT.view";; esac  # its record stands outside what the job can write
# The submitter's env is the job's and never this shell's: whatever its names (BASH_ENV, PATH, LD_PRELOAD, HOME, or SCRATCH, a
# variable of this script) it would steer what runs, binds and is removed out here, as the node login. It waits in _JV, is
# written for the job's start (JOB_ENV_SH, SANDBOX_SH), and what fab itself says of the job after this line replaces it.
unset -v _JV; declare -A _JV=(); _JPATH=$PATH; _PATHSET=
while IFS= read -r -d '' _EK <&3 && [ -n "$_EK" ]; do
  IFS= read -r -d '' _EV <&3 || break
  case "$_EK" in
    ''|[!A-Za-z_]*|*[!A-Za-z0-9_]*|FAB_MEMORY_PROPS|FAB_VOLUME_BINDS|FAB_TARGET_PROFILES|FABD_LOGIN_HOME|FAB_INTERNAL_*) ;;
    PATH) _JPATH=$_EV; _PATHSET=1 ;;
    *) _JV[$_EK]=$_EV ;;
  esac
done
_own() { local w; for w; do export -- "$w"; unset "_JV[${w%%=*}]"; done; }      # NAME=VALUE: fab's word, over the submitter's
_own_not() { local w; for w; do unset -v "$w"; unset "_JV[$w]"; done; }           # NAME: unset, whoever set it
# The job's RAM tmp (SANDBOX_SH mounts it on TMPDIR): the size its placement gave it (crate::job_tmp), sent as
# FAB_JOB_TMPFS_MB. 0, or nothing sent: TMPDIR stays in the job's scratch on disk, FAB_JOB_TMP_ON_DISK saying why.
_TMP_MB=${FAB_JOB_TMPFS_MB-}; _TMP_WHY=${FAB_JOB_TMP_ON_DISK-}; _own_not FAB_JOB_TMPFS_MB FAB_JOB_TMP_ON_DISK
case "$_TMP_MB" in ''|*[!0-9]*|0?*) _TMP_MB=0;; esac
if [ "$_TMP_MB" -gt 0 ]; then
  _own FAB_JOB_TMPFS_MB="$_TMP_MB"
else
  _own FAB_JOB_TMP_ON_DISK="$_TMP_WHY"
  # A tmp on a real disk is said in the job's log with what a small sync costs there now: its tests may wait on every one.
  case "$(stat -f -c %T -- "$SCRATCH/tmp" 2>/dev/null)" in
    tmpfs|ramfs) ;;
    *) _S0=${EPOCHREALTIME/[!0-9]/}
       if timeout 10 dd if=/dev/zero of="$SCRATCH/tmp/.fab-sync" bs=4k count=4 oflag=dsync 2>/dev/null; then _S0="$(( (${EPOCHREALTIME/[!0-9]/} - _S0) / 4000 )) ms"; else _S0="unread"; fi
       rm -f -- "$SCRATCH/tmp/.fab-sync"
       echo "fabd-node: this job's tmp (TMPDIR) is on disk, $(df --output=source -- "$SCRATCH/tmp" 2>/dev/null | tail -n 1), a small sync there now: $_S0; ${_TMP_WHY:-no reason sent}"; unset _S0 ;;
  esac
fi
_CRW=${FAB_CACHE_RAM-}; _own_not FAB_CACHE_RAM; [ -z "$_CRW" ] || _cr_take "$_CRW"; [ -z "$CRD" ] || _own FAB_CACHE_RAM="$CRD"
_TRAM=${FAB_TARGET_RAM-}; _own_not FAB_TARGET_RAM
_CBW=${FAB_BASE-}; _own_not FAB_BASE FAB_LAYERS
_PKW=${FAB_PKG-}; _own_not FAB_PKG; PKG=
_HQ=${FAB_HOT_QUOTA-}; _own_not FAB_HOT_QUOTA
_HQ_SET=0; _HQ_ROOT=; _HQ_MODE=; _HQ_GID=; _HQ_LIMIT=; _HQ_CLAIM=
_fab_quota_set() {
  local bin="${FAB_QUOTA_BIN:-/usr/local/sbin/fab-quota}" out= mode=
  [ -n "${_HQ:-}" ] || return 0
  read -r _HQ_MODE _HQ_GID _HQ_LIMIT _HQ_CLAIM <<< "$_HQ"
  case "$_HQ_MODE" in observe|enforce) ;; *) return 1;; esac
  case "$_HQ_GID:$_HQ_LIMIT:$_HQ_CLAIM" in ''|*:|:*|*::*|*[!0-9:]*) return 1;; esac
  [ ! -L "$SCRATCH" ] || return 0  # overflow, not the hot volume
  [ -x "$bin" ] || { echo "fabd-node: hot-quota $_HQ_MODE: $bin is not installed"; [ "$_HQ_MODE" = observe ]; return; }
  _HQ_ROOT=$(readlink -f -- "$_NR/hot/jobs") || return 1
  # From here even a failed set may own an assigning lease. Refusal clears the exact tuple.
  # The helper can leave an assigning or clearing lease even when the room has its original group.
  ( set -C; printf '%s\n' "$_HQ_GID" > "$_LOG/$ATT.quota-pending" ) || return 1
  _HQ_SET=1
  out=$(sudo -n "$bin" set "$_HQ_ROOT" "$ATT" "$_HQ_GID" "$_HQ_LIMIT" "$_HQ_MODE") || return 1
  mode=$(python3 -I -c 'import json,sys; d=json.load(sys.stdin); print(d["mode"] if d["ok"] is True else "")' <<< "$out") || return 1
  case "$_HQ_MODE:$mode" in observe:observe|enforce:observe|enforce:enforce) _HQ_MODE=$mode;; *) return 1;; esac
  echo "fabd-node: hot-quota $_HQ_MODE on $_HQ_ROOT/$ATT (gid $_HQ_GID, limit $((_HQ_LIMIT / 1048576)) MiB, claim $((_HQ_CLAIM / 1048576)) MiB)"
}
_fab_quota_clear() {
  local bin="${FAB_QUOTA_BIN:-/usr/local/sbin/fab-quota}"
  [ "${_HQ_SET:-0}" = 1 ] || return 0
  if ! _HQ_REPORT=$(sudo -n "$bin" clear "$_HQ_ROOT" "$ATT" "$_HQ_GID"); then
    echo "fabd-node: hot-quota clear failed; keeping $_HQ_ROOT/$ATT for recovery (gid $_HQ_GID)"
    return 1
  fi
  _HQ_SET=0
  rm -f -- "$_LOG/$ATT.quota-pending" || return 1
}
_fab_quota_end() {
  local rc="${1:-0}" fields= used= over= hit=0 over_bytes=
  [ "${_HQ_SET:-0}" = 1 ] || return 0
  _fab_quota_clear || return 1
  fields=$(python3 -I -c '
import json,sys
d=json.load(sys.stdin)
if d["ok"] is not True or d["mode"] != sys.argv[1] or type(d["over_limit"]) is not bool: sys.exit(1)
if not all(type(d[k]) is int and d[k]>=0 for k in ("used_bytes", "over_bytes")): sys.exit(1)
print(d["used_bytes"], int(d["over_limit"]), d["over_bytes"])
' "$_HQ_MODE" <<< "$_HQ_REPORT") || { echo "fabd-node: invalid hot-quota clear report; usage unknown"; return 1; }
  read -r used over over_bytes <<< "$fields"
  if [ "$_HQ_MODE" = enforce ] && [ "$rc" != 0 ] && tail -c 65536 -- "$_LOG/$ATT.log" 2>/dev/null | grep -aqiE 'Disk quota exceeded|\bEDQUOT\b|Errno 122'; then
    hit=1
  fi
  printf '%s %s %s %s %s %s %s\n' "$_HQ_MODE" "$_HQ_GID" "$_HQ_CLAIM" "$_HQ_LIMIT" "$used" "$over" "$hit" > "${_RUN:-$_LOG}/$ATT.quota" 2>/dev/null || true
  if [ "$hit" = 1 ]; then
    echo "fabd-node: hot-quota exceeded (EDQUOT): used $((used / 1048576)) MiB of $((_HQ_LIMIT / 1048576)) MiB limit (claim $((_HQ_CLAIM / 1048576)) MiB + $(( (_HQ_LIMIT - _HQ_CLAIM) / 1048576 )) MiB headroom). Ask for more with --scratch-gb G"
  elif [ "$over" = 1 ]; then
    echo "fabd-node: hot-quota $_HQ_MODE: over limit by $((over_bytes / 1048576)) MiB (used $((used / 1048576)) MiB > limit $((_HQ_LIMIT / 1048576)) MiB, claim $((_HQ_CLAIM / 1048576)) MiB)"
  fi
}
# The job's own words ride the session's stdin after its env pairs,
# so no command of any length meets the ssh command line: its artifact list, its argument count, then each argument,
# every field ended by a NUL. A frame that ends early or reads wrong refuses here, before anything of the job runs.
_fab_frame_refuse() { _fab_refuse "the job's command frame $1"; }
_fab_refuse() {
  echo "fabd-node: refused: $1; nothing ran"
  _fab_pack_exit 125
  _fab_quota_clear && _fab_room_rm
  rm -rf -- "$DURABLE" 2>/dev/null
  _fab_tl_drop
  rmdir "$_NR/claims/$ATT" 2>/dev/null; exit 125
}
_fab_quota_set || _fab_refuse "hot-quota setup failed for $ATT (gid $_HQ_GID)"
IFS= read -r -d '' ART <&3 || _fab_frame_refuse "ended early (no artifact list)"
IFS= read -r -d '' _AC <&3 || _fab_frame_refuse "ended early (no argument count)"
case "$_AC" in ''|0|*[!0-9]*) _fab_frame_refuse "reads wrong (argument count '$_AC')";; esac
_FA=()
while [ "${#_FA[@]}" -lt "$_AC" ]; do
  IFS= read -r -d '' _FX <&3 || _fab_frame_refuse "ended early (argument $((${#_FA[@]} + 1)) of $_AC)"
  _FA+=("$_FX")
done
set -- "${_FA[@]}"; unset _FA _FX _AC
_own_not SSH_CLIENT SSH2_CLIENT SSH_CONNECTION SSH_TTY SSH_AUTH_SOCK
unset FAB_MEMORY_PROPS FAB_VOLUME_BINDS FAB_TARGET_PROFILES FABD_LOGIN_HOME FAB_INTERNAL_ARTIFACT_ERROR_EXIT
case "${SHLVL:-}" in ''|*[!0-9]*|0) export SHLVL=1;; esac
_own FAB_ID="$ATT" FAB_JOB_ID="$JID" FAB_ATTEMPT_ID="$ATT" FAB_CORES="$CORES" FAB_CORES_GRANTED="$CORES" FAB_COMPUTE_SLICE="$SLICE" FAB_JOB_SCRATCH="$SCRATCH" FAB_JOB_DURABLE="$DURABLE"
_own_not FAB_KEY
[ -n "$RKEY" ] && _own FAB_KEY="$RKEY"
# The job's resize door (DOOR_SH): its own FIFO, never one the submitter's env named.
_own_not FAB_RESIZE; DFD=; DPID=; _DOOR="$SCRATCH/resize"
case "$RGAP:$RMAX" in *[!0-9.:]*|:*|*:|*::*) _DOOR=;; esac
[ -n "$_DOOR" ] && rm -f -- "$_DOOR" "$_DOOR.said" 2>/dev/null
if [ -n "$_DOOR" ] && mkfifo -m 600 -- "$_DOOR" 2>/dev/null && exec {DFD}<>"$_DOOR"; then
  _own FAB_RESIZE="$_DOOR"
else
  DFD=; echo "fabd-node: no resize door for this job (no FIFO at $_DOOR): \$FAB_RESIZE is unset"
fi
_own_open
[ -n "$SHA" ] && _own FAB_SHA="$SHA"
if [ -n "$INSHA" ]; then
  _own FAB_INPUT_DIR="$SCRATCH/input/data" FAB_INPUT_MANIFEST="$SCRATCH/input/manifest.json" FAB_INPUT_MANIFEST_SHA256="$INSHA"
fi
: "${pnpm_config_store_dir:=$npm_config_store_dir}"; export pnpm_config_store_dir
: "${COREPACK_HOME:=$FAB_CACHE_HOME/corepack}"; export COREPACK_HOME
_fab_links "$_NR"  # LINK_SLOTS_SH: after the job's own PATH, so its cc is the one the node's runs
# A script that exports NODE_OPTIONS of its own (a heap size) drops fab's word there, and its test runner then
# read every thread of the node. So the `node` the job's PATH finds puts it back, beside theirs. Node reads its
# core count from its affinity too, but a mask over a whole job pins it and ends its bursts (crate::own_cores).
if ( PATH=$_JPATH; type -P node ) >/dev/null && mkdir -p -- "$SCRATCH/node-bin" 2>/dev/null && cat > "$SCRATCH/node-bin/node" <<'_FAB_NODE_SH' &&
#!/bin/sh
d=${0%/*}
case "${NODE_OPTIONS:-}" in
  *fab-node-cpus.cjs*) ;;
  *) NODE_OPTIONS="--require \"${d%/*}/fab-node-cpus.cjs\"${NODE_OPTIONS:+ $NODE_OPTIONS}"; export NODE_OPTIONS;;
esac
set -f; IFS=:
for b in $PATH; do
  [ "$b" != "$d" ] && [ -f "$b/node" ] && [ -x "$b/node" ] && exec "$b/node" "$@"
done
echo "node: not found" >&2; exit 127
_FAB_NODE_SH
   chmod 755 "$SCRATCH/node-bin/node"; then _JPATH="$SCRATCH/node-bin:$_JPATH"; fi
# The node's compile cache (COMPILE_CACHE_ENV): the sccache the job's own PATH finds, one cache per repo on the
# node, which outlives the job. It lies in the repo's cache folder, so node gc's cache cap and its eviction under
# disk pressure hold it like every other cache there, and no job claims its bytes. Its server dies with the job's
# sandbox, so each job has a socket of its own. Cargo gives RUSTC_WRAPPER precedence over
# CARGO_BUILD_RUSTC_WRAPPER and nests workspace wrappers. Leave both kinds of explicit wrapper alone, including
# the empty opt-out. A missing sccache is not a build failure. With `outside`, and in every gate and land job,
# only crates from outside the project go through it: a crate that depends on an own one starts at its early
# metadata, which sccache passes on only once the whole crate is compiled. With `all` the project's own libraries
# go too, unless they compile incrementally: a slot another change built last then takes from the cache what any
# slot of the node compiled of the same source. A library that is linked goes there also in an incremental job,
# without its incremental word: so only the tests and binaries, which no cache holds, build on their own last
# build. Its tests, binaries and Clippy never go to the cache. A rustc that keeps its temps in RAM still runs what
# is not cached. The wrapper has a name of its own because the cc crate sends C through a wrapper named sccache,
# and there a cut cache entry fails the build. It is written to the job's scratch, never TMPDIR: SANDBOX_SH mounts
# the job's RAM tmp there after this, and every compile then failed on a wrapper that was gone. The server makes
# its socket inside the sandbox, so that stays under the short TMPDIR. CARGO_INCREMENTAL is 0 for it whatever the
# job's is: cargo never compiles an outside crate incrementally, and sccache counts the variable in an entry's
# key. It counts CARGO_PRIMARY_PACKAGE too, which cargo sets for the packages a command names with -p and rustc
# never reads: with it, a library was compiled once when named and once more below another crate. So it counts
# every CARGO_* word but a few: cargo's own settings go too, and CARGO_HOME is the link SANDBOX_SH makes beside
# the target, one path on every node. It runs in this script's bash, as every wrapper here does: a node's sh may
# be dash, which drops each variable whose name holds a hyphen, and cargo names a test's binaries
# CARGO_BIN_EXE_<its-name>. A cache folder node gc moved to the overflow volume whose copy is gone, or whose
# volume is not there: no job could make the folder again through the link, so it goes before sccache or corepack
# tries mkdir -p on it, and the job starts it empty.
for _CL in "$FAB_CACHE_HOME"/*; do
  [ -L "$_CL" ] && [ ! -e "$_CL" ] && case "$(readlink -- "$_CL")" in /*/fab-spill/.cache/*) rm -f -- "$_CL";; esac
done
unset _CL
if [ -n "${FAB_COMPILE_CACHE:-}" ] && [ -n "$RKEY" ] &&
   [ -z "${RUSTC_WRAPPER+set}${CARGO_BUILD_RUSTC_WRAPPER+set}${RUSTC_WORKSPACE_WRAPPER+set}${CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER+set}" ] &&
   [ -z "${_JV[RUSTC_WRAPPER]+set}${_JV[CARGO_BUILD_RUSTC_WRAPPER]+set}${_JV[RUSTC_WORKSPACE_WRAPPER]+set}${_JV[CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER]+set}" ]; then
  read -r _SCW FAB_COMPILE_CACHE _SCH <<< "$FAB_COMPILE_CACHE"
  _SCD=; case "$_SCH" in *default) _SCD=1; _SCH=${_SCH%default}; _SCH=${_SCH% };; esac
  if _SCC=$(PATH=$_JPATH; type -P sccache) && _SCC=$(readlink -f -- "$_SCC") && mkdir -p -- "$FAB_CACHE_HOME/sccache" 2>/dev/null &&
     { printf '#!%s\nSCC=%q\nWHAT=%q\nHUGE=%q\n' "$BASH" "$_SCC" "$_SCW" "$_SCH"; cat <<'_FAB_CACHE_EOF'
# rustc's allocator, on a node of job.rustc_huge_pages_on: 7 to 10 % fewer core-seconds a compile. A job's own
# word stays.
[ -z "$HUGE" ] || [ -n "${MALLOC_CONF+set}" ] || export MALLOC_CONF=thp:always,metadata_thp:always
keep=; h=${CARGO_TARGET_DIR%/*}/cargo-home
case "${CARGO_MANIFEST_DIR:-}" in */vendor/*|*/registry/src/*|*/git/checkouts/*) keep=1;; *)
  [ "$WHAT" = all ] && [ "${1##*/}" = rustc ] && case " $* " in *" --test "*) ;; *" --crate-type lib "*)
    case " $* " in *" incremental="*) case " $* " in *" --emit="*link*)  # a library to be linked: from the cache, not from its own last build
      a=(); for w in "$@"; do case "$w" in incremental=*) unset "a[${#a[@]}-1]";; *) a+=("$w");; esac; done; set -- "${a[@]}"; keep=1;; esac;;
    *) keep=1;; esac;; esac;;
esac
if [ -n "$keep" ]; then
  unset CARGO_PRIMARY_PACKAGE CARGO_BUILD_BUILD_DIR ${!CARGO_TERM_@} ${!CARGO_NET_@} ${!CARGO_PROFILE_@}
  export CARGO_INCREMENTAL=0; [ ! -d "$h" ] || export CARGO_HOME=$h
  exec "$SCC" "$@"
fi
# When each program's compile began, for the log's last word on the build (failure_debug.sh _fab_build_said).
n=; x=; p=; for w in "$@"; do case "$w" in extra-filename=*) x=${w#*=};; esac; [ "$p" != --crate-name ] || n=$w; p=$w; done
[ -z "$n" ] || [ -z "${FAB_JOB_SCRATCH:-}" ] || { printf '%s %s %s\n' "${EPOCHREALTIME/,/.}" "$n$x" "${CARGO_PKG_NAME:-}" >> "$FAB_JOB_SCRATCH/own-builds"; } 2>/dev/null
ram=$(type -P rustc-ram) && exec "$ram" "$@"
exec "$@"
_FAB_CACHE_EOF
     } > "$SCRATCH/fab-rustc-cache" &&
     chmod +x "$SCRATCH/fab-rustc-cache"; then
    # No more than a third of what its disk has free, 8 GB at least. A cache on a mount of its own (a folder in memory) takes
    # two thirds of that mount: jobs that write at once pass the limit a little, and a full mount would keep the old pieces.
    if [ "$(stat -c %d -- "$FAB_CACHE_HOME/sccache" 2>/dev/null)" = "$(stat -c %d -- "$FAB_CACHE_HOME" 2>/dev/null)" ]; then
      _SCF=$(df -BG --output=avail -- "$FAB_CACHE_HOME" 2>/dev/null | tail -n 1); _SCF=$((${_SCF//[!0-9]/} / 3)); [ "$_SCF" -ge 8 ] || _SCF=8
    else
      _SCF=$(df -BG --output=size -- "$FAB_CACHE_HOME/sccache" 2>/dev/null | tail -n 1); _SCF=$((${_SCF//[!0-9]/} * 2 / 3)); [ "$_SCF" -ge 1 ] || _SCF=1
    fi
    case "${FAB_COMPILE_CACHE%G}" in ''|*[!0-9]*) ;; *) [ "${FAB_COMPILE_CACHE%G}" -le "$_SCF" ] || FAB_COMPILE_CACHE=${_SCF}G;; esac
    _own RUSTC_WRAPPER="$SCRATCH/fab-rustc-cache" SCCACHE_DIR="$FAB_CACHE_HOME/sccache" SCCACHE_CACHE_SIZE="$FAB_COMPILE_CACHE" SCCACHE_SERVER_UDS="$TMPDIR/sccache.sock"
    [ "$_SCW" = all ] && _SCW="outside crates and the project's own libraries" || _SCW="outside crates"
    echo "fabd-node: $_SCW compile through this node's cache (ci.compile_cache, size setting $FAB_COMPILE_CACHE)${_SCH:+; rustc asks for 2 MB pages (job.rustc_huge_pages_on)}"
  elif [ -z "$_SCD" ]; then
    echo "fabd-node: this project asks for a compile cache (ci.compile_cache), but this node has no sccache or no room for it; compiling without"
  fi
fi
unset FAB_COMPILE_CACHE _SCC _SCW _SCF _SCH _SCD
mkdir -p -- "$CARGO_HOME" "$npm_config_store_dir" "$pnpm_config_store_dir" "$FAB_CACHE_HOME" "$COREPACK_HOME" "$HOME" "$TMPDIR" 2>/dev/null || true
# What this script opens for a sandboxed job, as the node login, is in one of two places: the job's room, or the warm target
# fab leased it. Everything else is refused, seen by the job or not: there is no list of hidden directories to keep whole. $1
# is judged where it leads, since a job may leave a link where fab put a directory; a leased target is never one itself.
# _OURS is where it led: what is read afterwards is read there, never through $1 again.
_fab_ours() {
  local p q m; _OURS=
  p=$(readlink -m -- "$1") && [ -n "$p" ] || return 1
  for m in "$SCRATCH" "${WTS-}" "${LAU-}"; do
    [ -n "$m" ] && { [ "$m" = "$SCRATCH" ] || [ ! -L "$m" ]; } && q=$(readlink -m -- "$m") && [ -n "$q" ] || continue
    case "$p/" in "$q"/*) _OURS=$p; return 0;; esac
  done
  return 1
}
if [ -n "$WDIR" ]; then
  if [ -n "$_BOXED" ] && [ "$WDIR" != "$SCRATCH/wt" ]; then
    _fab_ours "$WDIR" && cd -- "$WDIR" 2>/dev/null || _fab_refuse "the workdir $WDIR is not in this job's own room, the only place a sandboxed job runs in: send the commit to build (tip) and leave the workdir out"
    WDIR=$(pwd -P)
    _own_not FAB_CHECKOUT_MOUNT
  else
    cd -- "$WDIR" || _fab_refuse "the workdir $WDIR cannot be entered on this node"
  fi
fi
# The Cargo target (CargoTarget): CT="<mode> <repo key> <slots max> <slots reserve> <slot max GiB> <its setting>
# <wait max s> <poll ms> <measure s> <floor MB> <keep per crate> <generations> <stamp> <spill wait s|-> <min held bytes|0>"; mode
# warm|room|none|own. A spill wait is a spilled job's (engine SpillTarget): _ct_lease finds it a warm slot.
read -r CTM CTK CTN CTR CTG CTS CTW CTP CTX CTF CTU CTV CTH CTO CTI CTE CTB CTY _ <<< "$CT"
case "$CTB" in *[!0-9a-f]*) CTB=;; esac
case "$CTY" in *[!0-9a-f]*) CTY=;; esac
case "$CTN:$CTR:$CTG:$CTW:$CTP:$CTX:$CTF:$CTU:$CTV:$CTH" in *[!0-9:]*|*::*|:*|*:) CTM=room;; esac
case "$CTO" in ''|-) CTO=;; *[!0-9]*) CTO=; CTM=room;; esac
case "$CTI" in ''|*[!0-9]*) CTI=0;; esac
[ "$CTE" = 1 ] || CTE=0
# WTV: the volume of the leased slot, empty on the hot store; a slot on the overflow volume is no slot the hot store's
# readings name (its .lease and .slot records), so placement never nets a hot store's need over it.
WTFD=; WTN=; WTS=; WTL=-; WTT=; WTH=; WTM=; WTV=; WTC=; WTCR=0; _SW_BUILT=; _SW_OLD=; CUST=; CG=; CTT="$_NR/hot/target"; _TRAM_USED=0; CT_STAMP_TIMES=16
_ct_target_ram_admit() {  # admit <hot>/target-ram (ci.target_ram) when tmpfs exists, MemAvailable >= 16 GiB, and tmpfs has room
  local d="$_NR/hot/target-ram" ma= k v _ sz= used= av= pct=
  [ "$_TRAM" = 1 ] && [ "$CTM" = warm ] && [ -z "$CTO" ] || return 1
  [ -d "$d" ] && [ ! -L "$d" ] || return 1
  case "$(stat -f -c %T -- "$d" 2>/dev/null)" in tmpfs|ramfs) ;; *) return 1;; esac
  while read -r k v _; do [ "$k" = MemAvailable: ] && { ma=$v; break; }; done 2>/dev/null < "${FABD_PROC_ROOT:-/proc}/meminfo"
  case "$ma" in ''|*[!0-9]*) return 1;; esac
  [ "$ma" -ge 16777216 ] || return 1
  read -r sz used av < <(df -Pk -- "$d" 2>/dev/null | awk 'NR==2 && $2 ~ /^[0-9]+$/ && $3 ~ /^[0-9]+$/ && $4 ~ /^-?[0-9]+$/ { print $2, $3, $4 }')
  [ -n "$sz" ] && [ "$sz" -gt 0 ] && [ "$av" -gt 0 ] || return 1
  pct=$((used * 100 / sz))
  [ "$pct" -lt 85 ] || return 1
  if [ "$sz" -ge 8388608 ] && [ "$av" -lt 4194304 ]; then return 1; fi
  CTT="$d"; WTV=ram; _TRAM_USED=1; CTF=$(((sz / 1024) * 15 / 100))
  echo "fabd-node: warm target in RAM ($CTT, ${pct}% used, $((ma / 1048576)) GiB MemAvailable) admitted (ci.target_ram)"
}
_ct_bytes() {  # allocated bytes under $1 (du counts a hard link once), or - when unread within $CTX s (0: unbounded)
  local B=
  if [ "${CTX:-0}" -gt 0 ] 2>/dev/null; then B=$(timeout "$CTX" du -sxB1 -- "$1" 2>/dev/null) || B=; else B=$(du -sxB1 -- "$1" 2>/dev/null) || B=; fi
  B=${B%%[!0-9]*}; printf '%s\n' "${B:--}"
}
_ct_near() {  # stdin: "M<commit>:<manifest>:<line>" of the project's own manifests, then per tree "S<commit>", "F<changed file>".., "E".
  awk '
    { t = substr($0, 1, 1); s = substr($0, 2) }
    t == "M" {
      s = substr(s, index(s, ":") + 1); i = index(s, "Cargo.toml:"); d = substr(s, 1, i - 1); l = substr(s, i + 11)
      if (d != dir || !seen) { dir = d; sec = ""; seen = 1 }
      if (l ~ /^[ \t]*\[/) {
        sub(/#.*/, "", l); gsub(/[][ \t"]/, "", l); sec = l
        if (match(l, /dependencies[.]/) && l !~ /^workspace[.]/) { ne++; from[ne] = d; to[ne] = substr(l, RSTART + 13); dev[ne] = l ~ /dev-dependencies[.]/ }
        next
      }
      k = l; sub(/^[ \t]*/, "", k); gsub(/"/, "", k); sub(/[ \t.=].*/, "", k); v = l; sub(/^[^=]*=/, "", v)
      if (sec == "package" && k == "name" && match(v, /"[^"]+"/)) at[d] = substr(v, RSTART + 1, RLENGTH - 2)
      if (sec ~ /dependencies$/ && sec !~ /^workspace[.]/) {
        if (match(v, /package[ \t]*=[ \t]*"[^"]+"/)) { k = substr(v, RSTART, RLENGTH - 1); sub(/.*"/, "", k) }
        ne++; from[ne] = d; to[ne] = k; dev[ne] = sec ~ /dev-dependencies$/
      }
    }
    t == "S" { c = s; files = 0; all = lk = tm = 0; split("", hit); split("", leaf) }
    t == "F" && s != "" {
      files++; best = ""; got = 0
      for (d in at) if (index(s, d) == 1 && (!got || length(d) > length(best))) { best = d; got = 1 }
      b = s; sub(/.*\//, "", b); if (b == "Cargo.toml") tm = 1
      if (!got) {
        if (b == "Cargo.lock") lk = 1
        else if (b == "Cargo.toml" || b == "rust-toolchain" || b == "rust-toolchain.toml" || s ~ /(^|\/)\.cargo\/config(\.toml)?$/) all = 1
      } else if (substr(s, length(best) + 1) ~ /^(tests|examples|benches)[/]/) leaf[at[best]]; else hit[at[best]]
    }
    t == "E" {
      do { more = 0
        for (i = 1; i <= ne; i++) if (!dev[i] && (from[i] in at) && (to[i] in hit) && !(at[from[i]] in hit)) { hit[at[from[i]]]; more = 1 }
      } while (more)
      for (i = 1; i <= ne; i++) if ((from[i] in at) && (to[i] in hit)) leaf[at[from[i]]]
      n = 0; for (k in hit) { n++; delete leaf[k] }; for (k in leaf) n++
      if (all || (lk && !tm)) n = 9999
      print c, n, files
    }'
}
# _ORD: the $2 slots under target root $1 in the order this job tries them, the lock still deciding. First, among
# slots whose last release left at least $_CT_CLOSEST_PCT % of the most any left (a near tree that built one crate
# is no warm slot), the fewest crates to compile: the units this kind of build uses (_ct_used's list) that are not
# in the slot, and the project's own crates to rebuild since its last checkout (_ct_near; with a list at most half
# of it, also where that checkout is unknown); then the fewest files a git diff of the two trees names. A smaller
# slot joins them when it holds that share of the list and more of it than each of them. With no list the crates
# since the last checkout alone rank, those with an unknown one after them; then the rest, lowest first. _SAY:
# what the log says of each. A lease keeps "<commit> <dev:inode of the slot>" on line two. Optional line three
# names the exact build kind and when it last built units here. At equal rebuild cost prefer its most recent slot
# before file distance, but only at top unit coverage. Every diff together gets $_CT_CLOSEST_S s, and one it does
# not reach, a commit this node no longer has, or a slot directory made again still stays ahead of empty slots
# when its .bytes qualifies.
_ct_order() {
  local root=$1 cap=$2 n c id b f h u S U what kind at now=${EPOCHSECONDS:-$(date +%s)} want=0 best=0 most=0 sbest=0 smost=0 peak=0 bm= bb= near=() rest=() steal_near=() steal_rest=() ask=() need=(); local -A tree=() held=() has=() built=() other=()
  _ORD=(); _SAY=()
  for ((n = 0; n < cap; n++)); do rest+=("$n"); done
  if [ "${_CT_CLOSEST_S:-0}" -le 0 ] || [ "$cap" -lt 2 ]; then _ORD=("${rest[@]}"); return; fi
  for u in "${CTB:-}" "${CTY:-}"; do  # its own kind's list, else that of the last build like it
    U="$root/.lease/.units.$CTK.$u"; [ -n "$u" ] && [ -f "$U" ] && [ ! -L "$U" ] || continue
    mapfile -t need 2>/dev/null < "$U"; want=${#need[@]}; [ "$want" = 0 ] || break
  done
  what="of this kind"; [ "$u" = "${CTB:-}" ] || what="like this one"
  for n in "${rest[@]}"; do
    S="$root/$CTK"; [ "$n" = 0 ] || S="$S.$n"
    [ -d "$S" ] && [ ! -L "$S" ] || continue
    c=; id=; kind=; at=
    if [ -f "$root/.lease/$CTK.$n" ] && [ ! -L "$root/.lease/$CTK.$n" ]; then
      { read -r _; read -r c id; read -r kind at || :; } < "$root/.lease/$CTK.$n" 2>/dev/null
      if [ -n "$id" ] && [ "$id" = "$(stat -c '%d:%i' -- "$S" 2>/dev/null)" ]; then
        if [ -n "${CTB:-}" ] && [ -n "$kind" ] && [ "$kind" != "$CTB" ] && [[ "$at" =~ ^[0-9]+$ ]] && [ "$at" -gt 0 ] && [ $((now - at)) -lt 3600 ]; then
          other[$n]=1
        fi
      else
        c=; id=; kind=; at=
      fi
    fi
    [ -f "$root/.lease/$CTK.$n.bytes" ] && [ ! -L "$root/.lease/$CTK.$n.bytes" ] || continue
    b=; read -r b < "$root/.lease/$CTK.$n.bytes" 2>/dev/null
    case "$b" in ''|0|*[!0-9]*) continue;; esac
    held[$n]=$b
    if [ -n "${other[$n]:-}" ]; then [ "$b" -le "$smost" ] || smost=$b; else [ "$b" -le "$most" ] || most=$b; fi
    h=0; for u in "${need[@]}"; do [ ! -d "$S/$u" ] || h=$((h + 1)); done; has[$n]=$h
    if [ -n "$_CTC" ] && [[ "$c" =~ ^[0-9a-f]{40,64}$ ]]; then
      tree[$n]=$c
      if [ "$h" -gt 0 ] && [ -n "${CTB:-}" ] && [ "$kind" = "$CTB" ] && [[ "$at" =~ ^[0-9]+$ ]]; then built[$n]=$at; fi
      [ -n "${_CTD[$c]+x}" ] || { _CTD[$c]=; ask+=("$c"); }
    fi
  done
  if [ "${#ask[@]}" -gt 0 ]; then
    # The time bounds what git reads; every tree it had read whole by then is ranked.
    while read -r c n; do _CTD[$c]=$n; done < <(env -i PATH="$PATH" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 timeout "$_CT_CLOSEST_S" bash -c '
      g=$1 h=$2; shift 2
      git --git-dir="$g" grep -E "=|^[[:space:]]*\\[" "$h" -- ":(glob)**/Cargo.toml" ":(exclude,glob)**/vendor/**" | sed "s/^/M/"
      for c; do o=$(git --git-dir="$g" diff-tree -r --name-only --no-renames "$c" "$h" --) || continue; echo "S$c"; printf "%s\n" "$o" | sed "s/^/F/"; echo E; done' _ "$WDIR/.git" "$_CTC" "${ask[@]}" 2>/dev/null 3<&- | _ct_near)
  fi
  rest=()
  for n in "${!held[@]}"; do
    if [ -n "${other[$n]:-}" ]; then
      [ $((held[$n] * 100)) -lt $((smost * _CT_CLOSEST_PCT)) ] || [ "${has[$n]}" -le "$sbest" ] || sbest=${has[$n]}
    else
      [ "${has[$n]}" -le "$peak" ] || peak=${has[$n]}
      [ $((held[$n] * 100)) -lt $((most * _CT_CLOSEST_PCT)) ] || [ "${has[$n]}" -le "$best" ] || best=${has[$n]}
    fi
  done
  for ((n = 0; n < cap; n++)); do
    h=${has[$n]:-0}; b=; f=0; c="${tree[$n]:-}"
    [ -z "$c" ] || read -r b f <<< "${_CTD[$c]:-}"
    if [ "$want" -gt 0 ]; then _SAY[$n]="it holds $h of the $want units a build $what used last"; else _SAY[$n]="what a build of this kind uses has no record yet"; fi
    [ -z "$b" ] || _SAY[$n]+="; its last checkout is ${f:=0} files from it, $b of the project's crates to rebuild"
    [ -z "${other[$n]:-}" ] || _SAY[$n]+="; recently built by another kind (demoted)"
    if [ -n "${other[$n]:-}" ]; then bm=$smost; bb=$sbest; else bm=$most; bb=$best; fi
    if [ -n "${held[$n]:-}" ] && { [ $((held[$n] * 100)) -ge $((bm * _CT_CLOSEST_PCT)) ] || { [ "$h" -gt "$bb" ] && [ $((h * 100)) -ge $((want * _CT_CLOSEST_PCT)) ]; }; }; then
      : "${b:=99999}"; [ "$want" = 0 ] || [ "$b" -le $((want / 2)) ] || b=$((want / 2))
      at=0
      if [ -z "${other[$n]:-}" ] && [ "$h" = "$peak" ] && [ -n "${built[$n]:-}" ] && [ -n "${_CTD[$c]:-}" ]; then
        at=${built[$n]}; _SAY[$n]+="; same build kind at top unit coverage"
      fi
      if [ -n "${other[$n]:-}" ]; then steal_near+=("$((b + want - h)) $at ${f:-0} $n"); else near+=("$((b + want - h)) $at ${f:-0} $n"); fi
    else
      if [ -n "${other[$n]:-}" ]; then steal_rest+=("$n"); else rest+=("$n"); fi
    fi
  done
  [ "${#near[@]}" = 0 ] || while read -r b at f n; do _ORD+=("$n"); done < <(printf '%s\n' "${near[@]}" | sort -k1,1n -k2,2nr -k3,3n -k4,4n)
  _ORD+=("${rest[@]}")
  [ "${#steal_near[@]}" = 0 ] || while read -r b at f n; do _ORD+=("$n"); done < <(printf '%s\n' "${steal_near[@]}" | sort -k1,1n -k2,2nr -k3,3n -k4,4n)
  _ORD+=("${steal_rest[@]}")
}
_ct_cap() {  # _CAP: the warm slots under target root $1 ($2 names its disk): job.target_slots_max, fewer when that many at
  # the slot max do not fit the disk above its placement floor, less job.target_slots_reserve for a job that is no gate
  local sz fits n slot_g="$CTG"; _CAP="$CTN"
  [ "$WTV" = ram ] && [ "$slot_g" -gt 6 ] && slot_g=6
  if [ "$slot_g" -gt 0 ]; then  # slot cap: that many slots at the slot max fit the disk above its placement floor
    sz=$(df -B1 --output=size -- "$1" 2>/dev/null | tail -n 1); sz=${sz//[!0-9]/}
    if [ -n "$sz" ]; then
      fits=$(( (sz - CTF * 1048576) / (slot_g * 1073741824) )); [ "$fits" -ge 1 ] || fits=1
      if [ "$fits" -lt "$_CAP" ]; then
        echo "fabd-node: warm target slots $fits, not job.target_slots_max $_CAP: $fits x $CTS $slot_g fit this node's $((sz / 1073741824))G $2 above its $CTF MB placement floor"
        _CAP=$fits
      fi
    fi
  fi
  # It also counts builds at once: one per 2 threads this node's jobs have (the compute slice less the reserve), rounded
  # up, and one for the job that waits; never under 2 (warm_slots_by_threads is placement's copy). Unread: no cut.
  if [ -n "$(_gh_cpus 2>/dev/null)" ]; then
    n=$(_gh_budget); fits=$(( (n + 1) / 2 + 1 )); [ "$fits" -ge 2 ] || fits=2
    if [ "$fits" -lt "$_CAP" ]; then
      echo "fabd-node: warm target slots $fits, not $_CAP: the $n threads this node's jobs have run no more builds at once"
      _CAP=$fits
    fi
  fi
  if [ -z "$GATE" ] && [ "$CTR" -gt 0 ]; then  # job.target_slots_reserve: the last slots stay free for gates
    n=$((_CAP - CTR)); [ "$n" -ge 1 ] || n=1; _CAP=$n
  fi
}
_ct_try() {  # one pass, no wait, over the $2 slots under target root $1: lease the first free one in _ct_order (CTT becomes $1). With $3
  # positive, only an existing slot holding at least that many bytes as we take it.
  local root=$1 cap=$2 minimum=$3 n L H C ID S held sid last slot_g="$CTG"; _CTF0=
  [ "$WTV" = ram ] && [ "$slot_g" -gt 6 ] && slot_g=6
  mkdir -p "$root/.lease" 2>/dev/null && chmod 700 "$root/.lease" 2>/dev/null || return 1
  _ct_order "$root" "$cap"
  for n in "${_ORD[@]}"; do
    L="$root/.lease/$CTK.$n"; S="$root/$CTK"; [ "$n" = 0 ] || S="$root/$CTK.$n"
    # A slot that stands is leased whatever the disk holds. A NEW one past the repo's first is made only where the free
    # space holds what _ct_cap counts one slot at: this disk's placement floor and one slot max, by the same df. Unread
    # ("-" as hot_disk_kb) holds no slot back. _CTF0: the free GiB that did not, for _ct_lease to say.
    if [ "$n" != 0 ] && [ "$slot_g" -gt 0 ] && [ ! -d "$S" ]; then
      [ -z "$_CTF0" ] || continue
      held=$(df -B1 --output=avail -- "$root" 2>/dev/null | tail -n 1); held=${held//[!0-9]/}
      if [ -n "$held" ] && [ "$held" -lt $((CTF * 1048576 + slot_g * 1073741824)) ]; then _CTF0=$((held / 1073741824)); continue; fi
    fi
    : >> "$L" 2>/dev/null
    if [ -f "$L" ] && [ ! -L "$L" ] && exec {WTFD}>>"$L"; then
      if "$_GH_LOCK" -xn "$WTFD" 2>/dev/null; then
        # A shared folder (_cb_open), judged under the lock its filler named it under: whoever asks, no job builds in one.
        if [ -e "$L.base" ] && [ -d "$S" ]; then exec {WTFD}>&-; WTFD=; continue; fi
        H=; C=; ID=; last=; { read -r H; read -r C ID; read -r last || :; } < "$L" 2>/dev/null
        # A holder keeps its slot past its payload until its .exit (its finish copies target artifacts).
        if [ -z "$H" ] || [ "$H" = "$ATT" ] || [ ! -e "$_LOG/$H.spec" ] || [ -e "$_LOG/$H.exit" ] || [ -e "$_LOG/$H.orphaned" ]; then
          # A torn slot is judged before anything reads its bytes: emptied here, else left and never leased. A lease that
          # asks for bytes (CTI) leaves it for one that may build cold in it.
          if [ ! -L "$S" ] && [ -n "$(ls -A -- "$S" 2>/dev/null)" ] && _fab_slot_torn "$H"; then
            if [ "$minimum" = 0 ] && [ ! -e "$root/.fab-keep" ] && [ -z "$(find "$S" -xdev -name .fab-keep -print -quit 2>/dev/null)" ] &&
               find "$S" -xdev -mindepth 1 -maxdepth 1 -exec rm -rf --one-file-system -- {} + 2>/dev/null; then
              rm -f -- "$L.stamps" "$L.bytes"; C=
              echo "fabd-node: warm target slot $n emptied: attempt $H wrote it just before this node restarted, so its files may be half written"
            else
              exec {WTFD}>&-; WTFD=; continue
            fi
          fi
          if [ "$minimum" != 0 ]; then
            # A prior holder may have trimmed this slot since placement. Check under lock, before claiming the slot;
            # even an empty directory can account for allocated bytes, and a cached reading can predate a trim.
            if [ ! -L "$S" ] && [ -d "$S" ] && [ -n "$(ls -A -- "$S" 2>/dev/null)" ] &&
               held=$(_ct_bytes "$S") && [ "$held" -ge "$minimum" ] 2>/dev/null; then
              WTL=$held
            else
              exec {WTFD}>&-; WTFD=; continue
            fi
          else
            if [ -L "$S" ]; then rm -f -- "$S" || { exec {WTFD}>&-; WTFD=; return 1; }; fi
            mkdir -p -- "$S" && [ -d "$S" ] && [ ! -L "$S" ] || { exec {WTFD}>&-; WTFD=; return 1; }
            # The last release's reading when nothing built in it since, else measured.
            if [ -f "$L.bytes" ] && ! [ "$S" -nt "$L.bytes" ]; then read -r WTL < "$L.bytes"; WTL=${WTL%%[!0-9]*}; WTL=${WTL:--}; else WTL=$(_ct_bytes "$S"); fi
          fi
          WTH=$H; CTT=$root; WTN=$n; WTS=$S; WTC=${_CTC:-}
          sid=$(stat -c '%d:%i' -- "$WTS" 2>/dev/null)
          # Keep the prior built commit on line 2 until _ct_finish proves this run compiled units into the slot:
          # non-Cargo or failed-before-compiling runs must not poison _ct_order for the next job.
          if [[ "$C" =~ ^[0-9a-f]{40,64}$ ]] && [ -n "$sid" ] && [ "$ID" = "$sid" ]; then
            { printf '%s\n%s %s\n' "$ATT" "$C" "$ID"; [ -z "$last" ] || printf '%s\n' "$last"; } > "$L"
          else
            printf '%s\n' "$ATT" > "$L"
          fi
          rm -f -- "$L.bytes" "$L.census" "$L.plan"* "$L.base"
          WTT=$(LC_ALL=C find "$L" -maxdepth 0 -printf '%T@' 2>/dev/null); WTT=${WTT:-${EPOCHSECONDS:-$(date +%s)}}; touch -- "$WTS"  # WTT: the lease start the release sweep reads
          if [ -z "$(ls -A -- "$S" 2>/dev/null)" ]; then echo "fabd-node: target slot $n leased, empty: this job builds cold in it"
          elif [ -n "${_SAY[$n]:-}" ]; then echo "fabd-node: warm target slot $n leased: ${_SAY[$n]} (closest first)"; fi
          return 0
        fi
      fi
      exec {WTFD}>&-; WTFD=
    fi
  done
  return 1
}
_ct_lease() {  # lease a warm target slot: the first free one in _ct_order, a new one up to the cap, else wait, else build cold. A spilled
  # land gate (CTO: placement.spill_warm_wait_s, engine SpillTarget) keeps one: a slot of its repo already holding bytes on
  # the hot store, leased in place (CTI minimum bytes), else a slot beside its room on the overflow volume (<volume>/fab-spill/.target,
  # hidden from every job as the rooms there are), leased or made up to the same cap; else it waits up to CTO s, then cold.
  # Any other spilled job (CTE 1, CTO 0) takes one of those that already holds bytes and is free now, else builds cold
  local HT=$CTT OT= hcap ocap=0 wait=$CTW start now waited= who="this spilled land gate" said="placement.spill_warm_wait_s $CTO" _LLOST= _LA= _CTC= _ORD=() _SAY=(); local -A _CTD=()
  [ "$CTE" != 1 ] || { who="this spilled job"; said="it waits for none"; }
  if [ "${_CT_CLOSEST_S:-0}" -gt 0 ] && [ -n "$WDIR" ] && [ "$WDIR" = "$SCRATCH/wt" ] && [ -f "$WDIR/.git/HEAD" ]; then
    read -r _CTC < "$WDIR/.git/HEAD"; [[ "$_CTC" =~ ^[0-9a-f]{40,64}$ ]] || _CTC=  # fab ships a detached commit
  fi
  read -r start _ < /proc/uptime 2>/dev/null; start=${start%%.*}; case "$start" in ''|*[!0-9]*) start=$SECONDS;; esac
  if [ -n "$CTO" ]; then
    wait=$CTO
    OT=$(readlink -- "$SCRATCH" 2>/dev/null) || OT=
    case "$OT" in /*/fab-spill/"$ATT") OT="${OT%/*}/.target"; mkdir -p -- "$OT" 2>/dev/null && chmod 700 -- "$OT" 2>/dev/null || OT=;; *) OT=;; esac
    [ -n "$OT" ] || echo "fabd-node: $who's room is no room on the overflow volume, so it has no warm target root there"
    if [ "$CTI" = 0 ] && [ -z "$OT" ]; then
      echo "fabd-node: no warm target root is usable for $CTK; $who builds cold in its own target"
      return 1
    fi
    [ -z "$OT" ] || { _ct_cap "$OT" "overflow volume"; ocap=$_CAP; }
  else
    mkdir -p "$CTT/.lease" 2>/dev/null && chmod 700 "$CTT/.lease" 2>/dev/null || return 1
  fi
  _ct_cap "$HT" "hot disk"; hcap=$_CAP
  while :; do
    read -r now _ < /proc/uptime 2>/dev/null; now=${now%%.*}; case "$now" in ''|*[!0-9]*) now=$SECONDS;; esac
    if [ -z "$CTO" ]; then
      if _ct_try "$HT" "$hcap" 0; then [ -n "$waited" ] && { rm -f -- "$_LOG/$ATT.wait" 2>/dev/null; echo "fabd-node: warm target $WTN free after $((now - start))s"; }; return 0; fi
    elif [ "$CTI" != 0 ] && _ct_try "$HT" "$hcap" "$CTI"; then
      [ -z "$waited" ] || rm -f -- "$_LOG/$ATT.wait" 2>/dev/null
      echo "fabd-node: $who leases warm target slot $WTN of $CTK in place on the hot store after $((now - start))s; its room is on the overflow volume"
      return 0
    elif [ -n "$OT" ] && _ct_try "$OT" "$ocap" "$CTE"; then
      [ -z "$waited" ] || rm -f -- "$_LOG/$ATT.wait" 2>/dev/null
      WTV=overflow
      echo "fabd-node: $who leases warm target slot $WTN of $CTK on the overflow volume after $((now - start))s, beside its room"
      return 0
    fi
    # The hub's lifeline closed: a cancel (its kill-intent) ends the wait now, a lost session once
    # node.lifeline_adopt_grace_s passes with no fabd adopting the attempt (LIFELINE_SH _fab_watch, before its watcher runs).
    [ -z "$_LLOST" ] && read -t 0 -u 3 && _LLOST=$now
    if [ -n "$_LLOST" ]; then
      _LA=; [ -r "$_LOG/$ATT.adopt" ] && read -r _LA < "$_LOG/$ATT.adopt" 2>/dev/null
      if [ -e "$_LOG/$ATT.kill-intent" ] || { [ -z "$_LA" ] && [ $((now - _LLOST)) -ge "$AGRACE" ]; }; then
        [ -z "$waited" ] || rm -f -- "$_LOG/$ATT.wait" 2>/dev/null
        echo "fabd-node: the lifeline closed while this job waited for a warm target"
        [ -e "$_LOG/$ATT.kill-intent" ] || printf 'lost\n' > "$_LOG/$ATT.kill-intent" 2>/dev/null
        if declare -F _fab_pack_exit >/dev/null 2>&1; then _fab_pack_exit 125; else printf '125\n' > "$_LOG/$ATT.exit.tmp" && mv -f -- "$_LOG/$ATT.exit.tmp" "$_LOG/$ATT.exit"; fi
        _fab_quota_clear && _fab_room_rm
        rm -rf -- "$DURABLE" 2>/dev/null
        _fab_tl_drop
        rmdir "$_NR/claims/$ATT" 2>/dev/null; exit 125
      fi
    fi
    if [ -z "$CTO" ] && [ "${_TRAM_USED:-0}" = 1 ]; then
      echo "fabd-node: all $hcap warm targets of $CTK in RAM ($HT) are leased; falling back to disk warm target without waiting"
      return 1
    fi
    if [ -n "$CTO" ] && { [ "$wait" -le 0 ] || { [ -n "$waited" ] && [ $((now - start)) -ge "$wait" ]; }; }; then
      [ -z "$waited" ] || rm -f -- "$_LOG/$ATT.wait" 2>/dev/null
      echo "fabd-node: no warm target of $CTK came free in place on the hot store or on the overflow volume in $((now - start))s ($said); $who builds cold in its own target"
      return 1
    fi
    if [ -z "$CTO" ] && [ -n "$waited" ] && [ "$CTW" -gt 0 ] && [ $((now - start)) -ge "$CTW" ]; then
      rm -f -- "$_LOG/$ATT.wait" 2>/dev/null
      echo "fabd-node: every warm target of $CTK stayed leased for $((now - start))s (job.target_slot_wait_max_s $CTW); this job builds cold in its own target"
      return 1
    fi
    if [ -z "$waited" ]; then
      waited=1
      if [ -n "$CTO" ]; then
        printf 'spill-warm-target\n' > "$_LOG/$ATT.wait" 2>/dev/null || true
        echo "fabd-node: no warm target of $CTK is free in place on the hot store or on the overflow volume; $who waits up to $CTO s for one (placement.spill_warm_wait_s)"
      else
        printf 'warm-target\n' > "$_LOG/$ATT.wait" 2>/dev/null || true
        if [ -n "$_CTF0" ]; then echo "fabd-node: every standing warm target of $CTK is leased and a new one does not fit: $_CTF0 GiB free, under this disk's $((CTF / 1024)) GiB placement floor and $CTS $CTG; waiting for one"
        else echo "fabd-node: all $hcap warm targets of $CTK are leased (job.target_slots_max); waiting for one"; fi
      fi
    fi
    sleep "$((CTP / 1000)).$(printf '%03d' $((CTP % 1000)))"
  done
}
# .lease/.units.<repo>.<kind>: the units a kind of build uses, a directory a line. Cargo names a unit by all that
# makes it another build (features, profile, flags, rustc), so what of the list is in a slot is what the next
# build of that kind need not compile. A run writes those of the old list that its slot holds, those it built, and
# all they were built on. One not written for a day goes.
_ct_used() {
  local U k u new="$CTT/.lease/.units-$ATT"
  [ -n "${CTB:-}${CTY:-}" ] && [ "${WTCR:-0}" = 1 ] && [ "${CTX:-0}" -gt 0 ] || return 0
  ( cd -- "$WTS" && timeout "$CTX" find . -xdev -maxdepth 7 -type d \( -name deps -o -name incremental -o -name examples -o -name out \) -prune -o \
      -type f -name '*.json' -path '*fingerprint/*' -newer "$CTT/.lease/$CTK.$WTN" -printf '%P\n' ) 2>/dev/null |
      sed -nE 's#^(([A-Za-z0-9._+-]+/){1,3}[.]fingerprint/[A-Za-z0-9._+-]+-[0-9a-f]{16})/[^/]+$#\1#p; s#^(([A-Za-z0-9._+-]+/){1,3}build/[A-Za-z0-9._+-]+/[0-9a-f]{16})/fingerprint/[^/]+$#\1#p' |
      awk -F '\t' 'part == 1 { S[++n] = $0; K[$0] = 1; next } { E[$1] = E[$1] "\t" $2 }
        END { while (n) { u = S[n--]; print u; m = split(E[u], d, "\t"); for (i = 2; i <= m; i++) if (!(d[i] in K)) { K[d[i]] = 1; S[++n] = d[i] } } }' part=1 - part=2 <(_sw_edges "$WTS" "$CTX") > "$new"
  for k in "${CTB:-}" "${CTY:-}"; do
    [ -n "$k" ] || continue; U="$CTT/.lease/.units.$CTK.$k"
    { cat "$new"; if [ -f "$U" ] && [ ! -L "$U" ]; then while read -r u; do [ ! -d "$WTS/$u" ] || printf '%s\n' "$u"; done < "$U"; fi; } | sort -u | head -n 8000 > "$new.l"
    [ ! -s "$new.l" ] || mv -f -- "$new.l" "$U"
  done
  rm -f -- "$new" "$new.l"
  find "$CTT/.lease" -maxdepth 1 -type f -name '.units.*' -mmin +1440 -exec rm -f -- {} + 2>/dev/null
}
# The plans of a sweep and a trim sit beside the lease, out of the payload's view, never in the room: it is the job's, which
# may have made any name in it a link to a file of the node login.
_ct_sweep() {  # SLOT_SWEEP_SH at release: SB becomes what the slot holds after it, SW the bytes it removed (- unread)
  local plan="$CTT/.lease/$CTK.$WTN.plan" why= p= head= SA=- census=
  [ "${CTU:-0}" -gt 0 ] && [ "${CTV:-0}" -ge 2 ] && [ "${CTX:-0}" -gt 0 ] || return 0
  # At the hard cap the alternative is an empty slot. Keep the newest copy per retained
  # configuration plus this run and their dependencies. Decide before reading fingerprints:
  # a second census would mistake our own reads for Cargo's. The exit cap still applies.
  local keep=$CTU
  if [ "$CTG" -gt 0 ] && [ "$SB" != - ] && [ "$SB" -ge $((CTG * 1073741824)) ]; then keep=1; census="$CTT/.lease/$CTK.$WTN.census"; fi
  if [ -n "$CG" ] && [ -r "/sys/fs/cgroup$CG/cgroup.procs" ] && mapfile -t p 2>/dev/null < "/sys/fs/cgroup$CG/cgroup.procs" && [ -n "${p[0]:-}" ]; then
    why="the job's processes still run"
  elif [ -e "$CTT/.fab-keep" ] || [ -n "$(find "$WTS" -xdev -name .fab-keep -print -quit 2>/dev/null)" ]; then why="kept output"
  elif ! _sw_plan "$WTS" "$WTT" "$keep" "$CTV" "$CTX" "$plan" "" "$census"; then
    read -r head < "$plan" 2>/dev/null; why="${head#\# skip: }"; why="${why:-the plan did not finish}"
  fi
  if [ -n "$why" ]; then echo "fabd-node: warm target slot $WTN not swept at exit: $why"; rm -f -- "$plan"; return 0; fi
  read -r head < "$plan"
  _sw_apply "$WTS" "$plan" || echo "fabd-node: warm target slot $WTN not swept: a unit's directory leads out of the slot"; rm -f -- "$plan"
  SA=$(_ct_bytes "$WTS")
  if [ "$SA" != - ] && [ "$SB" != - ]; then SW=$((SB > SA ? SB - SA : 0)); else SW=-; fi
  echo "fabd-node: warm target slot $WTN swept at exit (node.warm_slot_keep_per_crate $CTU, node.gc_keep_generations $CTV, effective copies $keep): ${head#\# }; $SW bytes removed, $SA left"
  SB=$SA
}
_ct_trim() {  # the slot under $1 bytes, its cap: in this order what this run did not use, its incremental data
  # (which costs a later build only the time it saved) before its units, then what this run used, the same way (SLOT_SWEEP_SH
  # with a need); each least recently used first; 1 when they cannot meet it
  # The plan reads the units' last use from the sweep's census: reading the fingerprints for that plan made every unit read
  # as used just now.
  local plan="$CTT/.lease/$CTK.$WTN.plan" was=$SB pass= head= said= census="$CTT/.lease/$CTK.$WTN.census"
  for pass in cache idle spare spare spare older own all all all older-all; do  # a unit's files can be linked outside build/, so what went is measured, not summed
    case "$pass" in
      cache) _sw_cache "$WTS" $((SB - $1 + 1)) "$CTX" "$plan" || continue;;
      idle) _sw_incremental "$WTS" $((SB - $1 + 1)) "$CTX" "$plan" "${WTT:-0}" || continue;;
      own) _sw_incremental "$WTS" $((SB - $1 + 1)) "$CTX" "$plan" || continue;;
      older*) _sw_older "$WTS" $((SB - $1 + 1)) "$CTX" "$plan" "${pass#older}" || continue;;
      *) _sw_plan "$WTS" "${WTT:-0}" 0 0 "$CTX" "$plan" $((SB - $1 + 1)) "$census" "${pass#all}" || continue;;
    esac
    read -r head < "$plan"; said="${said:+$said; }${head#\# }"
    _sw_apply "$WTS" "$plan" || break; SB=$(_ct_bytes "$WTS")
    if [ "$SB" = - ]; then SW=-; OUT=-; break; fi
    [ "$SB" -ge "$1" ] || break
  done
  rm -f -- "$plan" "$census"
  if [ "$SB" = - ]; then echo "fabd-node: warm target slot $WTN trimmed at exit, unmeasured within ${CTX}s: $said"; return 0; fi
  [ "$SW" = - ] || SW=$((SW + was - SB))
  [ "$SB" -lt "$1" ] || return 1
  echo "fabd-node: warm target slot $WTN trimmed at exit: $((was - SB)) bytes removed, $SB left (under $CTS $CTG): $said"
}
# The checkout's times (node.warm_slot_stamp_mtimes): cargo trusts a unit while no input is newer than its last
# build, and a job's checkout is git archive's, every file at its commit's time. So a warm slot's checkout gives
# each file whose bytes, and each directory whose names, equal the slot's last checkout the time that checkout
# gave it, and every other entry a time after any build in the slot. Times are whole seconds (a uutils touch keeps
# no nanoseconds). The record, <lease>.stamps beside the lease and out of the payload's view, stands only when the
# slot's last holder wrote it and settled it at exit (each entry still its bytes and its time) on this same slot
# directory. Version 2: a slot written under version 1 may hold another tree's build output (SANDBOX_SH), so it is
# trusted once less.
_ct_scan() {  # $1: the checkout ($PWD) as "<f|d>\t<key>\t<time>\t<path>" (a file keyed by its sha256, a directory by its
  # names); 1 when an entry cannot be keyed: a link out of the checkout or to nothing (cargo reads its target's time, and
  # only a target in the checkout is keyed and stamped here), another type, or a name with a tab, newline or backslash.
  # Prunes ./.git so checkout git metadata is never hashed or timestamped.
  local nl=$'\n' tab=$'\t' bad
  bad=$(find . -mindepth 1 \( -path ./.git -prune \) -o \( \( ! -type f ! -type d ! -type l \) -o -name "*$nl*" -o -name "*$tab*" -o -name '*\\*' \) -print -quit 2>/dev/null) || return 1
  [ -z "$bad" ] || return 1
  bad=$(find . -path ./.git -prune -o -type l -exec realpath -e -- {} + 2>/dev/null) || return 1
  [ -z "$bad" ] || printf '%s\n' "$bad" | awk -v top="$(pwd -P)" 'index($0, top "/") != 1 && $0 != top { b = 1 } END { exit b }' || return 1
  find . -path ./.git -prune -o -type f -printf '%P\n' | LC_ALL=C sort | xargs -r -d '\n' sha256sum -- > "$1.sum" || return 1
  find . -path ./.git -prune -o -printf '%P\t%y\t%T@\t%l\n' | LC_ALL=C sort > "$1.list" || return 1
  awk -F '\t' -v OFS='\t' -v sums="$1.sum" '
    FILENAME == sums { S[substr($0, 67)] = substr($0, 1, 64); next }
    { p = $1; t = $3; if (t ~ /^[0-9]+\.?0*$/) sub(/\..*/, "", t)
      if (p == "") p = "."
      else { n = split(p, s, "/"); q = (n == 1) ? "." : substr(p, 1, length(p) - length(s[n]) - 1); K[q] = K[q] "/" s[n] }
      if (NF != 4) bad = 1
      else if ($2 == "f" && (p in S)) print "f", S[p], t, p
      else if ($2 == "d") D[p] = t
      else if ($2 == "l") print "l", $4, 0, p
      else bad = 1 }
    END { if (bad) exit 3; for (d in D) print "d", (d in K) ? K[d] : "/", D[d], d }' "$1.sum" "$1.list" > "$1" || return 1
  rm -f -- "$1.sum" "$1.list"
}
# What cargo never asks of a unit again, so no time can tell it: a vendored crate (any folder of crates that hold a
# .cargo-checksum.json, taken as it was whatever its files say), its own config files and the toolchain file. The entries of these in a
# record or scan $1, without their times.
_ct_fixed() {
  awk -F '\t' -v OFS='\t' 'NF != 4 || $1 == "d" { next }
    { E[++n] = $1 OFS $2 OFS $4; p[n] = $4 }
    $4 ~ /\/\.cargo-checksum\.json$/ { d = $4; sub(/\/[^\/]*$/, "", d); sub(/[^\/]*$/, "", d); if (d == "") { d = $4; sub(/[^\/]*$/, "", d) } V[d] = 1 }
    END { for (i = 1; i <= n; i++) { hit = p[i] ~ /(^|\/)(\.cargo\/config(\.toml)?|rust-toolchain(\.toml)?)$/
        for (d in V) if (index(p[i], d) == 1) hit = 1
        if (hit) print E[i] } }' "$1" | LC_ALL=C sort
}
_ct_stamp() {  # 0: this checkout's times are the slot's to trust; 1: they could not all be set, so it builds cold
  # Over a shared base (_CBR: its record) the record read is the base's, which nothing here writes, and M this job's own, scanned already.
  local M="${_CBM:-$CTT/.lease/$CTK.$WTN.stamps}" tab=$'\t' now ident h= ver= holder= at= id= state= prev=/dev/null why= stale= lo F nt i t counts
  local P="${_CBR:-$M}"
  now=$(( $(date +%s) + 1 )); ident=$(stat -c '%d:%i' -- "$WTS" 2>/dev/null) || ident=-
  if [ -f "$P" ] && read -r h ver holder at id state < "$P" 2>/dev/null; then
    if [ "$h $ver" != "fab-stamps 3" ]; then why="its record is another version's"
    elif [ -z "$WTH" ] || [ "$holder" != "$WTH" ]; then why="the slot's last holder (${WTH:-none}) did not write its record"
    elif [ "$state" != settled ]; then why="the last job on this slot never settled its checkout"
    elif [ "$id" != "$ident" ]; then why="the slot directory was replaced since"
    elif ! [ "$at" -lt "$now" ] 2>/dev/null; then why="the clock reads earlier than the last checkout"
    else prev=$P; fi
  else why="no earlier checkout on this slot"; fi
  local scanned=0
  if { [ -n "${_CBR:-}" ] && [ -s "$M.scan" ]; } || _ct_scan "$M.scan"; then
    scanned=1
    # A link reads its target's time, which says nothing of where it points: a link moved to an older file keeps none.
    if [ "$prev" != /dev/null ] && ! awk -F '\t' 'FILENAME == prev { if (FNR > 1 && $1 == "l") L[$2 "\t" $4] = 1; next }
        $1 == "l" && !(($2 "\t" $4) in L) { exit 1 }' prev="$prev" "$prev" "$M.scan"; then
      prev=/dev/null; why="a link points elsewhere since the last checkout"
    fi
  fi
  # Units built from other vendored crates, config or toolchain file go, and so do those no record speaks for where the
  # checkout has vendored crates. The record goes first: cut short here, the next job reads none and empties the rest.
  if [ -n "$(ls -A -- "$WTS" 2>/dev/null)" ]; then
    if [ "$scanned" = 0 ] || [ "$prev" = /dev/null ]; then
      [ -z "$(find . -path ./.git -prune -o -name .cargo-checksum.json -print -quit 2>/dev/null)" ] || stale="no record says which vendored crates it was built with${why:+ ($why)}"
    elif ! cmp -s <(_ct_fixed "$prev") <(_ct_fixed "$M.scan"); then
      stale="it was built with other vendored crates, cargo config or toolchain file"
    fi
  fi
  if [ -n "${_CBR:-}" ] && { [ "$scanned" = 0 ] || [ -n "$stale" ] || [ "$prev" = /dev/null ]; }; then rm -f -- "$M" "$M".*; return 1; fi
  if [ -n "$stale" ]; then
    prev=/dev/null; rm -f -- "$M"
    if [ -e "$CTT/.fab-keep" ] || [ -n "$(find "$WTS" -xdev -name .fab-keep -print -quit 2>/dev/null)" ] ||
       ! find "$WTS" -xdev -mindepth 1 -maxdepth 1 -exec rm -rf --one-file-system -- {} + 2>/dev/null; then
      echo "fabd-node: warm target slot $WTN is not used: $stale, and it could not be emptied"; rm -f -- "$M".*; return 1
    fi
    WTL=0; why=$stale; [ ! -f "$CTT/.lease/$CTK.$WTN" ] || printf '%s\n' "$ATT" > "$CTT/.lease/$CTK.$WTN"; echo "fabd-node: warm target slot $WTN emptied: $stale; cargo takes such a unit as it was"
  fi
  if [ "$scanned" = 0 ]; then
    rm -f -- "$M" "$M".*
    find . -path ./.git -prune -o ! -type l -exec touch -c -m -d "@$now" -- {} + || return 1
    echo "fabd-node: checkout times: none kept (an entry no record can key: a link out of the checkout or to nothing, another type or an odd name); every one reads $now"
  else
    # Kept: an entry the slot's last checkout had with these bytes (a directory: these names) at a time before that checkout.
    awk -F '\t' -v OFS='\t' -v now="$now" -v pat="$at" -v prev="$prev" -v back="$M.back" -v fresh="$M.now" -v cnt="$M.count" '
      FILENAME == prev { if (FNR > 1 && NF == 4 && $3 ~ /^[0-9]+$/) P[$1 OFS $2 OFS $4] = $3; next }
      { k = $1 OFS $2 OFS $4; m++; K[m] = $1; B[m] = $2; N[m] = $4; T[m] = $3; if ($1 == "l") next
        T[m] = ((k in P) && P[k] + 0 <= pat + 0 && P[k] + 0 < now + 0) ? P[k] : now; if ($1 == "f") I[$4] = m }
      # The file of a module is x.rs or x/mod.rs, and rustc refuses both; cargo looks only at the one it read last time, so the
      # older of the two gets the time of the other and is read again.
      END { for (i = 1; i <= m; i++) if (K[i] == "f" && N[i] ~ /\/mod\.rs$/) { p = N[i]; sub(/\/mod\.rs$/, ".rs", p); if (p in I) { j = I[p]; if (T[i] + 0 < T[j] + 0) T[i] = T[j]; else T[j] = T[i] } }
        for (i = 1; i <= m; i++) { if (K[i] != "l") { n[K[i]]++; if (T[i] + 0 < now + 0) { kept[K[i]]++; print T[i] OFS N[i] > back } else print N[i] > fresh }
          print K[i], B[i], T[i], N[i] }
        printf "%d %d %d %d\n", kept["f"], n["f"], kept["d"], n["d"] > cnt; close(back); close(fresh) }' "$prev" "$M.scan" > "$M.new" || { rm -f -- "$M" "$M".*; return 1; }
    : >> "$M.back"; : >> "$M.now"
    # Many kept times cost a touch each: a time older than every file in the slot moves to the oldest kept one, which no
    # build there can tell apart (every build in it is newer than both).
    nt=$(cut -f1 -- "$M.back" | LC_ALL=C sort -u | wc -l)
    if [ "$nt" -gt "$CT_STAMP_TIMES" ]; then
      F=$(find "$WTS" -xdev -type f -printf '%T@\n' 2>/dev/null | awk -v now="$now" 'NR == 1 || $1 + 0 < m { m = $1 + 0 } END { if (NR) printf "%d\n", m; else print now }')
      lo=$(cut -f1 -- "$M.back" | LC_ALL=C awk 'NR == 1 || $1 + 0 < m { m = $1 + 0; v = $1 } END { if (NR) print v }')
      awk -F '\t' -v OFS='\t' -v F="$F" -v lo="$lo" '$1 + 0 < F + 0 { $1 = lo } 1' "$M.back" > "$M.back2" && mv -f -- "$M.back2" "$M.back"
      awk -F '\t' -v OFS='\t' -v F="$F" -v lo="$lo" '$1 != "l" && $3 + 0 < F + 0 && $3 != now { $3 = lo } 1' now="$now" "$M.new" > "$M.new2" && mv -f -- "$M.new2" "$M.new"
    fi
    # The record goes first, open: a job cut short before it settles leaves one the next job trusts nothing of.
    { printf 'fab-stamps 3 %s %s %s open\n' "$ATT" "$now" "$ident"; cat -- "$M.new"; } > "$M.tmp" && mv -f -- "$M.tmp" "$M" || { rm -f -- "$M" "$M".*; return 1; }
    # Touch each entry once: changed/new entries to @$now and unchanged entries to their kept @$t (avoids dirtying ~13k inodes twice).
    if [ -s "$M.now" ] && ! xargs -r -d '\n' -a "$M.now" touch -c -m -d "@$now" --; then rm -f -- "$M" "$M".*; return 1; fi
    LC_ALL=C sort -t "$tab" -k1,1 -- "$M.back" | awk -F '\t' -v d="$M.t" '$1 != last { if (f) close(f); i++; last = $1; f = d "." i; print $1 > (d ".times") } { print $2 > f }'
    i=0
    if [ -f "$M.t.times" ]; then
      while read -r t; do
        i=$((i + 1)); xargs -r -d '\n' -a "$M.t.$i" touch -c -m -d "@$t" -- || { rm -f -- "$M" "$M".*; return 1; }
      done < "$M.t.times"
    fi
    read -r counts < "$M.count"; set -- $counts
    echo "fabd-node: checkout times: $1 of $2 files and $3 of $4 directories unchanged since warm target slot $WTN's last checkout keep its times, the rest read $now${why:+; none kept: $why}"
    rm -f -- "$M".scan* "$M".new* "$M".back* "$M.now" "$M.count" "$M.tmp" "$M".t.*
    WTM=$M
  fi
  # Every build starts after $now, so a file at $now reads older than this job's own builds.
  for i in 1 2 3 4 5 6 7 8 9 10 11 12; do [ "$(date +%s)" -ge "$now" ] && break; sleep 0.25; done
  return 0
}
_ct_settle() {  # at exit: the record keeps the entries whose bytes and time are still what the stamp gave them
  local p= h ver holder at id state left=$(( ${_CT_SETTLE_S:-0} * 5 ))
  [ -n "$WTM" ] || return 0
  # What the command left running (a test's server on its way out) gets $_CT_SETTLE_S s to end; nothing is signalled.
  while [ -n "$CG" ] && [ -r "/sys/fs/cgroup$CG/cgroup.procs" ] && mapfile -t p 2>/dev/null < "/sys/fs/cgroup$CG/cgroup.procs" && [ -n "${p[0]:-}" ]; do
    if [ "$left" -le 0 ]; then
      echo "fabd-node: checkout times not settled: the job's processes still run ${_CT_SETTLE_S:-0}s after its command, so the next job on warm target slot $WTN trusts none"; return 0
    fi
    left=$((left - 1)); p=; sleep 0.2
  done
  if ! read -r h ver holder at id state < "$WTM" 2>/dev/null || [ "$h $ver $holder" != "fab-stamps 3 $ATT" ]; then
    echo "fabd-node: checkout times not settled: $WTM does not read as this job's record, so the next job on warm target slot $WTN trusts none"; return 0
  fi
  if ! ( cd -- "$WDIR" && _ct_scan "$WTM.scan" ); then
    rm -f -- "$WTM".scan*; echo "fabd-node: checkout times not settled: the checkout no longer scans, so the next job on warm target slot $WTN trusts none"; return 0
  fi
  { printf 'fab-stamps 3 %s %s %s settled\n' "$ATT" "$at" "$id"
    awk -F '\t' 'FILENAME != rec { S[$0] = 1; next } FNR > 1 && ($0 in S)' rec="$WTM" "$WTM.scan" "$WTM"; } > "$WTM.tmp" && mv -f -- "$WTM.tmp" "$WTM"
  rm -f -- "$WTM".scan* "$WTM.tmp"
}
_collect_artifacts() {
  [ -n "$ART" ] || return 0
  (
    export LC_ALL=C
    shopt -s dotglob nullglob
    shopt -u patsub_replacement 2>/dev/null || true
    local wd="${WDIR:-$PWD}" ct="${CARGO_TARGET_DIR:-}" out_dir="$_OUT/$ATT" d _JB="${_JB:-}" _JBM="${_JBM:-}"
    case "$_JB" in ''|*[!0-9]*) _JB=;; esac
    local _rc="${RC:-0}" _end=green _check_kept=0
    case "$_rc" in ''|*[!0-9]*) _rc=1;; esac
    if [ -n "${_LOG:-}" ] && [ -e "$_LOG/$ATT.kill-intent" ]; then
      _end=cancelled
    elif [ "$_rc" -ne 0 ]; then
      _end=failed
    fi
    # With no checkout this shell stands in the node login's home, which a sandboxed job never sees: its room, then.
    [ -z "$_BOXED" ] || [ -n "$WDIR" ] || wd=$SCRATCH
    # The submitter's own CARGO_TARGET_DIR, only inside this job's room.
    [ -n "$ct" ] || [ -z "${_JV[CARGO_TARGET_DIR]-}" ] || ! [ -d "${_JV[CARGO_TARGET_DIR]}" ] || ! _fab_ours "${_JV[CARGO_TARGET_DIR]}" || ct=${_JV[CARGO_TARGET_DIR]}
    if [ -n "$_BOXED" ]; then
      for d in wd ct; do
        [ -n "${!d}" ] || continue
        _fab_ours "${!d}" || { echo "fabd-node: artifacts refused: ${!d} now leads out of this job's room"; exit 1; }
        printf -v "$d" %s "$_OURS"
      done
    fi
    local cap="${ART_CAP:-1879048192}" total=0 _art_err=""
    case "$cap" in ''|*[!0-9]*) cap=1879048192;; esac
    [ "$cap" -ge 1 ] || cap=1
    mkdir -p -m 700 -- "$out_dir" || exit 1
    # Held shared until the manifest stands: node gc removes output only under this directory's exclusive lock.
    local _alk; { exec {_alk}<"$out_dir" && "${_GH_LOCK:-false}" -s -w 60 "$_alk"; } 2>/dev/null || echo "fabd-node: artifacts: $out_dir is not locked while they are collected"
    local tree_dir="$out_dir/tree"
    local -a _fkeys=() _fvals=() _ekeys=() _evals=()

    _art_json_str() {
      local s="$1"
      s="${s//\\/\\\\}"
      s="${s//\"/\\\"}"
      s="${s//$'\t'/\\t}"
      s="${s//$'\n'/\\n}"
      s="${s//$'\r'/\\r}"
      s="${s//$'\b'/\\b}"
      s="${s//$'\f'/\\f}"
      if [[ "$s" == *[$'\x01'-$'\x1f']* ]]; then
        local out="" i len="${#s}" ch ord hex
        for ((i = 0; i < len; i++)); do
          ch="${s:i:1}"
          if [[ "$ch" == [$'\x01'-$'\x1f'] ]]; then
            printf -v ord '%d' "'$ch"
            printf -v hex '\\u%04x' "$ord"
            out+="$hex"
          else
            out+="$ch"
          fi
        done
        s="$out"
      fi
      printf '"%s"' "$s"
    }

    _art_rm_safe() {
      local p="$1"
      [ -e "$p" ] || [ -L "$p" ] || return 0
      if [ -d "$p" ] && [ ! -L "$p" ]; then
        find "$p" -type d -exec chmod u+rwx -- {} + 2>/dev/null || true
        rm -rf -- "$p" 2>/dev/null || true
      else
        rm -f -- "$p" 2>/dev/null || true
      fi
    }

    _art_within() {
      local p="$1" r="$2"
      [ "$p" = "$r" ] && return 0
      if [ "$r" = "/" ]; then case "$p" in /*) return 0;; esac; return 1; fi
      case "$p" in "$r"/*) return 0;; esac
      return 1
    }

    _art_rel_escapes() {
      local s="${1//\\//}/" depth=0 part
      while [ -n "$s" ]; do
        part="${s%%/*}"
        s="${s#*/}"
        case "$part" in
          ''|.) ;;
          ..) depth=$((depth - 1)); [ "$depth" -lt 0 ] && return 0;;
          *) depth=$((depth + 1));;
        esac
      done
      return 1
    }

    _art_written_since() {
      local p="$1" mt=
      [ -n "$_JB" ] || return 1
      mt=$(stat -c '%Y' -- "$p" 2>/dev/null) || return 1
      case "$mt" in ''|*[!0-9]*) return 1;; esac
      [ "$mt" -gt "$_JB" ] && return 0
      [ "$mt" -lt "$_JB" ] && return 1
      [ -z "$_JBM" ] || [ ! -e "$_JBM" ] || ! [ "$p" -ot "$_JBM" ]
    }

    _art_kept_older_err() {
      if [ "$_end" = cancelled ]; then
        _art_err="older file from an earlier build in the kept build folder; this job was cancelled and did not write it"
      else
        _art_err="older file from an earlier build in the kept build folder; this job failed (exit $_rc) and did not write it"
      fi
    }

    _art_copy_file() {  # $4 the root it is read inside
      local src="$1" dst="$2" rel="$3" root="$4" sz sz2 rem mode sha; local -a rcs
      if [ "$_check_kept" = 1 ] && ! _art_written_since "$src"; then
        _art_kept_older_err; return 1
      fi
      [ -r "$src" ] || { _art_err="PermissionError: cannot read $rel"; return 1; }
      read -r sz mode < <(stat -c '%s %a' -- "$src" 2>/dev/null) || { _art_err="OSError: stat failed on $rel"; return 1; }
      case "$sz" in ''|*[!0-9]*) _art_err="OSError: invalid size on $rel"; return 1;; esac
      case "$mode" in ''|*[!0-7]*) mode=600;; esac
      if [ "$sz" -gt "$((cap - total))" ]; then
        _art_err="ValueError: artifact exceeds size cap"; return 1
      fi
      mkdir -p -m 700 -- "${dst%/*}" || { _art_err="OSError: mkdir failed"; return 1; }
      rem=$((cap - total))
      _fab_read "$src" "$root" | head -c "$((rem + 1))" > "$dst" 2>/dev/null; rcs=("${PIPESTATUS[@]}")
      sz2=$(stat -c '%s' -- "$dst" 2>/dev/null) || { _art_err="OSError: stat failed on $rel"; return 1; }
      if [ "$sz2" -gt "$rem" ]; then
        _art_err="ValueError: artifact exceeds size cap"; return 1
      fi
      [ "${rcs[*]}" = "0 0" ] || { _art_err="OSError: copy failed on $rel"; return 1; }
      total=$((total + sz2))
      sha=$(sha256sum < "$dst" 2>/dev/null) || { _art_err="OSError: sha256sum failed on $rel"; return 1; }
      sha="${sha%% *}"
      printf -v mode '%o' $(( (8#$mode & 8#777) | 8#600 ))
      chmod -- "$mode" "$dst" || { _art_err="OSError: chmod failed on $rel"; return 1; }
      _fkeys+=("$rel")
      _fvals+=("$sha")
    }

    _art_copy_entry() {
      local rroot="$1" src="$2" dst="$3" rel="$4"
      if [ -L "$src" ]; then
        local tgt resolved parent joined
        tgt=$(readlink -- "$src" 2>/dev/null) || { _art_err="OSError: readlink failed"; return 1; }
        case "$tgt" in /*) _art_err="ValueError: symlink leaves its root"; return 1;; esac
        resolved=$(realpath -m -- "$src" 2>/dev/null) || { _art_err="OSError: cannot resolve symlink"; return 1; }
        if ! _art_within "$resolved" "$rroot"; then
          _art_err="ValueError: symlink leaves its root"; return 1
        fi
        if [ "$_check_kept" = 1 ] && { [ ! -e "$resolved" ] || ! _art_written_since "$resolved"; }; then
          _art_kept_older_err; return 1
        fi
        case "$rel" in */*) parent="${rel%/*}"; joined="$parent/$tgt";; *) joined="$tgt";; esac
        if _art_rel_escapes "$joined"; then
          _art_err="ValueError: symlink leaves artifact tree"; return 1
        fi
        mkdir -p -m 700 -- "${dst%/*}" || { _art_err="OSError: mkdir failed"; return 1; }
        ln -s -- "$tgt" "$dst" || { _art_err="OSError: symlink failed"; return 1; }
      elif [ -d "$src" ]; then
        [ -r "$src" ] && [ -x "$src" ] || { _art_err="PermissionError: cannot read directory $rel"; return 1; }
        mkdir -p -m 700 -- "$dst" || { _art_err="OSError: mkdir failed"; return 1; }
        local child name _any=0
        for child in "$src"/*; do
          _any=1
          name="${child##*/}"
          _art_copy_entry "$rroot" "$child" "$dst/$name" "$rel/$name" || return 1
        done
        if [ "$_check_kept" = 1 ] && [ "$_any" = 0 ] && ! _art_written_since "$src"; then
          _art_kept_older_err; return 1
        fi
      elif [ -f "$src" ]; then
        _art_copy_file "$src" "$dst" "$rel" "$rroot" || return 1
      else
        _art_err="ValueError: not a regular file or directory"; return 1
      fi
    }

    local _sel _root _cand _dst _rroot _rsrc _fmark _tmark _pd
    while IFS= read -r _sel || [ -n "$_sel" ]; do
      [ -n "$_sel" ] || continue
      case "$_sel" in
        /*|*/|*'//'*|*'*'*|*'?'*|*'['*|*']'*|*'{'*|*'}'*|.|..|./*|*/.|*/./*|../*|*/..|*/../*)
          _ekeys+=("$_sel"); _evals+=("ValueError: invalid artifact selector"); continue;;
      esac
      _check_kept=0
      if [ -n "$ct" ] && { [ "$_sel" = "target" ] || [ "${_sel#target/}" != "$_sel" ]; }; then
        _root="$ct"
        if [ "$_sel" = "target" ]; then _cand="$ct"; else _cand="$ct/${_sel#target/}"; fi
        if [ ! -e "$_cand" ] && [ ! -L "$_cand" ]; then
          _root="$wd"
          _cand="$wd/${_sel}"
        elif [ -e "$wd/${_sel}" ] || [ -L "$wd/${_sel}" ]; then
          if _art_written_since "$wd/${_sel}" && ! _art_written_since "$_cand"; then
            _root="$wd"
            _cand="$wd/${_sel}"
            printf 'fabd-node: artifact %s: taken from the job'\''s own target/, written since this job began; the build folder holds an older file of the same name\n' "$_sel"
          elif [ "$_end" = green ] || _art_written_since "$_cand"; then
            printf 'fabd-node: artifact %s: taken from the build folder, which also holds the job'\''s own target/\n' "$_sel"
          fi
        fi
        [ "$_root" != "$ct" ] || [ "${CUST:-}" = cold-room ] || [ "$_end" = green ] || _check_kept=1
      elif [ "$_sel" = "worktree" ] || [ "${_sel#worktree/}" != "$_sel" ]; then
        _root="$wd"
        if [ "$_sel" = "worktree" ]; then _cand="$wd"; else _cand="$wd/${_sel#worktree/}"; fi
      else
        _root="$wd"
        _cand="$wd/$_sel"
      fi
      _dst="$tree_dir/$_sel"
      _art_err=""
      _fmark="${#_fkeys[@]}"
      _tmark="$total"
      if [ -e "$_dst" ] || [ -L "$_dst" ]; then
        _art_err="ValueError: overlapping artifact selector $_sel"
      elif [ ! -e "$_cand" ] && [ ! -L "$_cand" ]; then
        _art_err="FileNotFoundError: $_sel is not in the job's checkout. The job must write it there (its working folder at the start), not into FAB_INPUT_DIR"
      elif ! _rroot=$(realpath -e -- "$_root" 2>/dev/null); then
        _art_err="FileNotFoundError: $_sel"
      elif [ -n "$_BOXED" ] && [ "$_rroot" != "$_root" ]; then
        _art_err="ValueError: $_sel leaves its root"
      elif ! _rsrc=$(realpath -m -- "$_cand" 2>/dev/null); then
        _art_err="OSError: cannot resolve $_sel"
      elif ! _art_within "$_rsrc" "$_rroot"; then
        _art_err="ValueError: $_sel leaves its root"
      elif [ ! -e "$_rsrc" ]; then
        _art_err="FileNotFoundError: $_sel"
      else
        _art_copy_entry "$_rroot" "$_rsrc" "$_dst" "$_sel" || true
      fi
      if [ -n "$_art_err" ]; then
        _art_rm_safe "$_dst"
        _pd="${_dst%/*}"
        while [ "$_pd" != "$tree_dir" ] && [ "$_pd" != "$out_dir" ] && [ "$_pd" != "/" ] && rmdir -- "$_pd" 2>/dev/null; do
          _pd="${_pd%/*}"
        done
        _fkeys=("${_fkeys[@]:0:_fmark}")
        _fvals=("${_fvals[@]:0:_fmark}")
        total="$_tmark"
        _ekeys+=("$_sel")
        _evals+=("$_art_err")
        printf 'fabd-node: artifact %s failed: %s\n' "$_sel" "$_art_err"
      fi
    done <<< "$ART"
    rmdir -- "$tree_dir" 2>/dev/null || true

    local _libc _libc_json
    _libc=$(getconf GNU_LIBC_VERSION 2>/dev/null || true)
    if [ "${#_libc}" -le 80 ] && [[ "$_libc" =~ ^glibc\ [0-9]+(\.[0-9]+)+$ ]]; then
      _libc_json=$(printf '{"status":"known","identity":%s}' "$(_art_json_str "$_libc")")
    elif ! command -v getconf >/dev/null 2>&1; then
      _libc_json='{"status":"unsupported"}'
    else
      _libc_json='{"status":"unknown"}'
    fi

    # Whose output this is, for node gc's lines.
    printf '%s\n' "$RKEY" > "$out_dir/.fab-project" || exit 1
    local _tmp="$out_dir/.fabd-artifacts.json.tmp.$$" _i _n
    {
      printf '{"attempt_id":'; _art_json_str "$ATT"
      printf ',"build_host_libc":%s' "$_libc_json"
      printf ',"failed":{'
      _n="${#_ekeys[@]}"
      for ((_i = 0; _i < _n; _i++)); do
        [ "$_i" -gt 0 ] && printf ','
        _art_json_str "${_ekeys[_i]}"; printf ':'; _art_json_str "${_evals[_i]}"
      done
      printf '},"files":{'
      _n="${#_fkeys[@]}"
      for ((_i = 0; _i < _n; _i++)); do
        [ "$_i" -gt 0 ] && printf ','
        _art_json_str "${_fkeys[_i]}"; printf ':'; _art_json_str "${_fvals[_i]}"
      done
      printf '},"job_id":'; _art_json_str "$JID"
      printf ',"v":1}\n'
    } > "$_tmp" && mv -f -- "$_tmp" "$out_dir/.fabd-artifacts.json" || exit 1
    [ "${#_ekeys[@]}" -eq 0 ]
  )
}
_fab_tmp_end() {  # $1 the job's exit code: .tmpuse "<most bytes held> <size> <1 when it filled>", and a RAM tmp that filled named
  # in the job's log. The sampler reads it once a second; a fill between two reads shows only as the job's own failed write,
  # and that write is the RAM tmp's when the line carrying the words names this job's tmp and the disk its scratch is on has
  # that much room. The words alone say nothing: a test that prints them to state what it expected, and a write that failed
  # on a place with room, would each be read as a full tmp and hold the kind off RAM for job.tmp_ram_full_hold_s.
  local P= SZ=$((_TMP_MB * 1048576)) F=0 AV= HOW= T=${TMPDIR:-$SCRATCH/tmp}
  [ "$_TMP_MB" -gt 0 ] || return 0
  [ -r "$_LOG/$ATT.tmpuse" ] && read -r -n 40 P AV < "$_LOG/$ATT.tmpuse" 2>/dev/null
  case "$P" in ''|*[!0-9]*) P=0;; esac
  if [ $((P / 1048576 * 100)) -ge $((_TMP_MB * 95)) ]; then F=1; HOW="it held $((P / 1048576)) MB"
  elif [ "$1" != 0 ] && [ -n "$T" ] && tail -c 65536 -- "$_LOG/$ATT.log" 2>/dev/null | grep -aE 'No space left on device|Bus error|SIGBUS' | grep -aqF -- "$T"; then
    AV=$(df -Pk -- "$SCRATCH" 2>/dev/null | awk 'NR == 2 {print $4}')
    case "$AV" in ''|*[!0-9]*) ;; *) [ $((AV / 1024)) -ge "$_TMP_MB" ] && { F=1; HOW="a write of the job found no space while its disk had $((AV / 1024)) MB free"; };; esac
  fi
  [ "$F" = 1 ] && echo "fabd-node: this job's RAM tmp (TMPDIR, $_TMP_MB MB) filled: $HOW. Its kind's next runs get their tmp on disk (job.tmp_ram_full_hold_s)."
  printf '%s %s %s\n' "$P" "$SZ" "$F" > "$_LOG/$ATT.tmpuse"
}
_fab_target_ram_end() {  # $1 the job's exit code: .targetramfull (<1=df>=95%, 2=log ENOSPC/SIGBUS>) and empty the full slot
  local F=0 PCT=0 HOW= D="$_NR/hot/target-ram" WHAT="warm target in RAM (${WTS:-$_NR/hot/target-ram})" NEXT="$_NR/hot/target"
  [ "${LAM:-0}" != 1 ] || { D=$LAR; WHAT="this job's own layer in memory ($LAR)"; NEXT="a layer on this node's disk"; [ -z "$PKG" ] || NEXT="an install of its own"; }
  { [ "${_TRAM_USED:-0}" = 1 ] || [ "${LAM:-0}" = 1 ]; } && [ "$1" != 0 ] && [ ! -e "$_LOG/$ATT.kill-intent" ] || return 0
  PCT=$(df -Pk -- "$D" 2>/dev/null | awk 'NR==2 && $2 ~ /^[0-9]+$/ && $3 ~ /^[0-9]+$/ && $2 > 0 { printf "%d\n", int($3 * 100 / $2) }')
  case "$PCT" in ''|*[!0-9]*) PCT=0;; esac
  if [ "$PCT" -ge 95 ]; then F=1; HOW="its memory reached ${PCT}% full"
  elif [ "${LAM:-0}" != 1 ] && tail -c 65536 -- "$_LOG/$ATT.log" 2>/dev/null | grep -aqiE 'No space left on device|\bENOSPC\b|Bus error|\bSIGBUS\b|signal:? 7'; then
    F=2; HOW="build log reported no space left on device"
  fi
  [ "$F" != 0 ] || return 0
  echo "fabd-node: $WHAT filled mid-build ($HOW); falling back to $NEXT"
  printf '%s\n' "$F" > "${_RUN:-$_LOG}/$ATT.targetramfull"
  if [ -n "${WTS:-}" ] && [ -d "$WTS" ] && [ ! -L "$WTS" ] && [ ! -e "$CTT/.fab-keep" ] && [ -z "$(find "$WTS" -xdev -name .fab-keep -print -quit 2>/dev/null)" ]; then
    find "$WTS" -xdev -mindepth 1 -maxdepth 1 -exec rm -rf --one-file-system -- {} + 2>/dev/null || true
  fi
}
_fab_file_too_large_end() {  # $1 the job's exit code: one line in its log when a write over the per-file cap (_fab_scratch_cap's
  case "${1:-}" in ''|*[!0-9]*) return 0;; esac
  [ "$1" -eq 0 ] && return 0
  case "${_FSCAP:-}" in ''|*[!0-9]*) return 0;; esac  # no cap was set: nothing of fab's to name
  [ "$_FSCAP" -eq 0 ] && return 0
  tail -n 200 -- "$_LOG/$ATT.log" 2>/dev/null | grep -aqE 'File too large|Errno 27' || return 0
  echo "fab: one file in this job may reach $((_FSCAP / 1048576)) GB here (${_FSCAPWHY:-the cap this job is held to}); a sparse image counts by its full length. Ask for more with --scratch-gb G"
}
_fab_hot_disk() {  # "<free> <size>" bytes of the disk this job built on, the fuller of its hot store's and its room's: what .hotdisk
  # holds and fabd needs to see under node.min_free_gb before it moves a job that says its disk was full
  df -Pk -- "$_NR/hot" "$SCRATCH" 2>/dev/null | awk 'NR > 1 && (A == "" || $4 < A) {A = $4; S = $2} END {if (A != "" && A < 0) A = 0; if (A != "") printf "%.0f %.0f\n", A * 1024, S * 1024}'
}
_fab_oom_count() {  # $1 a cgroup: V, how often its own memory limit was met with nothing left to reclaim; $2 set: or one below it
  local K X F="$1/memory.events.local"
  [ -z "${2:-}" ] || F="$1/memory.events"
  V=; [ -r "$F" ] || return 1
  while read -r K X; do [ "$K" != oom ] || V=$X; done 2>/dev/null < "$F"  # to its end, as _fab_cost reads cpu.stat
  case "$V" in ''|*[!0-9]*) V=; return 1;; esac
}
_fab_oom_base() {  # _OOM0: each cgroup above the job's scope and its count, before the job has run; _OOMB: the slice's with all below it
  local G= D TOP="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}" V
  _OOM0=(); [ -r "$_LOG/$ATT.cgroup" ] && read -r G < "$_LOG/$ATT.cgroup" 2>/dev/null
  D=${G%/*}; _fab_oom_count "$D" below || :; _OOMB=$V
  while [ "${#D}" -gt "${#TOP}" ]; do _fab_oom_count "$D" && _OOM0+=("$V $D"); D=${D%/*}; done
}
_fab_oom_end() {  # $1 the job's exit code: .oomkill and a line in its log when the kernel killed a process of it for memory
  # systemd ends a scope one process of which was killed so, and keeps that as its Result after the scope's cgroup is gone.
  # Its word is about this scope alone: a kill beside the job, in the same slice, says nothing of why this job failed.
  local S= N=0 G= D U= UB=0 LIM= MAX= HELD= T= V X K P TOP="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}"
  [ "$1" != 0 ] && [ -n "$UNIT${_JC:-}" ] || return 0
  if [ -n "$UNIT" ]; then
    while S=$(systemctl --user show -p ActiveState -p Result -p MemoryPeak "$UNIT.scope" 2>/dev/null); do
      case "$S" in *ActiveState=active*|*ActiveState=deactivating*) ;; *) break;; esac
      N=$((N + 1)); [ "$N" -lt 10 ] || break; _fab_nap 0.1
    done
  else  # a cgroup made by hand: its own count of kills is the word systemd's Result would be
    while read -r K V; do [ "$K" != oom_kill ] || [ "$V" = 0 ] || S=Result=oom-kill; done 2>/dev/null < "$_JC/memory.events"
    # This fresh leaf still exists. Its local OOM counter cannot include a neighbour or race the baseline.
    if _fab_oom_count "$_JC" && [ "$V" -gt 0 ] && read -r MAX < "$_JC/memory.max" && [ "$MAX" != max ]; then LIM=job; fi
  fi
  case "$S" in *Result=oom-kill*) ;; *) return 0;; esac
  [ -r "$_LOG/$ATT.cgroup" ] && read -r G < "$_LOG/$ATT.cgroup" 2>/dev/null
  for X in ${_OOM0[@]+"${_OOM0[@]}"}; do
    [ -z "$LIM" ] || break
    D=${X#* }; _fab_oom_count "$D" && [ "$V" -gt "${X%% *}" ] && { LIM=${D##*/}; read -r MAX 2>/dev/null < "$D/memory.max"; break; }
  done
  if [ -z "$LIM" ]; then
    LIM=box; while read -r K V X; do [ "$K" = MemTotal: ] && { MAX=$((V * 1024)); break; }; done < "${FABD_PROC_ROOT:-/proc}/meminfo"
    # Its own limit only when one below its slice was met since the start, and its peak, where systemd kept one, came near
    # it: a box out of memory raises no such count, and a job with a limit of its own is then as little to blame as any.
    case ",$PROPS," in *,MemoryMax=[0-9]*)
      X=${PROPS##*MemoryMax=}; X=${X%%,*}; P=${S##*MemoryPeak=}; P=${P%%[!0-9]*}
      [ -n "$_OOMB" ] && _fab_oom_count "${G%/*}" below && [ "$V" -gt "$_OOMB" ] && [ "$((${P:-$X} / 10))" -ge "$((X / 100 * 9))" ] && { LIM=job; MAX=$X; };;
    esac
  fi
  case "$MAX" in ''|*[!0-9]*) MAX=0;; esac
  [ -r "${_RUN:-$_LOG}/$ATT.memjob" ] && read -r HELD X < "${_RUN:-$_LOG}/$ATT.memjob" 2>/dev/null
  [ -r "$_LOG/$ATT.tmpuse" ] && read -r T X < "$_LOG/$ATT.tmpuse" 2>/dev/null
  case "$HELD" in ''|*[!0-9]*) HELD=0;; esac; case "$T" in ''|*[!0-9]*) T=0;; esac
  HELD=$((HELD + T)); U=this-job; UB=$HELD
  if [ "$LIM" != job ]; then
    # Every service and scope beside it, and another login's slice whole. What it is read at is the moment after the kill.
    for D in "$TOP"/system.slice/*.{service,scope} "$TOP"/user.slice/user-*.slice "${G%%.service/*}.service"/{*.service,*.slice/*.service,*.slice/*.scope,*.slice/*.slice/*.scope}; do
      [ -r "$D/memory.current" ] && [ "$D" != "$G" ] || continue
      case "$G/" in "$D"/*) continue;; esac
      read -r V 2>/dev/null < "$D/memory.current"; case "$V" in ''|*[!0-9]*) continue;; esac
      [ "$V" -gt "$UB" ] && { UB=$V; U=${D##*/}; }
    done
  fi
  U=${U//[!A-Za-z0-9@._-]/_}; LIM=${LIM//[!A-Za-z0-9@._-]/_}
  printf '%s %s %s %s %s\n' "$LIM" "$MAX" "${U:0:200}" "$UB" "$HELD" > "${_RUN:-$_LOG}/$ATT.oomkill"
  if [ "$LIM" = job ]; then
    echo "fabd-node: the kernel killed a process of this job for want of memory: held to its own limit of $((MAX >> 20)) MiB. If it needs more, request --memory-gb G within the node and isolation limits."
  else
    echo "fabd-node: the kernel killed a process of this job for want of memory: $LIM met its limit of $((MAX >> 20)) MB. The biggest user was $U with $((UB >> 20)) MB; this job held $((HELD >> 20)) MB at most."
  fi
}
_fab_pids_end() {  # .pidsmax "<limit> <events>" and a log line when the job's cgroup refused tasks (pids.events max > 0)
  local G= PM=0 K= V= F= LIM="${_TM_EFF:-0}"
  [ -r "${_RUN:-$_LOG}/$ATT.pids" ] && read -r F < "${_RUN:-$_LOG}/$ATT.pids" 2>/dev/null
  case "$F" in ''|*[!0-9]*) F=0;; esac
  PM=$F
  [ -r "$_LOG/$ATT.cgroup" ] && read -r G < "$_LOG/$ATT.cgroup" 2>/dev/null
  if [ -n "$G" ] && [ -r "$G/pids.events" ]; then
    while read -r K V; do
      [ "$K" != max ] || { case "$V" in ''|*[!0-9]*) ;; *) [ "$V" -le "$PM" ] || PM=$V;; esac; }
    done 2>/dev/null < "$G/pids.events"
    if [ "$LIM" = 0 ] || [ "$LIM" = infinity ]; then
      if [ -r "$G/pids.max" ]; then
        read -r K < "$G/pids.max" 2>/dev/null
        case "$K" in ''|*[!0-9]*) ;; *) LIM=$K;; esac
      fi
    fi
  fi
  [ "$PM" -gt 0 ] || return 0
  case "$LIM" in ''|*[!0-9]*) LIM=0;; esac
  printf '%s %s\n' "$LIM" "$PM" > "${_RUN:-$_LOG}/$ATT.pidsmax"
  if [ "$LIM" -gt 0 ]; then
    echo "fabd-node: this job met its task bound of $LIM (job.tasks_max, more by a thirty-second of it for each core past 32; pids.events max $PM): new processes or threads were refused."
  else
    echo "fabd-node: this job met its task bound (job.tasks_max; pids.events max $PM): new processes or threads were refused."
  fi
}
_fab_resources() {  # $1 the scratch reading: .resources "<memory> <scratch>", the memory the sampler's peak (.memjob) once
  # it read the job _MJ_MIN times, else "-"; with containers, the most the job and they held at once (.boxpeak)
  local P= N= X= BP= BU= _D="${_RUN:-$_LOG}"
  [ -e "$_D/$ATT.resources" ] && return 0
  [ -r "$_D/$ATT.memjob" ] && read -r P N X < "$_D/$ATT.memjob" 2>/dev/null
  case "$P:$N" in ''|*[!0-9:]*|:*|*:|*:*:*) P=-;; *) { [ -z "$X" ] && [ "${#N}" -le 9 ] && [ "$N" -ge "$_MJ_MIN" ]; } || P=-;; esac
  [ -r "$_D/$ATT.boxpeak" ] && read -r BP BU < "$_D/$ATT.boxpeak" 2>/dev/null
  case "$BP" in ''|*[!0-9]*) ;; *) [ "$P" = - ] || [ "$BP" -le "$P" ] || P=$BP;; esac
  [ "$BU" != 1 ] || echo "fabd-node: this job's containers could not be read every time: its recorded memory peak may miss what they held"
  printf '%s %s\n' "$P" "$1" > "$_D/$ATT.resources"
}
# Cargo makes a lock file in each profile folder it builds in, also when it finds everything built, which writes nothing else.
# The lease holds the slot for this job alone, so the locks of earlier jobs can go at its start: one there at its end is its own.
_ct_cargo_locks() {  # $1 a build folder, then what find does with each lock: never through a link
  local D=$1; shift
  find "$D" -xdev -mindepth 2 -maxdepth 3 \( -name build -o -name deps -o -name incremental -o -name .fingerprint \) -prune -o -type f -name '.cargo*lock' "$@" 2>/dev/null
}
_ct_cargo_ran() {  # .cargo: 1 when cargo used the folder this job was given, else 0
  local D=${WTS:-${LAU:-$SCRATCH/target}} F
  WTCR=0
  [ -n "${CARGO_TARGET_DIR:-}" ] && [ -d "$D" ] && [ ! -L "$D" ] && F=$(_ct_cargo_locks "$D" -print -quit) || return 0
  if [ -n "$F" ]; then WTCR=1; echo 1 > "${_RUN:-$_LOG}/$ATT.cargo"; else echo 0 > "${_RUN:-$_LOG}/$ATT.cargo"; fi
}
_ct_finish() {  # write resources, trim leased slot, and write slot record before .exit
  local RM RB SB=- SW=0 OUT=- TOT=- OF
  [ -n "$CUST" ] || { _fab_resources -; return 0; }
  [ -z "$WTM" ] || [ -z "$_BOXED" ] || _fab_ours "$WDIR" || { WTM=; echo "fabd-node: checkout times not settled: $WDIR now leads out of this job's room"; }
  _ct_settle
  if [ "$CUST" = leased-slot ] && [ -e "$_LOG/$ATT.kill-intent" ] && [ -n "$WTFD" ] &&
     [ "/proc/self/fd/$WTFD" -ef "$CTT/.lease/$CTK.$WTN" ]; then
    _fab_writes "$_LOG/$ATT" "$ATT" "$WTS"
  fi
  _ct_cargo_ran
  # A room on the overflow volume (SPILL_ROOM_SH) is a link to its own directory there, and du of a link reads 0.
  RM=$SCRATCH; if [ -L "$RM" ]; then RM=$(readlink -- "$RM"); case "$RM" in /*/fab-spill/"$ATT") ;; *) RM=;; esac; fi
  RB=-; [ -z "$RM" ] || RB=$(_ct_bytes "$RM"); _ROOM_B=$RB
  if [ -n "$WTS" ] && { [ -L "$WTS" ] || [ ! -d "$WTS" ]; }; then
    echo "fabd-node: warm target slot $WTN not swept or trimmed at exit: $WTS is no longer a directory"
    WTS=
  fi
  if [ -n "$WTS" ]; then
    SB=$(_ct_bytes "$WTS")
    _ct_sweep  # before _ct_used, which reads every fingerprint: where a read sets a file's time, each unit would pass for one of this run
    _ct_used
    [ "$RB" != - ] && [ "$SB" != - ] && TOT=$((RB + SB))
  else
    TOT=$RB
    if [ -n "${LAB:-}" ]; then
      OF="its prepared packages"
      # Over a shared base: a slot this job took as it was and left so. Its own bytes are its room's, less a layer in memory.
      if [ -z "${PKG:-}" ]; then
        OF="shared folder $WTN"
        [ "$RB" = - ] || [ "$WTL" = - ] || TOT=$((RB + WTL))
        [ "$WTL" = - ] || printf '%s %s %s kept\n' "$WTN" "$WTL" "$WTL" > "${_RUN:-$_LOG}/$ATT.slot"
      fi
      _CBB=$(_ct_bytes "$LAU"); [ "$LAM" = 1 ] || [ "$RB" = - ] || [ "$_CBB" = - ] || _ROOM_B=$((RB > _CBB ? RB - _CBB : 0))
      echo "fabd-node: this job's own layer over $OF held $_CBB bytes, $([ "$LAM" = 1 ] && echo 'in memory' || echo 'on this node'"'"'s disk')"
      [ -n "${PKG:-}" ] || _cb_ram_said "$_CBB"
    fi
  fi
  _fab_resources "$TOT"
  printf 'scratch-%s %s\n' "$CUST" "${EPOCHSECONDS:-$(date +%s)}" >> "${_RUN:-$_LOG}/$ATT.hops"
  [ -n "$WTS" ] || return 0
  OUT=kept
  if [ "$CTG" -gt 0 ] && [ "$CTX" -gt 0 ]; then  # trim leased slot: at or past its slot max, under it again; emptied only when its units cannot meet it
    if [ "$SB" = - ]; then OUT=-; echo "fabd-node: warm target slot $WTN kept at exit: unmeasured within ${CTX}s"
    elif [ "$SB" -ge $((CTG * 1073741824)) ]; then
      if [ -e "$CTT/.fab-keep" ] || [ -n "$(find "$WTS" -xdev -name .fab-keep -print -quit 2>/dev/null)" ]; then
        OUT=-; echo "fabd-node: warm target slot $WTN kept at exit: kept output"
      elif _ct_trim $((CTG * 1073741824)); then :
      elif find "$WTS" -xdev -mindepth 1 -maxdepth 1 -exec rm -rf --one-file-system -- {} + 2>/dev/null; then
        OUT=emptied; echo "fabd-node: warm target slot $WTN emptied at exit: $SB bytes removed (at or past $CTS $CTG)"
      else OUT=-; echo "fabd-node: warm target slot $WTN trim FAILED at exit"; fi
    fi
  fi
  rm -f -- "$CTT/.lease/$CTK.$WTN.census"  # the sweep's, kept for a trim
  # slot-v2: <slot> <bytes as leased> <bytes at exit> <kept|emptied|->; the next lease reads what it now holds. Both read
  # after the release sweep: the lease less what it swept (those units were there as leased), so exit - lease is still
  # this run's growth, and exit (and the room + slot total above) is what the slot settles at, the next run's credit.
  if [ "$SW" = - ]; then WTL=-; elif [ "$WTL" != - ]; then WTL=$((WTL > SW ? WTL - SW : 0)); fi
  if [ "$OUT" = emptied ]; then
    printf '%s\n' "$ATT" > "$CTT/.lease/$CTK.$WTN"
  elif [ -n "${WTC:-}" ] && [ "${WTCR:-0}" = 1 ]; then
    local _built=0 _hit=
    if [ "${_SW_BUILT:-0}" -gt 0 ] 2>/dev/null; then
      _built=1
    elif { [ -z "${_SW_BUILT:-}" ] || [ "${_SW_OLD:-0}" -gt 0 ]; } 2>/dev/null && [ -f "$CTT/.lease/$CTK.$WTN" ]; then
      if [ "${CTX:-0}" -gt 0 ] 2>/dev/null; then
        _hit=$(timeout "$CTX" find "$WTS" -xdev -mindepth 2 -type f ! -name '.cargo*lock' ! -name 'invoked.timestamp' -newer "$CTT/.lease/$CTK.$WTN" -print -quit 2>/dev/null)
      else
        _hit=$(find "$WTS" -xdev -mindepth 2 -type f ! -name '.cargo*lock' ! -name 'invoked.timestamp' -newer "$CTT/.lease/$CTK.$WTN" -print -quit 2>/dev/null)
      fi
      [ -z "$_hit" ] || _built=1
    fi
    if [ "$_built" = 1 ]; then
      {
        printf '%s\n%s %s\n' "$ATT" "$WTC" "$(stat -c '%d:%i' -- "$WTS" 2>/dev/null)"
        [ -z "${CTB:-}" ] || printf '%s %s\n' "$CTB" "$EPOCHSECONDS"
      } > "$CTT/.lease/$CTK.$WTN"
    fi
  fi
  [ -n "$WTV" ] || printf '%s %s %s %s\n' "$WTN" "$WTL" "$SB" "$OUT" > "${_RUN:-$_LOG}/$ATT.slot"
  case "$OUT" in emptied) printf '0\n' > "$CTT/.lease/$CTK.$WTN.bytes";; kept) [ "$SB" = - ] || printf '%s\n' "$SB" > "$CTT/.lease/$CTK.$WTN.bytes";; esac
}
_ct_incremental() {  # whether this job compiles incrementally in its leased slot: crate::incremental's word, the least free GiB
  local least=$FAB_INCREMENTAL free
  free=$(df -B1G --output=avail -- "$WTS" 2>/dev/null | tail -n 1); free=${free//[!0-9]/}
  if [ -z "$free" ] || [ "$free" -lt "$least" ]; then
    echo "fabd-node: compiling without incremental data: ${free:-an unread number of} GiB free on this build disk, under min_free_gb $least (job.incremental)"; return 1
  fi
}
_nolease() {  # the slot lease is this script's own: the payload and its children never hold it past the job's exit
  [ -n "$WTFD" ] && exec {WTFD}>&-
  [ -n "$DFD" ] && exec {DFD}>&-
  [ -n "$OFD" ] && exec {OFD}>&-
  [ -n "$CRFD" ] && exec {CRFD}>&-
  [ -n "$LAFD" ] && exec {LAFD}<&-
  [ -n "$LAOFD" ] && exec {LAOFD}>&-
  # This shell started in the background, so it ignores SIGINT and SIGQUIT and so would the job (bash 5.3 and 3.2;
  # systemd-run --scope hands an ignored signal on). Bash 3.2's trap cannot set them back.
  trap - INT QUIT
  [ "${BASH_VERSINFO[0]}" -ge 4 ] || [ ! -x /usr/bin/perl ] || set -- /usr/bin/perl -e '$SIG{INT} = $SIG{QUIT} = "DEFAULT"; exec { $ARGV[0] } @ARGV; exit 127' -- "$@"
  exec "$@"
}
# Once a slot, before it has its own cache (SANDBOX_SH): the build script outputs it kept that link from a job's room or RAM
# tmp go, so cargo runs those scripts again.
_ct_cache_home() {
  [ ! -d "$1/.fab-cache" ] || return 0
  # What a build script said is kept at build/<package>/<hash>/run/stdout, by a cargo before 1.100 at build/<package>-<hash>/output.
  find "$1" -xdev -mindepth 3 -maxdepth 7 -type f -size +0 \( -path '*/build/*/run/stdout' -o -path '*/build/*/output' \) \
    -exec grep -lE '^cargo::?rustc-link-search=.*/(hot/jobs/att_|fabd-[0-9]+/t-)' {} + 2>/dev/null |
    while IFS= read -r f; do
      f=${f%/run/stdout}; f=${f%/output}
      echo "fabd-node: a build script's output named an ended job's folder, so it runs again: ${f#"$1"/}"; rm -rf -- "$f"
    done
  mkdir -- "$1/.fab-cache"
}
# A project's shared warm folder on this node (ci.shared_base): a warm slot whose lease has .base beside it. No job writes in it: each
# that reads it builds in a layer of its own (crate::layers) and holds the lease shared, so node gc and _ct_try leave it alone.
# .base is one line, "fab-base 1 <name> <when made> <commit>", and its .stamps the record of the checkout it is of (_ct_stamp).
# The name says what no time can tell cargo: the vendored crates, cargo config, toolchain file and the login's own toolchain.
# Only fabd's own filler (_CBFILL 1; engine/shared_fill.rs) makes one: no other job's output is ever in it.
_cb_name() { { _ct_fixed "$1"; cat -- "${RUSTUP_HOME:-$_L/.rustup}/settings.toml" 2>/dev/null; } | sha256sum | cut -c1-16; }
_cb_ram() {  # the KiB a layer wants free in memory: half as much again as the largest of this project's lately, and 2 GiB; `_CBG` GiB until
  # enough jobs said it (it falls by a 16th a job), 4 GiB at least. So a node with little memory keeps small layers
  # there, and large ones find room. A filler's is larger, and told by the fillers alone, by the first at once. One
  # over 3 parts in 16 of the node's memory, of the quarter the layers of all jobs may hold (_lay_ram), goes to the
  # disk: one held 34 GB, and for 40 minutes 18 jobs beside it had none.
  local k= m=; read -r k 2>/dev/null < "$_NR/hot/target/.lease/.layer.$CTK$([ "$_CBFILL" != 1 ] || echo .fill)"
  case "$_CBG:$k" in 0:*|*:|*:*[!0-9]*) k=$((_CBG * 1048576));; *) k=$((k * 3 / 2 + 2097152)); [ "$k" -ge 4194304 ] || k=4194304;; esac
  [ "$_CBFILL" != 1 ] || { read -r _ m _ < "${FABD_PROC_ROOT:-/proc}/meminfo"; [ "$k" -le $((m * 3 / 16)) ] || k=0; }
  echo "$k"
}
_cb_ram_said() {  # $1 the bytes this job's layer held
  local f="$_NR/hot/target/.lease/.layer.$CTK" k=; [ "$_CBFILL" != 1 ] || f+=.fill
  case "$_CBG" in ''|*[!0-9]*) _CBG=0;; esac
  [ "$_CBG" -gt 0 ] && case "$1" in ''|*[!0-9]*) false;; esac || return 0
  read -r k 2>/dev/null < "$f"; case "$k" in ''|*[!0-9]*) k=$((_CBFILL == 1 ? 0 : (_CBG - 2) * 699050));; esac
  k=$((k - k / 16)); [ $(($1 >> 10)) -le "$k" ] || k=$(($1 >> 10))
  printf '%s\n' "$k" > "$f.$ATT" && mv -f -- "$f.$ATT" "$f"
}
_cb_can() {  # a filler that can lay no folder here says so before it builds
  local _CAP; _ct_cap "$_NR/hot/target" "hot disk" > /dev/null
  [ "$_CAP" -ge 3 ] || { echo "fabd-node: no shared folder can be made: this node holds $_CAP warm folders of a project; one to read, one to make and one for the jobs that take none are 3"; return 1; }
  command -v python3 >/dev/null 2>&1 || { echo "fabd-node: no shared folder can be made: no python3 here"; return 1; }
}
_cb_lay() {  # this job's layer; with _CBA=ram (the setting on by itself) one in memory or none: a small drive takes no layer of it
  _lay_make "$FAB_TARGET_MOUNT" "$(_cb_ram)" && { [ "$_CBA" != ram ] || [ "$LAM" = 1 ]; }
}
_cb_open() {  # 0: this job builds in its own layer over the newest base of its name; 1: as without one, saying why where a base stands
  local T="$_NR/hot/target" B= n S L x name at commit all= why= CTT WTS WTH; _CBD=0
  read -r _CBFILL _CBG _CBA _ <<< "$_CBW"; case "$_CBFILL:$_CBG" in [01]:|*:*[!0-9]*) _CBFILL=0; return 1;; [01]:*) ;; *) _CBFILL=0; return 1;; esac
  [ -n "$_BOXED" ] && [ -n "${FAB_TARGET_MOUNT:-}" ] && [ -z "${FAB_TARGET_PROFILES:-}" ] && [ "$CTH" = 1 ] && [ -n "$WDIR" ] && [ "$WDIR" = "$SCRATCH/wt" ] || return 1
  for B in "$T/.lease/$CTK".*.base; do [ -f "$B" ] && [ ! -L "$B" ] && read -r x n name at commit < "$B" 2>/dev/null && [ "$x $n" = "fab-base 1" ] && [[ "$at" =~ ^[0-9]+$ ]] && all+="$at $name $B"$'\n'; done
  [ -n "$all" ] || [ "$_CBFILL" = 1 ] || return 1
  [ "$_CBFILL" != 1 ] || _cb_can || return 1
  _CBM="${_RUN:-$_LOG}/$ATT.stamps"
  _ct_scan "$_CBM.scan" || { rm -f -- "$_CBM".*; echo "fabd-node: no shared folder under this job: its checkout holds an entry no record can key"; return 1; }
  _CBN=$(_cb_name "$_CBM.scan"); CTT=$T; why="none here is of its vendored crates, cargo config and toolchain"
  while read -r at name B; do
    [ -n "$B" ] && [ "$name" = "$_CBN" ] || continue
    L=${B%.base}; n=${L##*.}; S="$T/$CTK"; [ "$n" = 0 ] || S="$S.$n"
    _lay_hold "$S" "$L" || { why="it is being made or cleaned"; continue; }
    WTN=$n; WTS=$S; _CBR="$L.stamps"; read -r x x WTH x < "$_CBR" 2>/dev/null; WTL=; read -r WTL < "$L.bytes" 2>/dev/null; WTL=${WTL%%[!0-9]*}
    if [ ! -f "$B" ] || [ -z "$WTL" ]; then why="it is being made or cleaned"
    elif ! _ct_stamp; then why="this checkout's times could not be set from its record"; _lay_drop; break
    elif _cb_lay; then
      _CBD=$at; touch -c -- "$L"
      echo "fabd-node: this job builds in its own layer over shared folder $n ($((WTL >> 20)) MB, made $(( ${EPOCHSECONDS:-$(date +%s)} - at ))s ago), $([ "$LAM" = 1 ] && echo 'in memory' || echo 'on disk') (ci.shared_base$([ "$_CBA" != ram ] || echo ', on by itself; false turns it off'))"
      _CBR=; return 0
    else why="its layer could not be made"; [ "$_CBA" != ram ] || why="no memory for its layer"; _lay_drop; break; fi
    _lay_drop
  done < <(sort -rn <<< "$all")
  _CBR=
  if [ "$_CBFILL" = 1 ]; then  # the first of its name: over an empty folder
    LAB=$SCRATCH/none; WTS=$LAB; WTN=none; WTH=; WTL=-
    if mkdir -m 700 -- "$LAB" && _ct_stamp && [ -n "$WTM" ] && _cb_lay; then
      echo "fabd-node: this job makes the first shared folder of its vendored crates, cargo config and toolchain, $([ "$LAM" = 1 ] && echo 'in memory' || echo 'on disk') (ci.shared_base)"; return 0
    fi
    _lay_drop; why="a first one could not be begun"
  fi
  _CBM=; WTM=; WTN=; WTL=-; rm -f -- "${_RUN:-$_LOG}/$ATT.stamps" "${_RUN:-$_LOG}/$ATT.stamps".*
  echo "fabd-node: no shared folder under this job: $why; it takes a warm slot (ci.shared_base)"
  return 1
}
_cb_mark() {  # base $1 (its lease path) stands, of the name $2 and commit $3: said last, whole
  printf 'fab-base 1 %s %s %s\n' "$2" "${EPOCHSECONDS:-$(date +%s)}" "${3:--}" > "$1.base.tmp" && mv -f -- "$1.base.tmp" "$1.base"
}
_cb_settled() { local h v a x s; read -r h v a x x s < "$1" 2>/dev/null && [ "$h $v $s" = "fab-stamps 3 settled" ] && [ "$a" = "$ATT" ]; }
# What the next base takes of a filler's layer: all but test programs, incremental data, a tool's own cache, the
# copies of a unit from more than eight fillers back (what one filler builds is asked for: a project may build one
# crate with a dozen sets of features), a build script's output that names this job's own room, and, past $2 bytes
# (0: no bound), of the units that have a newer copy those of the most fillers back, the oldest first. $2 is half
# as much again as a slot may hold: in less than one round of a project's checks takes, each filler built again
# what the last left out, and left out the rest. By age alone went what every job reads: the copies one filler
# made of an outside crate for several sets of features. One project's jobs built 663 crates again over a full
# folder of 9.7 GB, for four hours.
_CB_PLAN='
import os, re
def plan(merged, upper, base, args):
    units = []; drop = []; more = {}
    def names_room(run):
        try: return any(args[0].encode() in open(os.path.join(run, x), "rb").read() for x in os.listdir(run) if os.path.isfile(os.path.join(run, x)))
        except OSError: return False
    def unit(rel, kind, at):
        names = [x for x in os.listdir(at) if x != "invoked.timestamp" and not x.endswith(".json") and not x.startswith(("dep-", "output-"))]
        units.append((rel, kind + " " + " ".join(sorted(names)), names, max([os.lstat(os.path.join(at, x)).st_mtime for x in names] or [0])))
    for top, ds, fs in os.walk(merged):
        rel = os.path.relpath(top, merged); s = rel.split("/")
        if ".fingerprint" in ds:  # the layout up to cargo 1.98: a unit is its fingerprint, its files in deps and examples, and its build folder, by one hash
            by = {}
            for d in ("deps", "examples"):
                for x in os.listdir(os.path.join(top, d)) if d in ds else ():
                    h = re.search(r"-([0-9a-f]{16})(?:[.]|$)", x)
                    if h: by.setdefault(h[1], []).append(rel + "/" + d + "/" + x)
            for x in os.listdir(os.path.join(top, ".fingerprint")):
                u = rel + "/.fingerprint/" + x; h = x[-16:]; b = rel + "/build/" + x
                more[u] = by.get(h, []) + [b]
                unit(u, rel + "/" + x[:-17], os.path.join(merged, u))
                if names_room(os.path.join(merged, b)): drop.append(u)
            drop.append(rel + "/incremental"); ds[:] = []
        elif len(s) >= 4 and s[-3] == "build" and "fingerprint" in ds:
            unit(rel, "/".join(s[:-1]), os.path.join(top, "fingerprint"))
            if names_room(os.path.join(top, "run")): drop.append(rel)
            ds[:] = []
        elif rel == ".": gone = [x for x in ds if x == "tmp" or x.startswith(".")]; drop += gone; ds[:] = [x for x in ds if x not in gone]
        elif s[-1] in ("incremental", "deps", "examples"):
            if s[-1] == "incremental": drop.append(rel)
            ds[:] = []
    kinds = {}; back = {}
    for rel, kind, names, at in sorted(units, key=lambda u: -u[3]):
        fills, since = kinds.get(kind, (0, at + 7200))
        if since - at > 3600: fills, since = fills + 1, at
        kinds[kind] = fills, since; back[rel] = fills
        if not names or fills > 8 or any(x.startswith(("test-", "example-", "bench-")) for x in names): drop.append(rel)
    gone = set(drop); kept = [u for u in units if u[0] not in gone]; most = int(args[1]); new = {}
    for u in kept: new[u[1]] = max(new.get(u[1], 0), u[3])
    def size(rel):
        n = 0
        for f in [rel] + more.get(rel, []):
            f = os.path.join(merged, f)
            for x in [f] if os.path.isfile(f) else [os.path.join(t, x) for t, _, fs in os.walk(f) for x in fs]: n += os.lstat(x).st_size
        return n
    if most:
        held = {u[0]: size(u[0]) for u in kept}; total = sum(held.values())
        for rel, kind, _, at in sorted(kept, key=lambda u: (-back[u[0]], u[3])):
            if total <= most: break
            if at < new[kind]: drop.append(rel); total -= held[rel]
    return drop + [f for u in drop for f in more.get(u, ())]
'
_cb_old() {  # the folders of this job's name older than the newest go, once no job reads them; its own hold is dropped already
  local T="$_NR/hot/target" L S n x at name new=0 all= R
  [ -n "${_CBN:-}" ] || return 0
  for L in "$T/.lease/$CTK".*.base; do
    [ -f "$L" ] && read -r x x name at x < "$L" 2>/dev/null && [ "$name" = "$_CBN" ] && [[ "$at" =~ ^[0-9]+$ ]] || continue
    [ "$at" -le "$new" ] || new=$at; all+="$at $L"$'\n'
  done
  while read -r at L; do
    [ -n "$L" ] && [ "$at" -lt "$new" ] || continue
    L=${L%.base}; n=${L##*.}; S="$T/$CTK"; [ "$n" = 0 ] || S="$S.$n"
    { exec {R}>>"$L"; } 2>/dev/null || continue
    if "$_GH_LOCK" -xn "$R" && read -r x x name x < "$L.base" 2>/dev/null && [ "$name" = "$_CBN" ]; then rm -f -- "$L.base" "$L.bytes" "$L.stamps"; rm -rf --one-file-system -- "$S"; fi
    exec {R}>&-
  done <<< "$all"
}
_cb_no() { echo "fabd-node: no shared folder was made: $1"; [ -z "$F" ] || exec {F}>&-; return 1; }
_cb_next() {  # a filler that ended clean: its layer into the project's next shared folder, beside the one it was over; the jobs that read that one keep it
  local T="$_NR/hot/target" F= D= n S L H R x at name got= b free commit cg="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}"
  local CTT=$T
  [ "$RC" = 0 ] && [ ! -e "$_LOG/$ATT.kill-intent" ] || { _cb_no "its build did not end clean (exit $RC)"; return 1; }
  x=${_JC:-${CG:+$cg$CG}}; x=${x:-${_MG:-}}  # systemd may have made the scope after this run asked for its name; its launcher wrote it down
  [ -n "$x" ] || { _cb_no "this node does not say what the build left running"; return 1; }
  if [ -e "$x" ]; then grep -qsx 'populated 0' "$x/cgroup.events"
  else [ -z "${UNIT:-}" ] || [ "$(systemctl --user show -p ActiveState --value "$UNIT.scope" 2>/dev/null)" = inactive ]; fi || { _cb_no "the build left something running"; return 1; }
  [ "${WTCR:-0}" = 1 ] && [ -n "$WTM" ] && _cb_settled "$WTM" || { _cb_no "its checkout's record did not settle"; return 1; }
  { exec {F}<>"$T/.lease/.fold.$CTK"; } 2>/dev/null && "$_GH_LOCK" -xn "$F" || { _cb_no "another one is being made"; return 1; }
  for S in "$T/.lease/$CTK".*.base; do  # a newer one came meanwhile: this layer is over the older
    [ -f "$S" ] && read -r x x name at x < "$S" 2>/dev/null && [ "$name" = "$_CBN" ] && [ "$at" -gt "$_CBD" ] 2>/dev/null && { _cb_no "a newer one stands"; return 1; }
  done
  free=$(df -B1 --output=avail -- "$T" 2>/dev/null | tail -n 1); free=${free//[!0-9]/}
  b=$_CBB; case "$b:$free" in *[!0-9:]*|:*|*:) _cb_no "its size or the free disk could not be read"; return 1;; esac
  [ "$free" -gt $((CTF * 1048576 + b)) ] || { _cb_no "$((free >> 20)) MB are free where its $((b >> 20)) MB and the $CTF MB floor are needed"; return 1; }
  _ct_cap "$T" "hot disk" > /dev/null
  # A number no folder has yet, else the slot longest unused; never a base a job may read.
  for n in $(for ((n = 0; n < _CAP; n++)); do S="$T/$CTK"; [ "$n" = 0 ] || S="$S.$n"; [ "$n" != "$WTN" ] || continue
      if [ ! -d "$S" ]; then echo "0 $n"; else echo "$(stat -c %Y -- "$T/.lease/$CTK.$n" 2>/dev/null || echo 1) $n"; fi; done | sort -n | cut -d' ' -f2); do
    L="$T/.lease/$CTK.$n"; S="$T/$CTK"; [ "$n" = 0 ] || S="$S.$n"
    : >> "$L"; [ -f "$L" ] && [ ! -L "$L" ] && { exec {D}>>"$L"; } 2>/dev/null || continue
    if "$_GH_LOCK" -xn "$D"; then
      H=; read -r H < "$L" 2>/dev/null
      if [ -z "$H" ] || [ ! -e "$_LOG/$H.spec" ] || [ -e "$_LOG/$H.exit" ] || [ -e "$_LOG/$H.orphaned" ]; then break; fi
    fi
    exec {D}>&-; D=
  done
  [ -n "$D" ] || { _cb_no "every warm folder of this project is in use"; return 1; }
  rm -f -- "$L.base" "$L.bytes" "$L.stamps" "$L.census" "$L.plan"*; printf '%s\n' "$ATT" > "$L"
  if { [ ! -L "$S" ] || rm -f -- "$S"; } && rm -rf --one-file-system -- "$S" && mkdir -m 700 -- "$S"; then
    got=$(_lay_fold "$S" "$_CB_PLAN" "$ATT" "$((CTG * 1610612736))" 2>"$_CBM.said"); R=$?
  else R=1; fi
  b=-; [ "$R" != 0 ] || b=$(_ct_bytes "$S")
  read -r commit 2>/dev/null < "$WDIR/.git/HEAD"; [[ "$commit" =~ ^[0-9a-f]{40,64}$ ]] || commit=-
  if [ "$R" = 0 ] && [ "$b" != - ] && { [ "$CTG" = 0 ] || [ "$b" -lt $((CTG * 2147483648)) ]; } &&
     { read -r _ _ _ at _ < "$WTM"; printf 'fab-stamps 3 %s %s %s settled\n' "$ATT" "$at" "$(stat -c '%d:%i' -- "$S")"; tail -n +2 -- "$WTM"; } > "$L.stamps" &&
     printf '%s\n%s %s\n' "$ATT" "$commit" "$(stat -c '%d:%i' -- "$S")" > "$L" && printf '%s\n' "$b" > "$L.bytes" && _cb_mark "$L" "$_CBN" "$commit"; then
    read -r n x free <<< "$got"
    # What _lay_fold wrote, in the record like the run's own files (.foldwrote, packed at exit by _fab_pack_exit, which
    # this runs before): 0 where the hot folder is a file system in memory, nothing where no folder was made.
    case "$(stat -f -c %T -- "$T" 2>/dev/null)" in tmpfs|ramfs) printf '0\n' > "$_LOG/$ATT.foldwrote" ;; *) printf '%s\n' "$free" > "$_LOG/$ATT.foldwrote" ;; esac
    echo "fabd-node: this project's shared folder here is now ${S##*/}: $((b >> 20)) MB, $n files linked, $x written ($((free >> 20)) MB)"
    R=0
  else
    rm -rf --one-file-system -- "$S"; rm -f -- "$L.stamps" "$L.bytes" "$L.base"
    echo "fabd-node: no shared folder was made: $(tail -n 1 -- "$_CBM.said" 2>/dev/null | cut -c1-200) (exit $R, $b bytes, at most $((CTG * 2)) GB)"; R=1
  fi
  exec {D}>&-; exec {F}>&-; return "$R"
}
_CBFILL=0; _CBM=; _CBN=; _CBR=; _CBB=-
case "$CTM" in
  warm) _TRAM_CTF0=$CTF
    if _cb_open; then _own CARGO_TARGET_DIR="$LAU"; CUST=leased-slot
    elif [ "$_CBFILL" = 1 ]; then _fab_refuse "this job only fills a shared folder, and none can be made here"
    elif _ct_target_ram_admit && _ct_lease; then
      _own CARGO_TARGET_DIR="$WTS"; CUST=leased-slot
    else
      if [ "$_TRAM_USED" = 1 ]; then CTT="$_NR/hot/target"; WTV=; _TRAM_USED=0; CTF=$_TRAM_CTF0; fi
      if _ct_lease; then _own CARGO_TARGET_DIR="$WTS"; CUST=leased-slot; else _own CARGO_TARGET_DIR="$SCRATCH/target"; CUST=cold-room; fi
    fi
    # Only fab's own shipped checkout has its times set; a workdir job's tree is someone's, its times theirs.
    if [ "$CUST" = leased-slot ] && [ -z "$LAB" ] && [ "$CTH" = 1 ] && [ -n "$WDIR" ] && [ "$WDIR" = "$SCRATCH/wt" ] && ! _ct_stamp; then
      echo "fabd-node: this checkout's times could not all be set, so it builds cold in its own target, not warm target slot $WTN"
      exec {WTFD}>&-; WTFD=; WTS=; _TRAM_USED=0; _own CARGO_TARGET_DIR="$SCRATCH/target"; CUST=cold-room
    fi;;
  room) _own CARGO_TARGET_DIR="$SCRATCH/target"; CUST=cold-room;;
  none) _own_not CARGO_TARGET_DIR; CUST=cold-room;;  # not a Rust job: the node's own env never hands it a target
esac
[ "$CUST" != leased-slot ] || [ -n "$LAB" ] || _ct_cargo_locks "$WTS" -exec rm -f -- {} +
[ "$CUST" != leased-slot ] || [ -n "$LAB" ] || _ct_cache_home "$WTS"
# Incremental data is a slot's own: a job in a layer over a shared folder (LAB), which goes at its end, makes none.
if [ "$CUST" = leased-slot ] && [ -z "$LAB" ] && [ -n "${FAB_INCREMENTAL:-}" ] && [ -z "${_JV[CARGO_INCREMENTAL]+set}" ] && _ct_incremental; then
  export CARGO_INCREMENTAL=1; : > "${_RUN:-$_LOG}/$ATT.incremental"
  echo "fabd-node: this project's own crates compile incrementally (job.incremental)"
fi
_pkg_open
# The filler's install takes the place of the job's two words alone: the sandbox stands in front of them ($4 names it), and a
# package's build script runs nowhere without it.
if [ "$_PKW" = fill ]; then
  if [ "${4:-}" != fabd-sandbox ] || [ "${*: -2}" != "true fabd-pkg-fill" ]; then
    if declare -F _fab_refuse >/dev/null 2>&1; then _fab_refuse 'a packages filler runs in the sandbox alone'; fi
    echo 'fabd-node: refused: a packages filler runs in the sandbox alone; nothing ran'; exit 125
  fi
  _pkg_argv; set -- "${@:1:$#-2}" "${_PKG_ARGV[@]}"
fi
_own_not FAB_INCREMENTAL
_JBM=
if [ -n "$CUST" ] && [ -n "${CARGO_TARGET_DIR:-}" ]; then
  mkdir -p -- "$CARGO_TARGET_DIR"
  if [ -n "$LAB" ] && [ -z "${PKG:-}" ]; then printf '%s\n' "$LAB"; else printf '%s\n' "$CARGO_TARGET_DIR"; fi > "$_LOG/$ATT.target"
  # Stamped after _ct_lease and before the command spawns: any file written by a previous holder of the warm slot predates it.
  _JBM="$_LOG/$ATT.target"
  _JB=$(stat -c '%Y' -- "$_JBM" 2>/dev/null || echo "${EPOCHSECONDS:-$(date +%s 2>/dev/null || echo 0)}")
else
  _JB=$(( ${EPOCHSECONDS:-$(date +%s 2>/dev/null || echo 0)} ))
fi
# The stop can see the host name or the bind mount. Unlike .lease, this includes overflow slots.
[ "$CUST" != leased-slot ] || { [ -n "$LAB" ] && [ -z "${PKG:-}" ]; } || printf '%s\n%s\n' "$WTS" "${FAB_TARGET_MOUNT:-}" > "$_LOG/$ATT.warm"
[ -z "$FAB_LAYERS" ] || export FAB_LAYERS
# The leased slot's bytes as this job took it: the baseline its written reading's slot growth is counted over (WRITTEN_SH).
[ "$CUST" = leased-slot ] && [ -z "$WTV" ] && printf '%s %s\n' "$WTN" "$WTL" > "$_LOG/$ATT.lease"
if [ -n "$DFD" ]; then
  { [ -n "$WTFD" ] && exec {WTFD}>&-; _fab_door "$SCRATCH" "$_DOOR" "$DFD" "$RGAP" "$RMAX"; } 3<&- </dev/null &
  DPID=$!
fi
export FAB_INTERNAL_JOB_ENV="$SCRATCH/.fab-env"
{ for _EK in "${!_JV[@]}"; do printf '%s\0' "$_EK" "${_JV[$_EK]}"; done; printf '%s\0' PATH "$_JPATH"; } > "$FAB_INTERNAL_JOB_ENV" || _fab_refuse "the job's env could not be written"
[ -n "$_BOXED" ] || set -- bash -c "$_JOB_ENV_SH" fabd-env "$@"
# The grant as it stands, for its docker front: written before the job starts, and in place by every resize.
printf '%s\n' "$CORES" > "$_LOG/$ATT.grant"; [ -z "$_BOXED" ] || export FAB_INTERNAL_GRANT="$_LOG/$ATT.grant"
UNIT=; _JC=; MPID=; OWPID=; _OOM0=(); _OOMB=; _TM_VAL=infinity; _TM_EFF=infinity; ORD="${SLICE%.slice}-ordinary.slice"
_mem_folder
if [ -S "${XDG_RUNTIME_DIR}/systemd/private" ] && command -v systemd-run >/dev/null 2>&1; then
  UNIT="fab-$ATT"
  _mem_hold
  case "${_TASKS_MAX:-}" in ''|0|*[!0-9]*) _TM_VAL=infinity;; *) _TM_VAL=$_TASKS_MAX;; esac
  _TM_EFF=$_TM_VAL
  PA=(); IFS=, read -r -a PL <<< "$PROPS"
  for P in "${PL[@]}"; do
    case "$P" in
      ''|*[!A-Za-z0-9=._%:-]*) ;;
      TasksMax=*) _TM_EFF=${P#TasksMax=}; PA+=(-p "$P");;
      *) PA+=(-p "$P");;
    esac
  done
  US="$SLICE"; _own_booked; [ -z "$_OF" ] || PA+=(-p "AllowedCPUs=$_OF")
  if [ -n "$ISO" ] && [ -z "$GATE" ] && [ -z "$_OF" ]; then
    US="$ORD"
    case "$(cat "$(_gh_dir "$ORD")/cpu.max" 2>/dev/null)" in ''|max*) ;; *) _gh_locked "" "";; esac  # a cap a lost finish left lifts
  fi
  if [ -n "$ISO" ] && [ -n "$GATE" ]; then
    # Held across the start, so the next gate's start, resize or finish sees this scope.
    exec 9>>"$_LOG/gate-hold.lock"; "$_GH_LOCK" -w 30 9 2>/dev/null || echo "fabd-node: NOTE: gate isolation ran without gate-hold.lock"
    printf '%s\n' "$CORES" > "$_LOG/$ATT.gate"
  fi
  _CG_EXP="$(_gh_dir "$US")/$UNIT.scope"
  # systemd 258+ expands $VAR / ${VAR} in argv passed after `--` to `systemd-run --scope`
  # (corrupting SANDBOX_SH's ${A[@]}, ${HIDE[@]}, ${KEEP[@]}, ${f##*/} and user commands with `$`).
  # Pass exact NUL-delimited argv through scratch files so systemd-run sees zero `$` in its argv.
  printf '%s\0' "$@" > "$SCRATCH/.fab-argv"
  # Beside the open-files limit: a single file of this job may not exceed the room its scratch has above the floor.
  _ULF=:; [ -n "$_FSCAP" ] && _ULF="trap '' XFSZ; ulimit -f $_FSCAP 2>/dev/null || true"  # ignored, so a write over the limit fails by name ("File too large") and ends no program
  { declare -f _fab_waits _fab_devname; printf '%s\n' 'umask 077' '_NFH=$(ulimit -Hn 2>/dev/null || true); _NFS=$(ulimit -Sn 2>/dev/null || true); case "$_NFS" in ""|*[!0-9]*) ;; *) if [ "$_NFS" -lt 65536 ]; then case "$_NFH" in unlimited) ulimit -Sn 65536 2>/dev/null || true;; ""|*[!0-9]*) ;; *) _NFT=65536; [ "$_NFH" -lt "$_NFT" ] && _NFT=$_NFH; [ "$_NFT" -gt "$_NFS" ] && ulimit -Sn "$_NFT" 2>/dev/null || true;; esac; fi;; esac' "$_ULF" 'printf "800\n" > /proc/self/oom_score_adj 2>/dev/null || true'; printf '%s\n' '_A=()' 'while IFS= read -r -d "" _X; do _A+=("$_X"); done < "$1"' '_PO="${3:-}"; _CE="${4:-}"' 'rm -f -- "$1" "$0" "$2" 2>/dev/null || true' '[ "${#_A[@]}" -gt 0 ] || exit 126' '"${_A[@]}"' '_RC=$?' 'U=; _CC=; if [ -z "${FAB_CGROUP_ROOT:-}" ]; then while IFS=: read -r _ _ _X; do _C=$_X; done 2>/dev/null < /proc/self/cgroup; _CC="/sys/fs/cgroup$_C/cpu.stat"; fi; [ -r "$_CC" ] || _CC="${4:-}/cpu.stat"; if [ -r "$_CC" ]; then while read -r _K _V; do [ "$_K" != usage_usec ] || U=$_V; done 2>/dev/null < "$_CC"; fi; case "$U" in ""|*[!0-9]*) ;; *) [ -n "${5:-}" ] && printf "%s\n" "$U" > "${5:-}" 2>/dev/null;; esac' '[ -z "${5:-}" ] || _fab_waits "${_CC%/*}" > "${5%.cgstat}.waits" 2>/dev/null' 'if [ -n "$_PO" ]; then _C=; _PE=; if [ -z "${FAB_CGROUP_ROOT:-}" ]; then while IFS=: read -r _ _ _X; do _C=$_X; done 2>/dev/null < /proc/self/cgroup; [ -n "$_C" ] && [ -r "/sys/fs/cgroup$_C/pids.events" ] && _PE="/sys/fs/cgroup$_C/pids.events"; fi; [ -n "$_PE" ] || { [ -n "$_CE" ] && [ -r "$_CE/pids.events" ] && _PE="$_CE/pids.events"; }; if [ -n "$_PE" ]; then _PM=0; while read -r _K _V; do [ "$_K" != max ] || _PM=$_V; done 2>/dev/null < "$_PE"; case "$_PM" in ""|0|*[!0-9]*) ;; *) printf "%s\n" "$_PM" > "$_PO" 2>/dev/null;; esac; fi; fi' 'exit "$_RC"'; } > "$SCRATCH/.fab-launch"
  : > "${_RUN:-$_LOG}/$ATT.unstarted"  # the launcher removes it inside the scope, before the job's command
  _nolease systemd-run --user --scope --quiet --slice="$US" --unit="$UNIT" -p KillMode=control-group -p TimeoutStopSec="$GRACE" -p TasksMax="$_TM_VAL" "${PA[@]}" -- bash "$SCRATCH/.fab-launch" "$SCRATCH/.fab-argv" "${_RUN:-$_LOG}/$ATT.unstarted" "${_RUN:-$_LOG}/$ATT.pids" "$_CG_EXP" "${_RUN:-$_LOG}/$ATT.cgstat" 3<&- 9>&- 2>&1 &
  CPID=$!
  if [ -n "$ISO" ] && [ -n "$GATE" ]; then
    for ((_W = 0; _W < 100; _W++)); do if [ -d "$(_gh_dir "$SLICE")/$UNIT.scope" ] || ! kill -0 "$CPID" 2>/dev/null; then break; fi; _fab_nap 0.05; done
    _gh_hold "" "$ATT"; exec 9>&-
  fi
  { [ -n "$WTFD" ] && exec {WTFD}>&-; [ -n "$DFD" ] && exec {DFD}>&-; [ -n "$OFD" ] && exec {OFD}>&-; _own_watch "$(_gh_dir "$US")/$UNIT.scope" "$CPID"; } 3<&- 9>&- </dev/null >/dev/null 2>&1 &
  OWPID=$!
  [ -z "$OFD" ] || { { [ -n "$WTFD" ] && exec {WTFD}>&-; _own_door "$SCRATCH" "$SCRATCH/own" "$OFD"; } 3<&- </dev/null & OPID=$!; }
  CG=$(systemctl --user show -p ControlGroup --value "$UNIT.scope" 2>/dev/null || true)
  if [ -n "$CG" ] && [ -d "/sys/fs/cgroup$CG" ]; then
    printf '%s\n' "/sys/fs/cgroup$CG" > "$_LOG/$ATT.cgroup" 2>/dev/null
  elif SD=$(_gh_dir "$US") && [ -n "$SD" ]; then
    # systemd-run is asynchronous: show can race scope creation. Record its
    # exact expected path; the observer still requires readable cpu.stat/io.stat.
    printf '%s\n' "$SD/$UNIT.scope" > "$_LOG/$ATT.cgroup" 2>/dev/null
  fi
else
  # No user systemd (a RAM node on busybox): the job's cgroup is made by hand under a slice root delegated to this
  # login at boot, named as a scope is, so every reader of .cgroup works on it.
  SD=$(_gh_dir "$SLICE") || SD=
  # Never in the slice of a user manager this run merely does not see (a test's own node on a build box): that manager
  # knows no folder made beside it, and refuses what is asked of one (_own_apply). The run is as it was, with no word of it.
  _UMGR=; [ ! -d "${SD%%.service/*}.service/init.scope" ] || { SD=; _UMGR=1; }
  # A run killed outright leaves its folder; rmdir takes none that has a process, nor the minute any that is being made.
  [ -z "$SD" ] || find "$SD" -maxdepth 1 -name 'fab-att_*.scope' -mmin +1 -exec rmdir {} \; 2>/dev/null
  if [ -n "$SD" ] && [ -w "$SD/cgroup.procs" ] && [[ " $(cat "$SD/cgroup.subtree_control" 2>/dev/null) " == *" pids "* ]] && mkdir "$SD/fab-$ATT.scope" 2>/dev/null; then
    _JC=$SD/fab-$ATT.scope; printf '%s\n' "$_JC" > "$_LOG/$ATT.cgroup" 2>/dev/null
    # Without a scope manager the kernel must stop the whole group, not just one child.
    if [ -n "$_BOXED" ] && ! { printf '1\n' > "$_JC/memory.oom.group"; } 2>/dev/null; then
      rmdir "$_JC" 2>/dev/null; _fab_refuse "this node could not group the job for memory enforcement"
    fi
    case "${_TASKS_MAX:-}" in ''|0|*[!0-9]*) ;; *) _TM_EFF=$_TASKS_MAX;; esac
    IFS=, read -r -a PL <<< "TasksMax=$_TM_EFF,$PROPS"
    for P in "${PL[@]}"; do
      V=${P#*=}; [ "$V" != infinity ] || V=max
      case "$P" in
        TasksMax=*) _TM_EFF=${P#*=}; F=pids.max;;
        CPUWeight=*) F=cpu.weight;;
        CPUQuota=*%) F=cpu.max; V="$((${V%\%} * 1000)) 100000";;
        MemoryHigh=*) F=memory.high;;
        MemoryMax=*) F=memory.max;;
        *) continue;;
      esac
      if ! { printf '%s\n' "$V" > "$_JC/$F"; } 2>/dev/null; then
        if [ "$F" = memory.max ] && [ -n "$_BOXED" ]; then rmdir "$_JC" 2>/dev/null; _fab_refuse "this node could not set $P"; fi
        echo "fabd-node: NOTE: this job's cgroup did not take $P"
      fi
    done
  elif [ -n "$_BOXED" ]; then
    # A runner nested inside a Fab job (e.g. a simulated node) stays under the outer job's scope.
    # An actual node login outside such a scope must never launch an unbounded sandbox.
    _OUTER=; read -r _OUTER < /proc/self/cgroup || :
    case "$_OUTER" in 0::*/fab-att_*.scope) ;; *) _fab_refuse "this node gives the sandbox no cgroup for its memory limit";; esac
  elif [ -z "$_UMGR" ]; then
    echo "fabd-node: NOTE: this node gives the job no cgroup of its own (no user systemd, and ${SD:-$SLICE} is not delegated to this login): nothing bounds its tasks or memory"
  fi
  ( if [ -n "$_JC" ] && ! { printf '%s\n' "$BASHPID" > "$_JC/cgroup.procs"; } 2>/dev/null; then
      if [ -n "$_BOXED" ]; then echo 'fabd-node: refused: this job could not enter its memory cgroup; nothing ran'; exit 125; fi
      echo "fabd-node: NOTE: this job did not enter its cgroup, so it runs unbounded"
    fi
    printf '800\n' > /proc/self/oom_score_adj 2>/dev/null || true; trap '' XFSZ; [ -n "$_FSCAP" ] && ulimit -f "$_FSCAP" 2>/dev/null || true; _nolease "$@" ) 3<&- 2>&1 &
  CPID=$!
fi
_fab_oom_base
# The job's own memory while it runs (JOB_MEM_SH), its peak the memory its .resources carries as it ends.
_MG=; [ -r "$_LOG/$ATT.cgroup" ] && read -r _MG < "$_LOG/$ATT.cgroup" 2>/dev/null
if [ -n "$_MG" ]; then
  {
    [ -n "$WTFD" ] && exec {WTFD}>&-
    [ -n "$DFD" ] && exec {DFD}>&-
    _fab_memjob "$_MG" "${_RUN:-$_LOG}/$ATT.memjob" "$CPID" "$_MJ_EVERY_MS" "$_LOG/$ATT.tmpuse" "$_TMP_MB" "${_RUN:-$_LOG}/$ATT.pids" \
      "$SCRATCH/docker-witness" "$ATT" "$_LOG/$ATT.boxio"
  } 3<&- 9>&- </dev/null >/dev/null 2>&1 &
  MPID=$!
fi
printf '%s\n' "$CPID" > "$_LOG/$ATT.pid"
{
  [ -n "$WTFD" ] && exec {WTFD}>&-  # nor does the lifeline watcher, which may sleep out $GRACE
  [ -n "$DFD" ] && exec {DFD}>&-
  _fab_watch "$ATT" "" "$GRACE" "$AGRACE"
} <&3 >/dev/null 2>&1 &
WPID=$!
exec 3<&-
wait "$CPID"
RC=$?
_fab_cost "$_LOG/$ATT.cgroup" "$UNIT" "${_RUN:-$_LOG}/$ATT.cost" "${_RUN:-$_LOG}/$ATT.cgstat"  # first: the scope's cgroup goes as its last process does
if [ -n "$UNIT" ] && [ -e "${_RUN:-$_LOG}/$ATT.unstarted" ]; then
  # The scope never started: the exit is systemd-run's, the node's fault and no verdict on the job.
  rm -f -- "${_RUN:-$_LOG}/$ATT.unstarted"
  if [ "$RC" -ne 0 ] && [ ! -e "$_LOG/$ATT.kill-intent" ]; then
    echo "fabd-node: refused: this node could not start the job's scope (systemd-run exit $RC); nothing ran"; RC=125
  fi
fi
_own_end
[ -n "$MPID" ] && { kill "$MPID" 2>/dev/null; wait "$MPID" 2>/dev/null; }
_fab_pids_end
_fab_oom_end "$RC"
_fab_tmp_end "$RC"
_fab_target_ram_end "$RC"
_pkg_end "$RC"
_fab_file_too_large_end "$RC"
# What the job left running ends with it: this one cgroup's kill, then its folder, which goes once it is empty.
if [ -n "$_JC" ]; then
  { printf '1\n' > "$_JC/cgroup.kill"; } 2>/dev/null
  for ((_W = 0; _W < 100; _W++)); do rmdir "$_JC" 2>/dev/null && break; _fab_nap 0.05; done
fi
_fab_quota_end "$RC"
_HOT=; [ "$RC" = 0 ] || _HOT=$(_fab_hot_disk)  # before this job's own files go
[ -n "$OWPID" ] && { kill "$OWPID" 2>/dev/null; wait "$OWPID" 2>/dev/null; }
kill "$WPID" 2>/dev/null
[ -n "$DPID" ] && kill "$DPID" 2>/dev/null
[ -n "$DFD" ] && exec {DFD}>&-
if ! _collect_artifacts && [ "$RC" -eq 0 ]; then
  case "$ART_ERR_EXIT" in ''|*[!0-9]*) ART_ERR_EXIT=97;; esac
  [ "$ART_ERR_EXIT" -ge 1 ] && [ "$ART_ERR_EXIT" -le 254 ] || ART_ERR_EXIT=97
  RC="$ART_ERR_EXIT"
fi
_fab_links_said
_cr_end
_ct_finish
_pkg_seal
[ "$_CBFILL" != 1 ] || _cb_next || { [ "$RC" != 0 ] || RC=95; }  # before its answer: a filler passes only when its folder stands
[ -n "$WTFD" ] && exec {WTFD}>&-  # the lease: free for the next job of this repo
[ -n "$CUST" ] && [ "${CARGO_TARGET_DIR:-}" = "$SCRATCH/target" ] && rm -rf "$SCRATCH/target" 2>/dev/null
_fab_pack_exit "$RC"  # whole when seen (REMOTE_ADOPT_SH)
[ -n "$UNIT" ] && [ -n "$ISO" ] && [ -n "$GATE" ] && _gh_locked "$ATT" ""
[ -z "$LAB" ] || { _lay_drop; _cb_old; rm -f -- "${_RUN:-$_LOG}/$ATT.stamps" "${_RUN:-$_LOG}/$ATT.stamps".*; }
_fab_clean_run
rm -rf -- "$DURABLE" 2>/dev/null || true
if [ "$_HQ_SET" = 0 ]; then
  _fab_spare_checkout
  _fab_room_rm
fi
_fab_tl_drop
rmdir "$_NR/claims/$ATT" 2>/dev/null || true
exit "$RC"
}
# The session: the run writes its output to the node's log and this session streams that log to the hub (LIFELINE_SH),
# so a lost session leaves the run running for node.lifeline_adopt_grace_s, for a restarted fabd to adopt.
_LOG="$HOME/fab/logs"; umask 077
: > "$_LOG/$1.log" || { ATT="$1"; SCRATCH="$R/hot/jobs/$ATT"; _fab_room_rm; exit 125; }
# Placement can precede launch by a whole boot. Only this session knows which boot it runs under.
read -r _start_boot < /proc/sys/kernel/random/boot_id && printf '%s\n' "$_start_boot" > "$_LOG/$1.boot"
_fab_run "$@" 0<&0 >>"$_LOG/$1.log" 2>&1 &
_M=$!
printf '%s\n' "$_M" > "$_LOG/$1.mpid"
_fab_stream "$1" "$_M" "" "${19}" || exit 141
wait "$_M"
_WRC=$?
[ ! -e "$_LOG/$1.exit" ] || rm -f -- "$_LOG/$1.mpid" 2>/dev/null || true
exit "$_WRC"
"#);

const REMOTE_OBSERVE_SH_BODY: &str = r#"
ATT="$1"; L="$HOME/fab/logs"
LOGB=0; [ -r "$L/$ATT.log" ] && LOGB=$(wc -c < "$L/$ATT.log" 2>/dev/null | tr -d ' ')
CPU=0; HAS_CPU=0; CPUSRC=
G=; [ -r "$L/$ATT.cgroup" ] && read -r G < "$L/$ATT.cgroup" 2>/dev/null
if [ -n "$G" ] && [ -r "$G/cpu.stat" ]; then
  U=$(awk '$1 == "usage_usec" {print $2; exit}' "$G/cpu.stat" 2>/dev/null)
  case "$U" in ''|*[!0-9]*) ;; *) CPU=$U; HAS_CPU=1; CPUSRC=scope;; esac
fi
if [ "$HAS_CPU" = 0 ] && [ -r "$L/$ATT.pid" ]; then
  read -r RPID < "$L/$ATT.pid" 2>/dev/null
  if [ -n "$RPID" ] && [ -r "/proc/$RPID/stat" ]; then
    TICKS=$(cat /proc/[0-9]*/stat 2>/dev/null | awk -v r="$RPID" '{pid=$1;sub(/.*\) /,"");ppid[pid]=$2;cpu[pid]=$12+$13+$14+$15;seen[pid]=1} END{if(!(r in seen)){print "-";exit}want[r]=1;ch=1;while(ch){ch=0;for(p in ppid)if((ppid[p] in want)&&!(p in want)){want[p]=1;ch=1}}for(p in want)s+=cpu[p];print s+0}')
    case "$TICKS" in ''|*[!0-9]*) ;; *) CPU=$((TICKS * 10000)); HAS_CPU=1;; esac
  fi
fi
[ "$HAS_CPU" = 1 ] || exit 3
EXP=-; SVC=
if [ -f "$R/hot/jobs/$ATT/expect" ]; then
  X=; read -r -n 9 X < <(_fab_read "$R/hot/jobs/$ATT/expect" "$R/hot/jobs/$ATT")
  case "$X" in service) SVC=1;; ''|0|*[!0-9]*|?????????) ;; *) EXP="$X";; esac
fi
WAIT=-; [ -r "$L/$ATT.wait" ] && read -r WAIT _ < "$L/$ATT.wait" 2>/dev/null
# A link of the job in the node's line for a link slot holds its room's link-queue lock (LINK_SLOTS_SH): waiting, not silent.
# The lock is asked of the file as opened, once it is the room's own; opening it is held to 5 s.
if [ "$WAIT" = - ] && [ -f "$R/hot/jobs/$ATT/link-queue" ]; then
  timeout 5 bash -c 'exec 3<"$2" && [ "$(readlink /proc/self/fd/3)" = "$3" ] && exec "$1" -E 75 -xn 3' _ "$_GH_LOCK" "$R/hot/jobs/$ATT/link-queue" "$(readlink -f -- "$R/hot/jobs/$ATT")/link-queue" 2>/dev/null
  [ "$?" = 75 ] && WAIT=link-slot
fi
# A resize door ask the engine has not answered (DOOR_SH): <seq>:<cores>:<release>.
ASK=-
if [ -r "$L/$ATT.resize-ask" ]; then
  AS=; AN=; AX=; AD=
  read -r AS AN AX _ < "$L/$ATT.resize-ask" 2>/dev/null
  [ -r "$L/$ATT.resize-done" ] && read -r AD < "$L/$ATT.resize-done" 2>/dev/null
  case "$AS:$AN:$AX" in *[!0-9:]*|:*|*::*|*:) ;; *) [ "$AS" = "$AD" ] || ASK="$AS:$AN:$AX";; esac
fi
# What its CPU reading misses: the room's docker launch witness (SANDBOX_SH's producer).
UNM=-; [ -e "$R/hot/jobs/$ATT/docker-witness" ] && UNM=docker
# The containers it started (the producer labels each) work and wait in the docker daemon's cgroups: their CPU
# goes in a line of its own below, and their processes are looked at for a lock with the job's.
PIDS=; [ -n "$G" ] && PIDS=$(cat "$G/cgroup.procs" 2>/dev/null)
# An absolute Docker path or standalone plugin never calls the PATH shim. A build's client in this scope is
# enough to name the wait, but only a launch witness justifies querying the daemon for labelled containers.
if [ "$WAIT" = - ]; then
  _fab_building() {
    local k w1 w2 p1 p2
    _fab_docker_words "$@"
    [ "$k" = build ] || [ "$w1:$w2" = compose:build ]
  }
  for P in $PIDS; do
    PR=${FABD_PROC_ROOT:-/proc}/$P
    # In ordinary jobs skip argument reads for unrelated processes. A witnessed plugin can rename itself.
    if [ "$UNM" != docker ]; then
      IFS= read -r COMM 2>/dev/null < "$PR/comm" || continue
      case "$COMM" in docker|docker-buildx|docker-compose) ;; *) continue;; esac
    fi
    CMD=(); mapfile -d '' -t CMD 2>/dev/null < "$PR/cmdline" || continue
    C0=${CMD[0]:-}
    case "${C0##*/}" in
      docker) ;;
      docker-compose|docker-buildx) # CLI plugins get a subcommand prefix; standalone invocations do not.
        PLUGIN=${C0##*docker-}
        [ "${CMD[1]:-}" = "$PLUGIN" ] || CMD=(docker "$PLUGIN" "${CMD[@]:1}");;
      *) continue;;
    esac
    _fab_building "${CMD[@]:1}" || continue
    WAIT=docker-build; break
  done
fi
BOX=; BM=
if [ "$UNM" = docker ]; then
  BOX=0; BOXES=$(_fab_boxes "$ATT") || { BOX=; BOXES=; }  # a list read in part is none
  for D in $BOXES; do
    U=$(awk '$1 == "usage_usec" {print $2; exit}' "$D/cpu.stat" 2>/dev/null)
    case "$U" in ''|*[!0-9]*) BOX=; break;; esac
    BOX=$((BOX + U)); PIDS="$PIDS $(cat "$D/cgroup.procs" 2>/dev/null)"
  done
  [ -z "$BOX" ] || _fab_boxmem "$BOXES"
  # Read whole, it misses nothing: every launch made a container of the attempt's label (an image build, compose and a start do not).
  [ -z "$BOX" ] || grep -qvx run "$R/hot/jobs/$ATT/docker-witness" 2>/dev/null || UNM=-
  [ -n "$BOX" ] || [ "$WAIT" != - ] || WAIT=docker
fi
# A process of it that waits for a file lock none of them holds waits for work elsewhere. One they hold themselves is a hang.
# Three reads, each judged alone: one read can miss a row that stands (fleetd_infra::fs::lock_table_reads).
[ "$WAIT" != - ] || ! awk -v pids="$(echo $PIDS)" 'BEGIN {n = split(pids, p, " "); for (i = 1; i <= n; i++) own[p[i]] = 1}
  FNR == 1 {split("", held)} $2 != "->" {held[$1] = $5; next} ($6 in own) && !(held[$1] in own) {found = 1; exit} END {exit !found}' /proc/locks /proc/locks /proc/locks 2>/dev/null || WAIT=file-lock
[ "$WAIT" != - ] || [ -z "$SVC" ] || WAIT=service
# Its hot-disk reading (WRITTEN_SH): room KiB, target KiB, seconds since the sample, target kind, the slot's bytes as
# leased, the target path. The engine's one claim function (disk_claim_of) credits it only under its own conditions.
_written "$ATT"
printf 'OBS %s %s %s %s %s %s %s %s %s %s %s %s\n' "${LOGB:-0}" "$CPU" "${EXP:--}" "${WAIT:--}" "$ASK" "$UNM" "${WR:--}" "${WTK:--}" "${WA:--}" "$TKIND" "${LB:--}" "${TD:--}"
# Its own line, after OBS so OBS keeps its trailing target path: the CPU above is the scope's whole-life cgroup counter.
[ "$CPUSRC" = scope ] && echo "CPUSRC scope"
[ -n "$BOX" ] && echo "boxcpu-v1 $BOX"
# The memory it and its containers hold beside their files, which its claim counts it less for, and what its RAM tmp holds as its run's sampler
# last read it (JOB_MEM_SH: `<most> <now>`, a third word once it ended), each its own line too.
[ -n "$G" ] && _fab_jobmem "$G" && echo "memused-v1 $((JM + ${BM:-0}))"
TP=; TN=; TF=; [ -r "$L/$ATT.tmpuse" ] && read -r -n 64 TP TN TF < "$L/$ATT.tmpuse" 2>/dev/null
case "$TN$TF" in ''|*[!0-9]*|????????????????????*) ;; *) [ -n "$TF" ] || echo "tmpused-v1 $TN";; esac
# What it and its containers have written, for the heavy-writer notice: its scope's io.stat (_fab_waits, whose last word
# is the drives) and its containers' as its sampler last kept them (boxio-v1).
[ -n "$G" ] && { printf 'ownio-v1 '; _fab_waits "$G"; echo; } 2>/dev/null
XR=; [ -r "$L/$ATT.boxio" ] && read -r -n 4096 XR 2>/dev/null < "$L/$ATT.boxio" && echo "boxio-v1 $XR"
# Keep OBS (including its trailing target path) intact. Only this scope's hot-device wbytes count.
[ -n "$G" ] && [ -r "$G/io.stat" ] && _fab_hot_io "$R/hot" "$G" 2>/dev/null || :
"#;

const REMOTE_SNAPSHOT_SH: &str = r#"
ATT="$1"; WHY="$2"; L="$HOME/fab/logs"; PIDS=""
# gdb's share of the seconds the caller waits for this answer. An answer past that wait is dropped whole: no processes, no threads.
GDB_UNTIL=$((SECONDS + ${3:-20}))
G=; [ -r "$L/$ATT.cgroup" ] && read -r G < "$L/$ATT.cgroup" 2>/dev/null
if [ -n "$G" ] && [ -r "$G/cgroup.procs" ]; then
  PIDS=$(tr '\n' ' ' 2>/dev/null < "$G/cgroup.procs")
elif [ -r "$L/$ATT.pid" ]; then
  read -r RPID < "$L/$ATT.pid" 2>/dev/null
  [ -n "$RPID" ] && PIDS=$(cat /proc/[0-9]*/stat 2>/dev/null | awk -v r="$RPID" '{pid=$1;sub(/.*\) /,"");ppid[pid]=$2;seen[pid]=1} END{if(!(r in seen))exit;want[r]=1;ch=1;while(ch){ch=0;for(p in ppid)if((ppid[p] in want)&&!(p in want)){want[p]=1;ch=1}}for(p in want)print p}' | tr '\n' ' ')
fi
COUNT=$(printf '%s\n' $PIDS | awk 'NF{c++} END{print c+0}')
ORDER=$(awk -v L="$PIDS" 'BEGIN{n=split(L,P," ");
  for(i=1;i<=n;i++){ f="/proc/" P[i] "/stat"; if((getline s < f)>0){ close(f); sub(/.*\) /,"",s); split(s,F," "); ppid[P[i]]=F[2]+0; st[P[i]]=F[20]+0; have[P[i]]=1 } }
  for(i=1;i<=n;i++){ if(!(P[i] in have))continue; d=0; p=P[i]; while(((ppid[p] in have)) && d<64){ d++; p=ppid[p] } printf "%d %d %d\n", d, st[P[i]], P[i] }
}' | sort -k1,1nr -k2,2nr | awk '{print $3}' | tr '\n' ' ')
for P in $PIDS; do case " $ORDER " in *" $P "*) ;; *) ORDER="$ORDER $P";; esac; done
# The newest processes of the job (at most 3), by stat field 22 (starttime): gdb is held to a few, so a snapshot never
# pays for hundreds of threads it did not ask for.
GDBPIDS=$(for PID in $PIDS; do S=$(awk '{sub(/.*\) /,""); print $20}' "/proc/$PID/stat" 2>/dev/null); case "$S" in ''|*[!0-9]*) ;; *) printf '%s %s\n' "$S" "$PID";; esac; done | sort -rn | head -3 | awk '{print $2}' | tr '\n' ' ')
NOWMS=$(($(date +%s 2>/dev/null || echo 0) * 1000))
printf 'fab-node: process snapshot of %s processes%s, %sms\n' "$COUNT" "$WHY" "$NOWMS"
# Read to EOF, not the first newline. Only the final LF belongs to proc.
_thread_field() {
  local value=
  IFS= read -r -d '' value 2>/dev/null < "$1" || :
  value=${value%$'\n'}
  printf -v "$2" '%s' "${value//[[:cntrl:][:space:]]/_}"
}
DEEPEST=
for PID in $ORDER; do
  if [ ! -r "/proc/$PID/stat" ]; then printf 'pid %s: gone\n' "$PID"; continue; fi
  META=$(awk '{sub(/.*\) /,""); print $1, $2}' "/proc/$PID/stat" 2>/dev/null)
  ST=$(printf '%s' "$META" | awk '{print $1}'); PP=$(printf '%s' "$META" | awk '{print $2}')
  WC=$(tr -d '\n' 2>/dev/null < "/proc/$PID/wchan"); [ -n "$WC" ] || WC="-"
  # One line, at most 300 bytes: a wrapper's own script used to print hundreds of lines of its command line and eat
  # the whole cap. The deepest process is named on its own line first, whatever the cap does after it.
  AV=$(tr '\000\012\015' '   ' 2>/dev/null < "/proc/$PID/cmdline" | awk '{s=""; for(i=1;i<=NF;i++) s=s (i>1?" ":"") $i; if(length(s)>300) s=substr(s,1,300) "..."; print s}'); [ -n "$AV" ] || AV="?"
  if [ -z "$DEEPEST" ]; then DEEPEST="$PID"; printf 'deepest: pid %s argv %s\n' "$PID" "$AV"; fi
  printf 'pid %s ppid %s state %s wchan %s argv %s\n' "$PID" "${PP:-?}" "${ST:-?}" "$WC" "$AV"
  STK=$(awk 'NF{printf "%s%s", sep, $0; sep=" | "}' "/proc/$PID/stack" 2>/dev/null)
  [ -n "$STK" ] || STK="unreadable"
  printf '  stack: %s\n' "$STK"
  # Where its threads stand: gdb's user stacks of the newest processes, and every thread's name and wchan (a box without
  # gdb, or with ptrace closed there, still reads both).
  NOSTACKS=
  case " $GDBPIDS " in *" $PID "*)
    if command -v gdb >/dev/null 2>&1; then
      LEFT=$((GDB_UNTIL - SECONDS)); [ "$LEFT" -le 20 ] || LEFT=20
      GOUT=; GRC=124
      [ "$LEFT" -le 0 ] || { GOUT=$(timeout -k 1 "$LEFT" gdb -batch -p "$PID" -ex 'thread apply all bt 12' 2>/dev/null); GRC=$?; }
      # Only real backtrace frames count: a line whose first character is a hash sign is a frame. gdb's
      # "Could not attach to process" (ptrace closed there) has none.
      if printf '%s\n' "$GOUT" | grep -q '^#'; then printf '  threads of %s (gdb, thread apply all bt 12):\n' "$PID"; printf '%s\n' "$GOUT" | sed 's/^/    /'
      elif [ "$GRC" = 124 ] || [ "$GRC" = 137 ]; then NOSTACKS='gdb did not answer in the time this call had'
      else NOSTACKS='gdb may not attach here'; fi
    else NOSTACKS='no gdb'; fi
  ;; esac
  # TID:NAME:WCHAN. NAME is what the program called the thread (a Rust test's: its test, 15 bytes of it), its spaces as `_`.
  TW=
  for T in /proc/$PID/task/*; do
    [ -d "$T" ] || continue
    _thread_field "$T/comm" N
    _thread_field "$T/wchan" W
    TW="$TW${T##*/}:${N:--}:${W:--} "
  done
  [ -n "$TW" ] && printf '  threads of %s: %s\n' "$PID" "${TW% }"
  # A snapshot silent about its own missing stacks reads as if there were none to read.
  [ -z "$NOSTACKS" ] || printf '  no stacks of %s: %s\n' "$PID" "$NOSTACKS"
done
printf 'locks on files under %s: none\n' "$R/hot/jobs/$ATT"
"#;

const REMOTE_CANCEL_SH: &str = concat!(include_str!("warm_writes.sh"), room_rm_sh!(), r#"
KEY="$1"; GRACE="${2:-1}"
case "$KEY" in ''|*[!A-Za-z0-9_.-]*|-*|*..*) exit 2;; esac
case "$GRACE" in ''|*[!0-9]*) GRACE=1;; esac
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"; export XDG_RUNTIME_DIR
: "${DBUS_SESSION_BUS_ADDRESS:=unix:path=${XDG_RUNTIME_DIR}/bus}"; export DBUS_SESSION_BUS_ADDRESS
L="$HOME/fab/logs"; STOPPED=0; CONT_LEFT=0; SCOPE_ALIVE=0
# A run that wrote its exit ended by itself: a word that it was stopped would hide that exit for good.
if [ ! -e "$L/$KEY.exit" ] && { [ -e "$L/$KEY.spec" ] || [ -e "$L/$KEY.cgroup" ] || [ -e "$L/$KEY.pid" ] || [ -e "$L/$KEY.mpid" ]; }; then
  printf 'cancel\n' > "$L/$KEY.kill-intent" 2>/dev/null || true
  _fab_writes "$L/$KEY" "$KEY"
fi
if command -v systemctl >/dev/null 2>&1 && { [ -S "${XDG_RUNTIME_DIR}/systemd/private" ] || [ -S "${XDG_RUNTIME_DIR}/bus" ]; }; then
  for U in "fab-$KEY.scope" "$KEY.service"; do
    ST=$(systemctl --user show -p ActiveState --value -- "$U" 2>/dev/null || true)
    case "$ST" in
      active|activating|deactivating|reloading)
        STOPPED=1
        systemctl --user stop --no-block -- "$U" 2>/dev/null || true
        LIM=$(( (GRACE + 2) * 5 )); I=0
        while [ "$I" -lt "$LIM" ]; do
          ST=$(systemctl --user show -p ActiveState --value -- "$U" 2>/dev/null || true)
          case "$ST" in ''|inactive|failed) break;; esac
          sleep 0.2; I=$((I + 1))
        done
        case "$ST" in ''|inactive|failed) ;; *) systemctl --user kill --signal=SIGKILL -- "$U" 2>/dev/null || true;; esac;;
    esac
  done
fi
if [ ! -e "$L/$KEY.exit" ] && [ -r "$L/$KEY.cgroup" ]; then
  CG=; read -r CG < "$L/$KEY.cgroup" 2>/dev/null || true
  case "$CG" in *..*) CG= ;; /sys/fs/cgroup/*/"$KEY.service"|/sys/fs/cgroup/*/"fab-$KEY.scope") ;; *) CG= ;; esac
  if [ -n "$CG" ] && [ ! -L "$CG" ] && [ -r "$CG/cgroup.procs" ]; then
    CPIDS=$(tr '\n' ' ' 2>/dev/null < "$CG/cgroup.procs" || true)
    if [ -n "${CPIDS// /}" ]; then
      STOPPED=1; kill -TERM $CPIDS 2>/dev/null || true; sleep "$GRACE"
      if [ -w "$CG/cgroup.kill" ]; then printf '1\n' > "$CG/cgroup.kill" 2>/dev/null || true
      else CPIDS=$(tr '\n' ' ' 2>/dev/null < "$CG/cgroup.procs" || true); [ -n "${CPIDS// /}" ] && kill -KILL $CPIDS 2>/dev/null || true; fi
    fi
  fi
fi
if [ ! -e "$L/$KEY.exit" ] && [ -r "$L/$KEY.pid" ]; then
  RPID=; read -r RPID < "$L/$KEY.pid" 2>/dev/null || true
  case "$RPID" in ''|*[!0-9]*) RPID= ;; esac
  if [ -n "$RPID" ] && [ "$RPID" -gt 1 ] && [ -d "/proc/$RPID" ]; then
    # Only the run's own mark names it: a pid that cannot be read may be another login's by now, and its children ours.
    if tr '\0' '\n' 2>/dev/null < "/proc/$RPID/environ" | grep -Fxq "FAB_ATTEMPT_ID=$KEY"; then
      KPIDS=$(cat /proc/[0-9]*/stat 2>/dev/null | awk -v r="$RPID" '{pid=$1;sub(/.*\) /,"");st[pid]=$1;ppid[pid]=$2;seen[pid]=1} END{if(!(r in seen))exit;want[r]=1;ch=1;while(ch){ch=0;for(p in ppid)if((ppid[p] in want)&&!(p in want)){want[p]=1;ch=1}}for(p in want)if(st[p]!="Z")print p}')
      if [ -n "$KPIDS" ]; then
        STOPPED=1; kill -TERM $KPIDS 2>/dev/null || true; sleep "$GRACE"; kill -KILL $KPIDS 2>/dev/null || true
      fi
    fi
  fi
fi
# The daemon starts a container, so stopping the run leaves it running (node_gc_remote.sh's docker class removes it only
# after its grace): stop the containers this attempt's own docker producer labelled (SANDBOX_SH stamps fab.attempt and
# fab.root), before the word below. An object without both labels, or of another root, is never touched.
if command -v docker >/dev/null 2>&1; then
  IDS=$(timeout 20 docker ps -q --no-trunc --filter "label=fab.attempt=$KEY" --filter "label=fab.root=$R" 2>/dev/null)
  DKRC=$?
  # A failed or hung list is not an empty one: say so, rather than let the cancel read silence as nothing left.
  if [ "$DKRC" -ne 0 ]; then
    CONT_LEFT=1
    printf 'fabd-node: cancel could not read the containers of %s (docker ps exit %s); gc names what stays\n' "$KEY" "$DKRC"
    printf 'fabd-node: cancel could not read the containers of %s (docker ps exit %s); gc names what stays\n' "$KEY" "$DKRC" >> "$L/$KEY.log" 2>/dev/null || true
  elif [ -n "${IDS// /}" ]; then
    STOPPED=1
    for ID in $IDS; do timeout 20 docker stop -t "$GRACE" -- "$ID" >/dev/null 2>&1 || timeout 20 docker kill -- "$ID" >/dev/null 2>&1 || true; done
    LEFT=$(timeout 20 docker ps -q --no-trunc --filter "label=fab.attempt=$KEY" --filter "label=fab.root=$R" 2>/dev/null)
    LR=$?
    if [ "$LR" -ne 0 ]; then
      CONT_LEFT=1
      printf 'fabd-node: cancel could not re-read the containers of %s after stopping (docker ps exit %s); gc names what stays\n' "$KEY" "$LR"
      printf 'fabd-node: cancel could not re-read the containers of %s after stopping (docker ps exit %s); gc names what stays\n' "$KEY" "$LR" >> "$L/$KEY.log" 2>/dev/null || true
    elif [ -n "${LEFT// /}" ]; then
      CONT_LEFT=1
      LEFT=${LEFT//$'\n'/ }
      printf 'fabd-node: cancel left container(s) of %s running: %s\n' "$KEY" "$LEFT"
      printf 'fabd-node: cancel left container(s) of %s running: %s\n' "$KEY" "$LEFT" >> "$L/$KEY.log" 2>/dev/null || true
    fi
  fi
fi
rmdir "$R/claims/$KEY" 2>/dev/null || true
# Remove the attempt's room when its processes/scope are stopped and its monitor (_fab_run) is not running its own
# teardown. Respect .fab-keep, socket-retained, and preserve any room with an unresolved hot-quota lease.
MP_ALIVE=0
if [ -r "$L/$KEY.mpid" ] && read -r MP < "$L/$KEY.mpid" 2>/dev/null; then
  case "$MP" in
    ''|*[!0-9]*) ;;
    *) if [ -r "/proc/$MP/cmdline" ] && tr '\0' '\n' < "/proc/$MP/cmdline" 2>/dev/null | grep -Fxq -- "$KEY"; then MP_ALIVE=1; fi;;
  esac
fi
if [ "$MP_ALIVE" = 0 ] && [ "$CONT_LEFT" = 0 ] && command -v systemctl >/dev/null 2>&1 && { [ -S "${XDG_RUNTIME_DIR}/systemd/private" ] || [ -S "${XDG_RUNTIME_DIR}/bus" ]; }; then
  for U in "fab-$KEY.scope" "$KEY.service"; do
    case "$(systemctl --user show -p ActiveState --value -- "$U" 2>/dev/null || true)" in
      inactive|failed) ;;
      *) SCOPE_ALIVE=1;;
    esac
  done
fi
if [ "$MP_ALIVE" = 0 ] && [ "$CONT_LEFT" = 0 ] && [ "$SCOPE_ALIVE" = 0 ] &&
   { [ -e "$R/hot/jobs/$KEY" ] || [ -L "$R/hot/jobs/$KEY" ]; } &&
   [ ! -e "$L/$KEY.quota-pending" ] && [ ! -L "$L/$KEY.quota-pending" ] &&
   [ ! -e "$L/$KEY.keep" ] && [ ! -L "$L/$KEY.keep" ] &&
   [ ! -e "$R/hot/jobs/$KEY/.fab-keep" ] && [ ! -L "$R/hot/jobs/$KEY/.fab-keep" ] &&
   [ ! -e "$R/hot/jobs/$KEY/socket-retained" ] && [ ! -L "$R/hot/jobs/$KEY/socket-retained" ] &&
   [ ! -e "$L/$KEY.socket-retained" ] && [ ! -L "$L/$KEY.socket-retained" ]; then
  QUOTA_HELD=0
  if [ -d "$R/hot/jobs/$KEY" ] && [ ! -L "$R/hot/jobs/$KEY" ]; then
    QGID=$(stat -c '%g' -- "$R/hot/jobs/$KEY" 2>/dev/null || true)
    case "$QGID" in
      ''|*[!0-9]*) QUOTA_HELD=1;;
      *)
        if [ "$QGID" -ge 610000 ] && [ "$QGID" -le 619999 ]; then
          QBIN="${FAB_QUOTA_BIN:-/usr/local/sbin/fab-quota}"
          QROOT=$(readlink -f -- "$R/hot/jobs" 2>/dev/null || true)
          if [ ! -x "$QBIN" ] || [ -z "$QROOT" ] || ! sudo -n "$QBIN" clear "$QROOT" "$KEY" "$QGID" >/dev/null 2>&1; then
            QUOTA_HELD=1
          fi
        fi;;
    esac
  fi
  if [ "$QUOTA_HELD" = 0 ]; then
    ATT="$KEY"; SCRATCH="$R/hot/jobs/$KEY"; _LOG="$L"; _fab_room_rm
    rm -rf -- "$R/cold/jobs/$KEY" 2>/dev/null || true
  fi
fi
if [ "$STOPPED" = 1 ]; then echo STOPPED; else echo ABSENT; fi
exit 0
"#);

const REMOTE_RESIZE_SH: &str = r#"
ATT="$1"; CORES="$2"; WEIGHT="$3"; QUOTA="$4"; ISO="$5"; GATE="$6"; RESV="$7"; SLICE="$8"; _LOG="$HOME/fab/logs"
: "${XDG_RUNTIME_DIR:=/run/user/$(id -u)}"; export XDG_RUNTIME_DIR
[ -e "$_LOG/$ATT.exit" ] || printf '%s\n' "$CORES" > "$HOME/fab/logs/$ATT.grant" 2>/dev/null || true
if [ -S "${XDG_RUNTIME_DIR}/systemd/private" ] && command -v systemctl >/dev/null 2>&1; then
  if systemctl --user set-property "fab-$ATT.scope" "CPUWeight=$WEIGHT" ${QUOTA:+"CPUQuota=$QUOTA"} 2>/dev/null; then echo "fabd-node: RESIZED $ATT"
  else echo "fabd-node: NOTE: fab-$ATT.scope kept its CPUWeight/CPUQuota: set-property refused"; fi
  [ -n "$ISO" ] && [ -n "$GATE" ] && [ -n "$SLICE" ] && _gh_locked "" ""
fi
"#;

/// A unit is Cargo's own build-dir unit (Cargo 1.100 layout): <profile>/build/<package>/<16 hex>/, holding only
/// fingerprint/, out/ and run/, its fingerprint/<name>.json naming its config (rustc, profile, target, features, path,
/// rustflags, config, compile_kind) and the fingerprints of the units it depends on, and fingerprint/<name> holding its
/// own fingerprint (the u64 in little-endian hex). The sweep keeps:
///   - every unit this run wrote or read (mtime or atime at or after the lease start); a run that left no unit in the
///     slot is no evidence of what is live, and the slot is left whole;
///   - per crate unit (profile, package, target name) its newest node.gc_keep_generations configs, and in each the newest
///     node.warm_slot_keep_per_crate units by mtime (one per config at the slot cap, before the hard trim);
///   - every unit a kept unit depends on, by Cargo's own dependency fingerprints, to closure;
///   - a unit with no fingerprint yet or an empty one (incomplete or failed: Cargo rebuilds it anyway), every unit
///     of a package whose evidence is unknown (a part beside fingerprint/out/run, an unread or unparsed fingerprint),
///     and every unit of a profile in the older .fingerprint layout.
///
/// Everything else goes, its fingerprint first, so a cut-short removal leaves a unit Cargo rebuilds, never one it trusts.
/// The census is bounded by job.target_slot_cap_measure_s, and an unread or cut-short census removes nothing.
///
/// A slot still at its cap after that sweep is trimmed under it, never emptied while its units can meet it. With
/// NEED bytes to free (7th argument, the census kept from the sweep the 8th) the plan is the units to give up,
/// least recently used first (by when their outputs were last written or read: a sweep reads every fingerprint
/// itself): those this run neither used nor depends on, then this run's own (none of these with a 9th argument), a
/// unit always after every unit that depends on it, so what stays never waits on a unit that went.
///
/// `_sw_plan SLOT LEASE_START KEEP GENERATIONS BOUND_S PLAN` writes PLAN: a "# ..." summary line, then the units to
/// remove (each as <unit>/fingerprint then <unit>, relative to SLOT); it returns 1 with a "# skip: ..." line when
/// nothing may go. `_sw_apply SLOT PLAN` removes them, and the names outside build/ Cargo hard-linked their files to
/// (<profile>/<binary>): it links them again at the next build, and left alone they would hold the bytes.
const SLOT_SWEEP_SH: &str = r##"
_SW_HEX='function hexle(d,   x, q, r, i, k, h, o) {
  if (d in HX) return HX[d]
  h = ""; x = d
  while (x != "" && x != "0") {
    q = ""; r = 0
    for (i = 1; i <= length(x); i++) { r = r * 10 + substr(x, i, 1); k = int(r / 16); r -= k * 16; if (q != "" || k > 0) q = q k }
    h = substr("0123456789abcdef", r + 1, 1) h; x = q
  }
  while (length(h) < 16) h = "0" h
  o = ""
  if (length(h) == 16) for (i = 15; i >= 1; i -= 2) o = o substr(h, i, 2)
  HX[d] = o; return o
}
'
_SW_AWK="$_SW_HEX"'
function word(w) { return w != "" && w != "." && w != ".." && w !~ /[^A-Za-z0-9._+-]/ }
function hash16(h) { return length(h) == 16 && h !~ /[^0-9a-f]/ }
function jval(s, key,   p, i, n, c, st, d, q) {
  p = index(s, "\"" key "\":"); if (!p) return ""
  i = p + length(key) + 3; n = length(s); c = substr(s, i, 1); st = i
  if (c == "\"") {
    for (i++; i <= n; i++) { c = substr(s, i, 1); if (c == "\\") i++; else if (c == "\"") return substr(s, st, i - st + 1) }
    return ""
  }
  if (c == "[" || c == "{") {
    d = 0; q = 0
    for (; i <= n; i++) {
      c = substr(s, i, 1)
      if (q) { if (c == "\\") i++; else if (c == "\"") q = 0 }
      else if (c == "\"") q = 1
      else if (c == "[" || c == "{") d++
      else if (c == "]" || c == "}") { d--; if (d == 0) return substr(s, st, i - st + 1) }
    }
    return ""
  }
  while (i <= n && substr(s, i, 1) !~ /[,}]/) i++
  return substr(s, st, i - st)
}
function top(list, cnt, val, out,   a, m, i, j, bi, best, ch) {
  m = split(list, a, LS)
  for (j = 1; j <= cnt; j++) {
    bi = 0
    for (i = 1; i <= m; i++) if (a[i] != "" && !(a[i] in ch) && (bi == 0 || val[a[i]] > best || (val[a[i]] == best && a[i] > a[bi]))) { bi = i; best = val[a[i]] }
    if (!bi) break
    ch[a[bi]] = 1; out[a[bi]] = 1
  }
}
function trim(   u, i, j, nd, no, dd, ow, x, w, bi, bw, bt, t, got, n, nr) {
  for (u in C) { nd = split(DEPS[u], dd, " "); for (i = 1; i <= nd; i++) { x = hexle(dd[i]); no = (x in OWN) ? split(OWN[x], ow, LS) : 0; for (j = 1; j <= no; j++) WAIT[ow[j]]++ } }
  got = 0; n = 0; nr = 0
  while (got < NEED) {
    bi = ""
    for (u in U) {
      if (u in GO) continue
      w = (u in KEEP) ? 2 : 0; if (WAIT[u] > 0) w++
      t = (u in OT) ? OT[u] : MT[u] + 0
      if (bi == "" || w < bw || (w == bw && (t < bt || (t == bt && u < bi)))) { bi = u; bw = w; bt = t }
    }
    if (bi == "" || (SPARE != "" && bw >= 2)) break
    GO[bi] = 1; OUT[++n] = bi; got += SZ[bi]; if (bi in KEEP) nr++
    nd = (bi in C) ? split(DEPS[bi], dd, " ") : 0
    for (i = 1; i <= nd; i++) { x = hexle(dd[i]); no = (x in OWN) ? split(OWN[x], ow, LS) : 0; for (j = 1; j <= no; j++) WAIT[ow[j]]-- }
  }
  if (!n) { print "# skip: no Cargo unit in the slot"; return }
  printf "# %d of %d units, least recently used first, %d of them this run used\n", n, NU, nr
  for (i = 1; i <= n; i++) { print OUT[i] "/fingerprint"; print OUT[i] }
}
BEGIN { T0 += 0; LS = "\001"; DEPRE = "\\[[0-9]+,\"[^\"]*\",(true|false),[0-9]+\\]"; NK = split("rustc profile target features declared_features path rustflags config compile_kind", KEYS, " ") }
{
  t = $1; m = $2 + 0; a = $3 + 0; p = substr($0, length($1) + length($2) + length($3) + 4); n = split(p, s, "/")
  if (t == "F") { if (n >= 2 && s[n] == ".fingerprint") { pp = s[1]; for (j = 2; j < n; j++) pp = pp "/" s[j]; OLD[pp] = 1 }; next }
  if (n >= 4 && s[2] == "build") b = 2; else if (n >= 5 && s[3] == "build") b = 3; else next
  pr = (b == 2) ? s[1] : s[1] "/" s[2]; pk = s[b + 1]; h = s[b + 2]
  if (!word(s[1]) || (b == 3 && !word(s[2])) || !word(pk) || !hash16(h)) next
  u = pr "/build/" pk "/" h; P[u] = pr SUBSEP pk
  if (t == "S") { SZ[u] += m * 512; next }
  if (t == "X") { if (n == b + 2) LIVE_U[u] = 1; next }
  if (n == b + 2) { if (t == "d") U[u] = 1; else BAD[pr SUBSEP pk] = "unit " u " is not a directory"; next }
  part = s[b + 3]
  if (n == b + 3) { if (t != "d" || (part != "fingerprint" && part != "out" && part != "run")) BAD[pr SUBSEP pk] = "unknown unit part " u "/" part; next }
  if (!(u in MT) || m > MT[u]) MT[u] = m
  if (!(u in AT) || a > AT[u]) AT[u] = a
  if (t == "f" && part != "fingerprint") { if (m > OT[u]) OT[u] = m; if (a > OT[u]) OT[u] = a }
  if (part == "fingerprint" && n == b + 4) {
    if (t != "f") BAD[pr SUBSEP pk] = "non-file in fingerprint " u
    else { FP[u SUBSEP s[n]] = 1; if (s[n] ~ /\.json$/) { if (u in JS) BAD[pr SUBSEP pk] = "two fingerprints in " u; JS[u] = s[n] } }
  }
}
END {
  if (NEED > 0) for (u in U) if (!(u in LIVE_U)) GONE[u] = 1
  for (u in GONE) delete U[u]
  for (u in U) {
    NU++; pp = P[u]
    if (MT[u] >= T0 || AT[u] >= T0) RUN[u] = 1
    if (!(u in JS)) { NI++; continue }
    nm = substr(JS[u], 1, length(JS[u]) - 5); f = S "/" u "/fingerprint/" JS[u]; txt = ""; ok = 1
    if (!((u SUBSEP JS[u]) in FP) || !((u SUBSEP nm) in FP)) { BAD[pp] = "unread fingerprint " u; continue }
    while ((rc = (getline ln < f)) > 0) txt = txt ln
    if (rc < 0) ok = 0
    close(f)
    hf = S "/" u "/fingerprint/" nm; own = ""
    if ((getline own < hf) < 0) ok = 0
    close(hf); gsub(/[ \t\r]/, "", own)
    if (ok && own == "") { NI++; continue }
    if (!ok || !hash16(own)) { BAD[pp] = "unread fingerprint " u; continue }
    cfg = ""
    for (k = 1; k <= NK; k++) { v = jval(txt, KEYS[k]); if (v == "" && k <= 3) { cfg = ""; break }; cfg = cfg "|" v }
    r = jval(txt, "deps"); left = r; gsub(DEPRE, "", left)
    if (cfg == "" || r == "" || left !~ /^[][,]*$/) { BAD[pp] = "unparsed fingerprint " u; continue }
    ds = ""
    while (match(r, DEPRE)) { e = substr(r, RSTART, RLENGTH); r = substr(r, RSTART + RLENGTH); sub(/\]$/, "", e); sub(/.*,/, "", e); ds = ds " " e }
    DEPS[u] = ds; OWN[own] = (own in OWN) ? OWN[own] LS u : u; C[u] = 1; NC++
    fid = pp SUBSEP nm SUBSEP cfg; cid = pp SUBSEP nm
    MEM[fid] = MEM[fid] LS u
    if (!(fid in FN)) { FN[fid] = MT[u]; CFG[cid] = CFG[cid] LS fid } else if (MT[u] > FN[fid]) FN[fid] = MT[u]
  }
  for (u in RUN) { KEEP[u] = 1; NRUN++ }
  for (u in C) if (MT[u] >= T0) NBUILT++
  for (b in BAD) { NB++; why = BAD[b] }
  for (o in OLD) NO++
  if (B != "") { printf "%d %d\n", NBUILT + 0, NO + 0 > B; close(B) }
  if (!NU && NO && NEED <= 0) { print "# skip: an older cargo laid it out, which this sweep does not read; a slot at its cap is trimmed by the unit"; exit 0 }
  if (!NRUN && NEED <= 0) { printf "# skip: this run left no unit in the slot (%d units)\n", NU; exit 0 }
  for (c in CFG) top(CFG[c], G, FN, LIVE)
  for (fid in LIVE) top(MEM[fid], K, MT, KEEP)
  sp = 0; for (u in KEEP) ST[++sp] = u
  while (sp > 0) {
    u = ST[sp--]; nd = split(DEPS[u], dd, " ")
    for (i = 1; i <= nd; i++) {
      x = hexle(dd[i]); if (!(x in OWN)) { NM++; continue }
      no = split(OWN[x], ow, LS)
      for (j = 1; j <= no; j++) if (!(ow[j] in KEEP)) { KEEP[ow[j]] = 1; ST[++sp] = ow[j] }
    }
  }
  if (NEED > 0) { trim(); exit 0 }
  for (u in C) {
    split(P[u], q, SUBSEP)
    if ((u in KEEP) || (P[u] in BAD) || (q[1] in OLD)) continue
    GO[u] = 1; ND++
  }
  printf "# units %d, this run %d, incomplete %d, unknown packages %d%s, older-layout profiles %d, unresolved deps %d: %d superseded\n", NU, NRUN, NI, NB, (NB ? " (" why ")" : ""), NO, NM, ND
  for (u in GO) { print u "/fingerprint"; print u }
}'
_sw_plan() {
  local fa=(. -xdev -mindepth 2 -maxdepth 7 '(' -name .fingerprint -prune -printf 'F 0 0 %P\n' ')' -o '(' -path './*/build/*' -printf '%y %T@ %A@ %P\n' ')') rc head= need=${7:-0} c=${8:-$6.census} live= bf=
  [ "$need" != 0 ] || { _SW_BUILT=; _SW_OLD=; bf="$6.built"; }
  if [ ! -d "$1" ] || [ -L "$1" ]; then printf '# skip: the slot is not a directory\n' > "$6"; return 1; fi
  # A census a trim may follow ($8, kept for it) also reads what each unit holds, however deep (S: 512-byte blocks).
  [ -z "$8" ] || fa=(. -xdev -mindepth 2 '(' -name .fingerprint -prune -printf 'F 0 0 %P\n' ')' -o '(' -path './*/build/*' -printf '%y %T@ %A@ %P\nS %b 0 %P\n' ')')
  if [ -s "$c" ]; then rc=0
  elif [ "$5" -gt 0 ] 2>/dev/null; then ( cd -- "$1" && timeout "$5" find "${fa[@]}" ) > "$c" 2>/dev/null; rc=$?
  else ( cd -- "$1" && find "${fa[@]}" ) > "$c" 2>/dev/null; rc=$?; fi
  # The census may be older than an earlier plan's removals: X names the units still there.
  if [ "$rc" = 0 ] && [ "$need" != 0 ]; then
    live="$6.live"; ( cd -- "$1" && find . -xdev -mindepth 4 -maxdepth 5 -path './*/build/*' -type d -printf 'X 0 0 %P\n' ) > "$live" 2>/dev/null
  fi
  if [ "$rc" = 0 ]; then
    if [ "$5" -gt 0 ] 2>/dev/null; then timeout "$5" awk -v S="$1" -v T0="$2" -v K="$3" -v G="$4" -v NEED="$need" -v SPARE="${9:-}" -v B="$bf" "$_SW_AWK" ${live:+"$live"} "$c" > "$6"
    else awk -v S="$1" -v T0="$2" -v K="$3" -v G="$4" -v NEED="$need" -v SPARE="${9:-}" -v B="$bf" "$_SW_AWK" ${live:+"$live"} "$c" > "$6"; fi
    rc=$?; [ "$rc" = 0 ] || printf '# skip: the plan did not finish (awk exit %s)\n' "$rc" > "$6"
  else printf '# skip: the census did not finish (find exit %s)\n' "$rc" > "$6"; rm -f -- "$c"; fi
  [ -n "$bf" ] && { [ -r "$bf" ] && read -r _SW_BUILT _SW_OLD < "$bf" 2>/dev/null; rm -f -- "$bf"; }
  rm -f -- "$6.census" "$6.live"
  read -r head < "$6" 2>/dev/null
  case "$head" in '# skip'*|'') return 1;; esac
}
_sw_incremental() {  # a plan of slot $1's incremental folders (<profile>/incremental/<crate>, or under a <target triple>/, as units_of in
  # node_gc_remote.sh), least recently used first, enough to free $2 bytes, read within $3 s, to $4; with $5
  # only those last used before that time; 1 when it has none
  timeout "$3" find "$1" -xdev -mindepth 3 -path '*/incremental/*' -printf '%y\t%T@\t%A@\t%b\t%P\n' 2>/dev/null | awk -F '\t' -v OFS='\t' -v before="${5:-0}" '
    { n = split($5, s, "/")
      if (n >= 3 && s[2] == "incremental") k = s[1] "/incremental/" s[3]
      else if (n >= 4 && s[3] == "incremental") k = s[1] "/" s[2] "/incremental/" s[4]
      else next
      t = $2 + 0; if ($1 == "f" && $3 + 0 > t) t = $3 + 0
      if (!(k in M) || t > M[k]) M[k] = t
      B[k] += $4 * 512 }
    END { for (k in M) if (!before || M[k] < before) printf "%.9f\t%d\t%s\n", M[k], B[k], k }' | _sw_oldest "$2" "incremental folders" > "$4"
}
_sw_oldest() {  # of "<last used>\t<bytes>\t<path>" lines, the oldest that make $1 bytes, a plan of $2; 1 when there is none
  sort -t "$(printf '\t')" -k1,1n | awk -F '\t' -v need="$1" -v what="$2" 'got < need { got += $2; P[++n] = $3 }
    END { if (!n) exit 1; printf "# %d %s, least recently used first\n", n, what; for (i = 1; i <= n; i++) print P[i] }'
}
_sw_cache() {  # a plan of files of slot $1's own cache (SANDBOX_SH), as _sw_incremental. A folder a kept build output links from
  # stays, or its unit would link from nothing. Go's cache goes file by file: go builds a missing entry again
  # (cache.go GetFile). Any other tool may keep an index of its files and trust it, so its folder goes as one.
  local keep
  keep=$(find "$1" -xdev -mindepth 3 -maxdepth 7 -type f -size +0 \( -path '*/build/*/run/stdout' -o -path '*/build/*/output' \) \
    -exec sed -nE 's#^cargo::?rustc-link-search=.*/[.]fab-cache/([^/]+).*#\1#p' {} + 2>/dev/null | tr '\n' ' ')
  timeout "$3" find "$1/.fab-cache" -xdev -type f -printf '%T@\t%A@\t%b\t%P\n' 2>/dev/null | awk -F '\t' -v keep="$keep" '
    BEGIN { split(keep, a, " "); for (i in a) K[a[i]] = 1 }
    { split($4, s, "/"); if (s[1] in K) next
      e = s[1] == "go-build" ? $4 : s[1]; t = $1 + 0; if ($2 + 0 > t) t = $2 + 0
      if (!(e in M) || t > M[e]) M[e] = t; B[e] += $3 * 512 }
    END { for (e in M) printf "%.9f\t%d\t.fab-cache/%s\n", M[e], B[e], e }' | _sw_oldest "$2" "cache entries" > "$4"
}
_sw_edges() {  # "<unit>\t<a unit it was built on>" of slot $1 in either layout, by cargo's own fingerprints, read within $2 s
  ( cd -- "$1" && timeout "$2" find . -xdev -maxdepth 7 -type d \( -name deps -o -name incremental -o -name examples -o -name out \) -prune -o \
      -type f -name '*.json' -path '*fingerprint/*' -printf '%P\n' | timeout "$2" awk "$_SW_HEX"'
    /[^A-Za-z0-9._+\/-]/ { next }
    { u = $0; sub(/\/[^\/]*$/, "", u); h = $0; sub(/[.]json$/, "", h); sub(/\/fingerprint$/, "", u); t = ln = own = ""
      while ((getline ln < $0) > 0) t = t ln
      close($0); getline own < h; close(h); gsub(/[ \t\r]/, "", own)
      if (own != "") W[own] = (own in W) ? W[own] " " u : u
      while (match(t, /\[[0-9]+,"[^"]*",(true|false),[0-9]+\]/)) { e = substr(t, RSTART, RLENGTH - 1); t = substr(t, RSTART + RLENGTH); sub(/.*,/, "", e); D[u] = D[u] " " e } }
    END { for (u in D) { n = split(D[u], d, " "); for (i = 1; i <= n; i++) { h = hexle(d[i]); m = (h in W) ? split(W[h], o, " ") : 0; for (j = 1; j <= m; j++) print u "\t" o[j] } } }' ) 2>/dev/null
}
_sw_older() {  # a plan of slot $1's units in the layout of a cargo before 1.100 (<profile>/.fingerprint/<package>-<hash>, deps/*-<hash>*,
  # build/<package>-<hash>), least recently used first, enough to free $2 bytes, read within $3 s, to $4; a unit was last used when its
  # files were, when a run of a kind that lists it ended (_ct_used), or when what is built on it was, which goes before it; this run's own last, and none of them without $5; 1 when it has none
  { find "$CTT/.lease" -maxdepth 1 -type f -name ".units.$CTK.*" -printf '%T@ %p\n' 2>/dev/null | while read -r t f; do
      o=0; [ "${f##*.}" != "${CTB:-}" ] || o=1; awk -v t="$t" -v o="$o" '{ print "L", t, o, 0, $0 }' "$f"; done
    _sw_edges "$1" "$3" | awk -F '\t' '{ print "E", 0, 0, $2, $1 }'
    ( cd -- "$1" && timeout "$3" find . -xdev -mindepth 2 -name incremental -prune -o -printf '%y %T@ %A@ %b %P\n' ) 2>/dev/null
  } | awk -v OFS='\t' '
    function unit(p,   n, s, i, d) { n = split(p, s, "/"); d = s[1]; for (i = 2; i < n - 1; i++) d = d "/" s[i]; return d "/" hash(s[n]) }
    function hash(w) { sub(/[.].*/, "", w); w = (w ~ /-[0-9a-f]+$/) ? substr(w, length(w) - 16) : ""; return w ~ /^-[0-9a-f]+$/ && length(w) == 17 ? w : "" }
    { p = $5; if (NF != 5 || p ~ /[^A-Za-z0-9._+\/-]/) next
      if ($1 == "E") { if ($4 ~ /[.]fingerprint/) { U[++e] = unit(p); D[e] = unit($4) }; next }
      n = split(p, s, "/"); d = s[1]
      for (i = 2; i < n && i < 5 && s[i] != ".fingerprint" && s[i] != "deps" && s[i] != "build"; i++) d = d "/" s[i]
      if (i >= n || i > 4 || (s[i] != ".fingerprint" && s[i] != "deps" && s[i] != "build")) next
      h = hash(s[i + 1])
      if (h == "") next
      u = d "/" h; t = $2 + 0
      if ($1 == "L") { if (t > L[u]) L[u] = t; if ($3) O[u] = 1; next }
      if ($1 == "f" && s[i] != ".fingerprint" && $3 + 0 > t) t = $3 + 0  # _sw_edges reads fingerprints itself
      if (!(u in M)) N++
      if (t > M[u]) M[u] = t
      B[u] += $4 * 512; q = d "/" s[i] "/" s[i + 1]
      if (!(q in Q)) { Q[q] = u; R[q] = (s[i] == ".fingerprint") ? 0 : 1 } }
    END { for (u in L) if (L[u] > M[u]) M[u] = L[u]
      for (more = 1; more && k < 200; k++) { more = 0; for (i = 1; i <= e; i++) { u = U[i]; d = D[i]
        if (M[d] < M[u] + 0.00001) { M[d] = M[u] + 0.000011; more = 1 }; if ((u in O) && !(d in O)) { O[d] = 1; more = 1 } } }
      for (q in Q) { u = Q[q]; t = M[u]; print (u in O) + 0, sprintf("%.6f", t), u, R[q], B[u], N, q } }' |
    sort -t "$(printf '\t')" -k1,1n -k2,2n -k3,3 -k4,4n | awk -F '\t' -v need="$2" -v all="$5" '
      stop { next } $3 != u { if (got >= need || ($1 && !all)) { stop = 1; next }; u = $3; got += $5; g++; o += $1; N = $6 } { P[++n] = $7 }
      END { if (!n) exit 1; printf "# %d of %d units in the layout of an older cargo, least recently used first, %d of them of this kind\n", g, N, o; for (i = 1; i <= n; i++) print P[i] }' > "$4"
}
_sw_apply() {  # $1 the slot, its lease held; $2 the plan. 1, nothing removed, when a unit's directory leads out of the slot
  local ino top left
  [ -d "$1" ] && [ ! -L "$1" ] && top=$(readlink -e -- "$1") && [ -n "$top" ] && [ "$top" != "/" ] || return 1
  ( set -o pipefail
    tail -n +2 -- "$2" | sed 's|/[^/]*$||' | sort -u | ( cd -- "$1" && xargs -r -d '\n' realpath -m -- ) |
      awk -v top="$top/" 'index($0, top) != 1 { bad = 1 } END { exit bad }' ) || return 1
  ino=$(tail -n +2 -- "$2" | grep -v '/fingerprint$' | ( cd -- "$1" && xargs -r -d '\n' sh -c 'find "$@" -xdev -type f -links +1 -printf "%i\n"' _ ) 2>/dev/null)
  # A folder its maker sealed (a tool's read-only tree in the cache) opens first, or rm fails at each file in it, at every exit.
  tail -n +2 -- "$2" | ( cd -- "$1" && xargs -r -d '\n' sh -c 'find "$@" -xdev -type d ! -perm -u=rwx -exec chmod u+rwx -- {} \;' _ ) 2>/dev/null
  left=$(tail -n +2 -- "$2" | ( cd -- "$1" && xargs -r -d '\n' rm -rf --one-file-system -- ) 2>&1)
  [ -z "$left" ] || echo "fabd-node: $(printf '%s\n' "$left" | wc -l) names in ${1##*/} could not be removed, the first: ${left%%$'\n'*}"
  [ -z "$ino" ] || ( cd -- "$1" && find . -xdev -path './*/build' -prune -o -type f -printf '%i\t%P\n' |
    awk -F '\t' 'NR == FNR { I[$1] = 1; next } $1 in I { print substr($0, length($1) + 2) }' <(printf '%s\n' "$ino") - | xargs -r -d '\n' rm -f -- )
}
"##;

const GATE_HOLD_SH: &str = concat!(compute_slice_path_sh!(), r#"
_gh_dir() { local u p; u=$(id -u); p=$(_fab_slice_path "$1") || return 1
  printf '%s' "${FAB_CGROUP_ROOT:-/sys/fs/cgroup}/user.slice/user-$u.slice/user@$u.service$p"; }
_gh_cpus() { local d c= top="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}"; d=$(_gh_dir "$SLICE")
  while [ -n "$d" ] && [ "${#d}" -ge "${#top}" ]; do
    [ -r "$d/cpuset.cpus.effective" ] && read -r c < "$d/cpuset.cpus.effective"; [ -n "$c" ] && break
    [ "$d" = "$top" ] && break; d=${d%/*}; done
  [ -n "$c" ] || read -r c < /sys/devices/system/cpu/online
  printf '%s' "$c"; }
_gh_budget() { local r n=0 IFS=,
  for r in $(_gh_cpus); do case "$r" in *-*) n=$((n + ${r#*-} - ${r%-*} + 1));; ?*) n=$((n + 1));; esac; done
  [ "$n" -gt 0 ] || n=1; echo $((n - ${RESV:-0})); }
_gh_hold() { # $1 a finishing gate's att (left out), $2 a starting gate's att (counted if its scope is not listed yet)
  local ord="${SLICE%.slice}-ordinary.slice" sd s a g sum=0 n=0 seen="" want q
  sd=$(_gh_dir "$SLICE")
  for s in "$sd"/fab-*.scope; do
    [ -d "$s" ] || continue; a=${s##*/fab-}; a=${a%.scope}
    [ "$a" = "$1" ] && continue; [ -e "$_LOG/$a.gate" ] || continue; [ -e "$_LOG/$a.exit" ] && continue
    [ "$a" = "$2" ] && seen=1
    g=$(cat "$_LOG/$a.grant" 2>/dev/null); case "$g" in ''|*[!0-9]*) g=1;; esac
    sum=$((sum + g)); n=$((n + 1))
  done
  if [ -n "$2" ] && [ -z "$seen" ]; then g=$(cat "$_LOG/$2.grant" 2>/dev/null); case "$g" in ''|*[!0-9]*) g=1;; esac; sum=$((sum + g)); n=$((n + 1)); fi
  if [ "$n" -gt 0 ]; then q=$(( $(_gh_budget) - sum )); [ "$q" -ge 1 ] || q=1; want="$((q * 100))%"; else want=""; fi
  if systemctl --user set-property --runtime "$ord" "CPUQuota=$want" 2>/dev/null; then
    if [ -n "$want" ]; then echo "fabd-node: $ord holds ordinary jobs to CPUQuota=$want while $n gate(s) here hold $sum cores"
    else echo "fabd-node: $ord holds no CPUQuota: no gate runs here"; fi
  else echo "fabd-node: NOTE: gate isolation could not set $ord; every job keeps running"; fi
}
_gh_locked() { exec 9>>"$_LOG/gate-hold.lock"; "$_GH_LOCK" -w 30 9 2>/dev/null || echo "fabd-node: NOTE: gate isolation ran without gate-hold.lock"
  _gh_hold "$@"; exec 9>&-; }
"#);

const MEM_HOLD_SH: &str = r#"
_mem_hold() { local k v _ t= want top held=0 got d
  while read -r k v _; do [ "$k" != MemTotal: ] || { t=$v; break; }; done <"${FABD_PROC_ROOT:-/proc}/meminfo"
  case "$t" in ''|*[!0-9]*) echo "fabd-node: NOTE: MemTotal unread, so $SLICE keeps the memory ceiling it has"; return 0;; esac
  want=$((t * 1024 / 10000 * _MEM_SHARE)); top=$((t * 1024)); [ "$_MEM_RAM" = 0 ] || [ "$_MEM_RAM" -ge "$top" ] || top=$_MEM_RAM
  top=$((top - _MEM_RESV)); [ "$want" -le "$top" ] || want=$top; want=$((want / 4096 * 4096))
  [ "$want" -gt 0 ] || { echo "fabd-node: NOTE: the node's memory reserve leaves fab none, so $SLICE keeps the memory ceiling it has"; return 0; }
  got=" $(systemctl --user show -p MemoryMax -p MemoryHigh -p MemorySwapMax "$SLICE" 2>/dev/null | tr '\n' ' ')"
  case "$got" in *" MemoryMax=$want "*) case "$got" in *" MemoryHigh=infinity "*) case "$got" in *" MemorySwapMax=0 "*) return 0;; esac;; esac;; esac
  d=$(_gh_dir "$SLICE"); [ ! -r "$d/memory.stat" ] || while read -r k v; do case "$k" in anon|shmem) held=$((held + v));; esac; done <"$d/memory.stat"
  [ "$held" -lt "$want" ] || { echo "fabd-node: NOTE: the jobs here hold $((held >> 20)) MB, over the $((want >> 20)) MB fab may have: $SLICE takes that ceiling at a later start"; return 0; }
  if systemctl --user set-property --runtime "$SLICE" "MemoryMax=$want" MemoryHigh=infinity MemorySwapMax=0 2>/dev/null; then
    echo "fabd-node: $SLICE holds every job here to $((want >> 20)) MB of memory together, no swap"
  else echo "fabd-node: NOTE: could not set $SLICE's memory ceiling; every job keeps running"; fi
}
_mem_folder() { local name d= at type opts _ p n add= out= raised= raised_high f="${FABD_PROC_ROOT:-/proc}/mounts"
  name=${_JV[FAB_MEMORY_FOLDER]-}
  [ -n "$name" ] || return 0
  [ -z "$RKEY" ] || d=$(readlink -f -- "$_NR/hot/cache/$RKEY")
  if [ -n "$d" ] && [ "${_FOLDER_MAX:-0}" -gt 0 ] && [ -r "$f" ]; then
    while read -r _ at type opts _; do
      if [[ $type == tmpfs && $at == "$d/$name" && ,$opts, =~ ,size=([0-9]+)k, ]]; then add=$((BASH_REMATCH[1] * 1024)); fi
    done < "$f"
  fi
  [ -n "$add" ] || { echo "fabd-node: NOTE: FAB_MEMORY_FOLDER=$name raises no memory limit here: no tmpfs of a readable size mounted there for this project, or this job has a limit of its own"; return 0; }
  IFS=, read -r -a p <<< "$PROPS"
  for n in "${p[@]}"; do
    if [[ $n =~ ^MemoryMax=([0-9]+)$ ]] && [ "$_FOLDER_MAX" -gt "${BASH_REMATCH[1]}" ]; then
      raised=$((BASH_REMATCH[1] + add)); [ "$raised" -le "$_FOLDER_MAX" ] || raised=$_FOLDER_MAX; n=MemoryMax=$raised
    elif [[ $n =~ ^MemoryHigh=([0-9]+)$ ]]; then
      raised_high=$((BASH_REMATCH[1] + add)); n=MemoryHigh=$((raised_high < _FOLDER_MAX ? raised_high : _FOLDER_MAX))
    fi
    out+=${out:+,}$n
  done
  PROPS=$out
  [ -z "$raised" ] || echo "fabd-node: this job's MemoryMax is $((raised >> 20)) MB, raised for the $((add >> 20)) MB memory folder it names (FAB_MEMORY_FOLDER=$name)"
}
"#;

fn is_valid_env_key(k: &str) -> bool {
    let mut b = k.bytes();
    b.next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') && b.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn push_nul(out: &mut Vec<u8>, fields: &[&[u8]]) {
    for f in fields {
        out.extend_from_slice(f);
        out.push(0);
    }
}

/// The env names whose value is fab's word to the node's own scripts, never a submitter's (the engine strips theirs:
/// JobEngine::execution_request): they lead the frame, and the only ones the run script exports to itself.
pub(crate) const FAB_WORDS: [&str; 19] = [crate::engine::LINK_SLOTS_ENV, COMPILE_CACHE_ENV, JOB_TMPFS_ENV, JOB_TMP_ON_DISK_ENV, PNPM_TMP_ENV, crate::engine::RUSTC_RAM_TEMPS_ENV, crate::incremental::ENV, "FAB_CHECKOUT_MOUNT", "FAB_TARGET_MOUNT", DOCKER_LEAST_CPUS_ENV, crate::job_view::VIEW_ENV, SPARE_CHECKOUTS_ENV, crate::cache_ram::ENV, CARGO_FETCH_ENV, crate::engine::TARGET_RAM_ENV, crate::engine::SHARED_BASE_ENV, crate::no_sync::ENV, crate::engine::PACKAGES_ENV, crate::hot_quota::ENV];

/// Two runs of NAME, value pairs, each ended by an empty name: fab's words, then the job's env.
fn encode_remote_env(env: &BTreeMap<String, String>) -> Result<Vec<u8>, FabError> {
    let (mut out, mut job) = (Vec::new(), Vec::new());
    for (k, v) in env {
        if !is_valid_env_key(k) { return Err(FabError::bad_request(format!("invalid env key '{k}'"))); }
        if v.as_bytes().contains(&0) { return Err(FabError::bad_request(format!("env value for '{k}' cannot contain NUL"))); }
        push_nul(if FAB_WORDS.contains(&k.as_str()) { &mut out } else { &mut job }, &[k.as_bytes(), v.as_bytes()]);
    }
    out.push(0);
    out.extend(job);
    out.push(0);
    Ok(out)
}

pub const DEFAULT_MAX_ARGV_BYTES: u64 = 1_048_576;
/// Linux's MAX_ARG_STRLEN (32 pages): the most bytes one argument of an exec may hold, its NUL included.
const MAX_ARG_STRLEN: usize = 131_072;

/// The command frame REMOTE_RUN_SH reads after the env pairs: the argument count, then each argument, each ended by a
/// NUL. A command the node's exec could not take (a NUL in an argument, an argument past MAX_ARG_STRLEN, a whole past
/// `job.max_argv_bytes`) is refused here, before anything ships, naming its size.
fn encode_remote_argv(command: &[String], max_bytes: u64) -> Result<Vec<u8>, FabError> {
    let mut total: u64 = 0;
    for (i, a) in command.iter().enumerate() {
        if a.as_bytes().contains(&0) {
            return Err(FabError::bad_request(format!("REFUSED: argument {i} of the job's command holds a NUL byte, which no argv can carry")));
        }
        if a.len() + 1 > MAX_ARG_STRLEN {
            return Err(FabError::new(ErrorCode::TooLarge, format!(
                "REFUSED TOO_LARGE: argument {i} of the job's command is {} bytes, past the kernel's {MAX_ARG_STRLEN}-byte bound on one argument (its NUL included)",
                a.len()
            )));
        }
        total += a.len() as u64 + 1;
    }
    if total > max_bytes {
        return Err(FabError::new(ErrorCode::TooLarge, format!(
            "REFUSED TOO_LARGE: the job's command is {total} bytes ({} arguments), past job.max_argv_bytes ({max_bytes})",
            command.len()
        )));
    }
    let mut out = Vec::with_capacity(usize::try_from(total).unwrap_or(0) + 24);
    push_nul(&mut out, &[command.len().to_string().as_bytes()]);
    for a in command { push_nul(&mut out, &[a.as_bytes()]); }
    Ok(out)
}

fn is_plain_repo_key(k: &str) -> bool {
    !k.is_empty()
        && !k.starts_with(['.', '-'])
        && !k.contains("..")
        && k.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn repo_key_for_env(req: &ExecutionRequest) -> String {
    if let Some(k) = req.env.get("FAB_KEY").filter(|k| is_plain_repo_key(k)) {
        return k.clone();
    }
    if let CargoTarget::Warm { ref repo_key, .. } = req.cargo_target {
        if is_plain_repo_key(repo_key) {
            return repo_key.clone();
        }
    }
    String::new()
}

fn mirror_key_for_request(req: &ExecutionRequest, bare: &Path) -> String {
    let key = repo_key_for_env(req);
    if !key.is_empty() {
        return key;
    }
    format!("bare-{}", &sha256_hex(bare.to_string_lossy().as_bytes())[..16])
}

fn scrub_git_cmd(cmd: &mut Command) {
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
}

fn git_ssh_command(ssh: &[String]) -> String {
    let slice = match ssh.last().map(String::as_str) {
        Some("--") => &ssh[..ssh.len() - 1],
        _ => ssh,
    };
    slice.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

fn remote_receive_pack_cmd(wait_out: bool) -> String {
    let lock = GATE_LOCK_CMD;
    let wait = if wait_out { format!("{lock} -w 30 9; ") } else { String::new() };
    let body = format!(
        r#"M="$1"; case "$M" in /*) ;; *) M="$HOME/$M";; esac; mkdir -p "${{M%/*}}" || exit 1; exec 9>>"$M.lock"; if [ ! -f "$M/HEAD" ]; then {lock} -w 30 9 || exit 1; if [ ! -f "$M/HEAD" ]; then if [ -L "$M" ] && [ ! -e "$M" ]; then rm -f -- "$M" || exit 1; fi; GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git init -q --bare --template= "$M" >&2 || exit 1; GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$M" config core.fsync loose-object,pack,pack-metadata,reference >&2 || true; GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$M" config core.fsyncMethod batch >&2 || true; GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$M" config gc.auto 0 >&2 || true; GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$M" config receive.autogc false >&2 || true; fi; fi; {wait}{lock} -s -w 30 9 || exit 1; exec env GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -c core.fsyncMethod=batch receive-pack "$M""#
    );
    format!("bash -c {} _", shell_quote(&body))
}

/// `$4` (SPARE_CHECKOUTS_ENV): with 1 or more, the tree starts as the one an earlier job of the repo left
/// (SPARE_CHECKOUT_SH), and git writes only the files that differ. Nothing of that job is trusted: every `.git` in
/// it goes, git reads every file's bytes again, and a file with other rights or a second name goes first. A tree
/// that cannot be made clean goes whole and the checkout is new. A tree on another file system than the room stays
/// for a job whose room is on its own: moving it would be a copy. The trees are asked newest first (`near`): one
/// whose commit, left in its `.git` by SPARE_CHECKOUT_SH, differs in files of at most 16 MB is taken at once, else
/// the one that differs least. Both sides count: a tree that only loses files is written little now, and the next
/// job of its own commit gets them all again. 0: the kept trees go too. Unset: they stay and this job takes none.
const CHECKOUT_WT_SH: &str = r#"
ATT="$1"; KEY="$2"; TIP="$3"; SPARES="${4:-}"
M="$R/hot/mirrors/$KEY.git"
WT="$R/hot/jobs/$ATT/wt"; SP="$R/hot/spare-checkouts"
g() { GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git "$@"; }
made() { g init -q --template= "$WT" && printf '%s/objects\n' "$M" > "$WT/.git/objects/info/alternates"; }
wipe() {
  [ -e "$1" ] || [ -L "$1" ] || return 0
  if [ -L "$1" ]; then rm -f -- "$1" && [ ! -L "$1" ]; return; fi
  chmod -R u+rwx -- "$1" 2>/dev/null || true
  rm -rf -- "$1"
  [ ! -e "$1" ] && [ ! -L "$1" ]
}
again() {
  local u d f x i rc; u=$(umask) && d=$(printf %03o $((0777 & ~u))) && f=$(printf %03o $((0666 & ~u))) && x=$d || return 1
  find "$WT" -type d ! -perm "$d" -exec chmod "00$d" -- {} \; -o -type f \( -links +1 -o ! -perm "$f" ! -perm "$x" \) -exec rm -f -- {} + &&
    find "$WT" -name .git -prune -exec rm -rf -- {} + &&  # at any depth: git clean names none below a tracked folder
    made || return 1
  # git writes the whole index at each of the three steps below: they are made in memory and the last one is laid down, once
  # (some 2 MB a job in place of 6). Without /dev/shm the index stands where git puts it.
  i=$(mktemp -d /dev/shm/fab-index.XXXXXX 2>/dev/null) && local -x GIT_INDEX_FILE="$i/index"
  g -C "$WT" read-tree "$TIP" && { g -C "$WT" update-index -q --refresh; g -C "$WT" clean -ffdxq; } &&
    g -C "$WT" checkout -q -f --detach "$TIP" && g -C "$WT" diff-files --quiet && { [ -z "$i" ] || mv -f -- "$i/index" "$WT/.git/index"; }
  rc=$?; [ -z "$i" ] || rm -rf -- "$i"
  return "$rc"
}
near() {
  local S C n i=0 rest=
  while IFS= read -r S; do
    C=; { IFS= read -r C < "$S/.git"; } 2>/dev/null; n=99999999; i=$((i + 1))
    case "$C" in ''|*[!0-9a-f]*) ;; *) [ "$i" -gt 24 ] || n=$(set -o pipefail; g -C "$M" diff-tree -r "$C" "$TIP" | awk '{print $3; print $4}' |
      g -C "$M" cat-file --batch-check='%(objectsize)' | awk 'NF == 1 {k += $1 / 1024 + 4} END {print int(k)}') || n=99999999;; esac  # KB
    if [ "$n" -le 16384 ]; then printf '%s\n' "$S" || return 0; else rest="$rest$n $i $S"$'\n'; fi
  done < <(ls -1dt -- "$SP/$KEY"/*)
  printf '%s' "$rest" | sort -n -k1,1 -k2,2 | cut -d ' ' -f 3-
}
# The bytes this checkout wrote: write_bytes less cancelled_write_bytes of /proc/$$/io, which the kernel charges each ended
# child to the shell that waited for it. A room on a file system in memory reads 0, and that is right; an unreadable /proc
# says nothing, never 0. Carried beside the run's own files ($HOME/fab/logs, not the room): the room goes at the run's end,
# before LOOKUP reads, and a job-writable file there could be a FIFO that blocks the read.
_wrote() {
  local IO W C
  IO=$(cat /proc/$$/io 2>/dev/null) || return 0
  W=$(printf '%s\n' "$IO" | awk '/^write_bytes:/{print $2}')
  C=$(printf '%s\n' "$IO" | awk '/^cancelled_write_bytes:/{print $2}')
  case "$W" in ''|*[!0-9]*) return 0;; esac
  case "$C" in ''|*[!0-9]*) C=0;; esac
  printf '%s\n' "$((W - C))" > "$HOME/fab/logs/$ATT.checkwrote" 2>/dev/null
}
mkdir -p "$R/hot/jobs/$ATT" || exit 1
wipe "$WT" || exit 1
case "$SPARES" in
  0) [ ! -d "$SP" ] || wipe "$SP";;
  ''|*[!0-9]*) ;;
  *) here=$(stat -L -c %d -- "$R/hot/jobs/$ATT")
    while IFS= read -r S; do
      # Across file systems (a room on the overflow volume) mv copies, then removes: it can fail with the files already in
      # $WT, and two jobs can each get a part of one tree. Only a rename takes a tree.
      [ "$(stat -c %d -- "$S" 2>/dev/null)" = "$here" ] || continue
      mv -T -- "$S" "$WT" 2>/dev/null || continue  # another job took it
      if again >/dev/null 2>&1; then : > "$R/hot/jobs/$ATT/checkout-again"; _wrote; printf '%s\n' "$WT"; exit 0; fi
      : > "$R/hot/jobs/$ATT/checkout-anew"
      break
    done < <(near 2>/dev/null);;
esac
wipe "$WT" || exit 1  # whatever an attempt at a spare left
made || exit 1
g -C "$WT" checkout -q --detach "$TIP" || exit 1
_wrote
printf '%s\n' "$WT"
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlotSettings { slots_max: BTreeMap<String, u32>, reserve: u32, wait_max_s: u64, poll_ms: u64, measure_s: u64, floor_mb: u64, keep_per_crate: u64, keep_generations: u64, stamp_mtimes: bool }

/// The warm slots an ordinary job may lease on `node` (REMOTE_RUN_SH _ct_lease: the cap its disk and its threads allow, less
/// job.target_slots_reserve). A gate may take the reserved ones too; placement never counts on it.
pub(crate) fn warm_slots_on(config: &FabConfig, node: &NodeRecord, slot_max_gb: u64) -> u64 {
    let s = SlotSettings::from_fab_config(config);
    let bound = crate::compiler_use::SlotMaxBound { gb: slot_max_gb, setting: "job.target_slot_max_gb" };
    let disk_total = node.disk_total_bytes;
    let fits = crate::compiler_use::slot_cap(s.slots_max(&node.host), bound, (disk_total > 0).then_some(disk_total), Some(s.floor_mb)).slots;
    warm_slots_by_threads(fits, node.total_cores, crate::engine::JobEngine::node_reserve_threads(node))
        .saturating_sub(u64::from(s.reserve)).max(1)
}

/// `cap` cut as REMOTE_RUN_SH _ct_cap cuts it by the threads a node's jobs have; `total` 0 is unread.
fn warm_slots_by_threads(cap: u64, total: u32, reserve: u32) -> u64 {
    if total == 0 { return cap; }
    cap.min((u64::from(total.saturating_sub(reserve)).div_ceil(2) + 1).max(2))
}

/// job.target_slots_max as fabd.json gives it: a number for every node (`*`), or a node's own words.
pub(crate) fn slots_max_words(config: &FabConfig) -> BTreeMap<String, u32> {
    match config.extra.get("job.target_slots_max") {
        Some(v) if v.is_array() => crate::daemon::parse_reserve_words("job.target_slots_max", v).unwrap_or_default(),
        v => v.and_then(Value::as_u64).and_then(|n| u32::try_from(n.max(1)).ok())
            .map(|n| (crate::LAND_RESERVE_WILDCARD_HOST.to_owned(), n)).into_iter().collect(),
    }
}

/// The warm slots a repo may hold on `host`: its own word, else `*`'s.
pub(crate) fn slots_max_in(words: &BTreeMap<String, u32>, host: &str) -> u64 {
    words.get(host).or_else(|| words.get(crate::LAND_RESERVE_WILDCARD_HOST)).map_or(DEFAULT_TARGET_SLOTS_MAX, |n| u64::from(*n))
}

impl SlotSettings {
    fn slots_max(&self, host: &str) -> u64 { slots_max_in(&self.slots_max, host) }

    fn from_fab_config(config: &FabConfig) -> Self {
        Self {
            slots_max: slots_max_words(config),
            reserve: config.target_slots_reserve,
            wait_max_s: extra_u64(config, "job.target_slot_wait_max_s", DEFAULT_TARGET_SLOT_WAIT_MAX_S),
            poll_ms: extra_u64(config, "job.target_slot_poll_ms", DEFAULT_TARGET_SLOT_POLL_MS).max(1),
            measure_s: extra_u64(config, "job.target_slot_cap_measure_s", DEFAULT_TARGET_SLOT_CAP_MEASURE_S),
            floor_mb: config.node_min_free_gb.saturating_add(config.disk_policy.expected_disk_gb).saturating_mul(1024),
            keep_per_crate: extra_u64(config, "node.warm_slot_keep_per_crate", DEFAULT_WARM_SLOT_KEEP_PER_CRATE),
            keep_generations: extra_u64(config, "node.gc_keep_generations", DEFAULT_GC_KEEP_GENERATIONS),
            stamp_mtimes: config.extra.get("node.warm_slot_stamp_mtimes").and_then(Value::as_bool).unwrap_or(DEFAULT_WARM_SLOT_STAMP_MTIMES),
        }
    }

    /// The run script's CT word: `<mode> <repo key> <slots max> <reserve> <slot max GiB> <setting> <wait s> <poll ms>
    /// <measure s> <floor MB> <keep per crate> <generations> <stamp 1|0> <spill wait s|-> <min held bytes|0> <only a slot that is there 1|0>`, and after it the kind of build and the builds like it, `-` for none (REMOTE_RUN_SH).
    /// A key or setting is one plain word (CargoTarget::for_job); `spill` a spilled job's arm (spill_target_word).
    fn run_word(&self, host: &str, target: &CargoTarget, spill: Option<(u64, u64, bool)>) -> String {
        let (mode, key, gb, setting) = match target {
            CargoTarget::Warm { repo_key, slot_max_gb, slot_max_setting } => ("warm", repo_key.as_str(), *slot_max_gb, slot_max_setting.as_str()),
            CargoTarget::Room => ("room", "-", 0, "-"),
            CargoTarget::NoTarget => ("none", "-", 0, "-"),
            CargoTarget::Own => ("own", "-", 0, "-"),
        };
        let plain = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        let (mode, key, setting) = if plain(key) && plain(setting) { (mode, key, setting) } else { ("room", "-", "-") };
        let (spill_wait, min_held, only) = match spill.filter(|_| mode == "warm") { Some((minimum, w, only)) => (w.to_string(), minimum, u8::from(only)), None => ("-".to_owned(), 0, 0) };
        format!("{mode} {key} {} {} {gb} {setting} {} {} {} {} {} {} {} {spill_wait} {min_held} {only}", self.slots_max(host), self.reserve, self.wait_max_s, self.poll_ms,
            self.measure_s, self.floor_mb, self.keep_per_crate, self.keep_generations, u8::from(self.stamp_mtimes))
    }
}

struct RunningRemote {
    child: Child, host: String, node_root: String, log_path: PathBuf, cancelled: bool, cores: u32, claim: CpuClaim,
}

/// A push refused because another was landing the same pack in the same mirror (two jobs of one commit on one node): git
/// will not put its `tmp_objdir-incoming-*` pack files beside that push's different ones. The objects are there already.
/// The ssh link was refused at connect (no route, unreachable, timed out, refused, reset before the node answered): the push
/// never reached the node's receive-pack, so pushing again after a wait is safe.
fn ship_link_dropped(stderr: &str) -> bool {
    stderr.lines().any(|l| l.starts_with("ssh: connect to host") || l.contains("Network is unreachable")
        || l.contains("kex_exchange_identification") || l.starts_with("Connection closed by") || l.starts_with("Connection reset by"))
}

fn ship_lost_pack_race(stderr: &str) -> bool {
    stderr.lines().any(|l| l.contains("/tmp_objdir-incoming-") && l.contains("/objects/pack/pack-"))
}

/// One push's turn (`NodeRunnerExecutor::ship_turn`), given back on drop, and how long it waited for it.
struct ShipTurn<'a> { _held: (HostGateGuard<'a>, HostGateGuard<'a>), waited: Duration }

/// How a followed session ended (`NodeRunnerExecutor::follow_session`).
struct Followed { exit_code: i32, cancelled: bool, overrun: bool, lost: Option<String>, unsent: bool }

/// What a node holds of an attempt (REMOTE_ADOPT_SH probe).
#[derive(Debug, Clone, PartialEq, Eq)]
enum NodeAttempt {
    Alive,
    /// Ended on its own with `code`; `log`: its output is in the node's log (a run from before the node log has none).
    Exited { code: i32, log: bool },
    Ended(String),
}

/// The observe probe's door ask word (REMOTE_OBSERVE_SH): `<seq>:<cores>:<release 0|1>`, or `-` for none.
fn parse_door_ask(word: &str) -> Option<DoorAsk> {
    let mut f = word.split(':');
    let (seq, cores, release) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?);
    if f.next().is_some() { return None; }
    Some(DoorAsk { seq, cores, release: match release { "1" => true, "0" => false, _ => return None } })
}

/// REMOTE_ADOPT_SH's answer: `ALIVE`, `EXIT <rc> <log|nolog>` or `ENDED <why>`.
fn parse_node_attempt(line: &str) -> Option<NodeAttempt> {
    let mut w = line.split_whitespace();
    match w.next()? {
        "ALIVE" => Some(NodeAttempt::Alive),
        "EXIT" => {
            let code = w.next()?.parse().ok()?;
            Some(NodeAttempt::Exited { code, log: w.next()? == "log" })
        }
        "ENDED" => Some(NodeAttempt::Ended(w.collect::<Vec<_>>().join(" "))),
        _ => None,
    }
}

pub struct NodeRunnerExecutor {
    // Set under active, the same lock that registers each ssh child.
    handing_off: AtomicBool,
    session_wake: Condvar,
    walls: std::sync::OnceLock<WallLookup>,
    results_dir: PathBuf, inputs_dir: PathBuf, timeout_secs: u64, poll: Duration, cfg: NodeRunnerConfig, ssh: Dial,
    launch_timeout: Duration, ship_tries: u32, ship_link_tries: u32, ship_link_wait: Duration, kill_grace_s: String, adopt_grace_s: String, log_stream_poll_ms: String, resize_min_interval_s: String, test_shard_timeout_s: String, max_argv_bytes: u64, max_artifact_bytes: usize, max_log_bytes: usize, artifact_error_exit: i32, tasks_max: u64, cpu_quota_percent_per_core: u64,
    cpu_share: CpuShare, io_weight_held: u64, io_weight_elastic: u64,
    gate_isolation: bool, own_cores: crate::own_cores::OwnCores, compute_slice: String, node_reserve: Mutex<HashMap<String, (crate::store::NodeReserve, u64)>>, slots: SlotSettings,
    executor_ids: BTreeSet<String>, per_executor_roots: BTreeMap<String, String>,
    node_meta: Mutex<HashMap<String, (String, String)>>, active: Mutex<HashMap<String, RunningRemote>>,
    launching: Mutex<BTreeMap<String, bool>>, observe_cooldown_until: Mutex<HashMap<String, u64>>,
    /// Since when (epoch ms) each node leaves its observe calls unanswered (`Executor::log_unread`).
    unanswered_since: Mutex<HashMap<String, u64>>,
    /// Each running attempt's unanswered resize door ask, as its last observe probe read it (`Executor::door_ask`).
    door_asks: Mutex<HashMap<String, DoorAsk>>,
    /// Each running attempt's highest door ask seq the engine took (`door_ask`): the node marks an ask answered
    /// (`.resize-done`) only once its answer is written, so a probe in between still reports it; one at or below this
    /// seq is that same ask, never a new one, and is not taken again.
    door_taken: Mutex<HashMap<String, u64>>,
    /// node.adopt_probe_retries and the per-node cap on attempt probes at once (node.adopt_ssh_per_node).
    adopt_probe_retries: u32, probe_gate: HostGate,
    /// One push per node mirror, then [`SHIPS_AT_ONCE`] over all of them.
    ship_gates: (HostGate, HostGate),
    /// Each attempt in its launch window that waited for a ship turn (`Executor::launch_wait`), until `settled`.
    launch_waits: Mutex<HashMap<String, LaunchWait>>,
    /// The short calls' argv (`ssh_quick`): `ssh` riding each node's shared master (SSH_PERSIST_S, `shared_dial`).
    ssh_shared: Dial,
    masters: Option<SharedMasters>,
}

/// ControlPersist detaches from the short call. Only the daemon's own private control
/// directory is ours to drain, never a ControlPath supplied in the operator's argv.
struct SharedMasters {
    dir: PathBuf,
    identity: (u64, u64),
    budget: Duration,
    active: Mutex<usize>,
    idle: Condvar,
}

impl SharedMasters {
    fn identity(dir: &Path) -> Option<(u64, u64)> {
        let m = fs::symlink_metadata(dir).ok()?;
        (m.is_dir() && m.uid() == fleetd_infra::fs::current_uid() && m.mode() & 0o077 == 0)
            .then_some((m.dev(), m.ino()))
    }

    // writes: fleet's own
    fn drain(&self, start: Instant) {
        use std::os::unix::fs::FileTypeExt;
        // The handoff fence is up. Let calls already in flight finish opening their
        // masters, reserving at least half the remaining window for the control ops.
        let remaining = || self.budget.saturating_sub(start.elapsed());
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let (active, _) = self.idle.wait_timeout_while(active, remaining() / 2, |n| *n != 0)
            .unwrap_or_else(|e| e.into_inner());
        if *active != 0 { eprintln!("fabd: {} shared ssh calls still active at drain", *active); }
        drop(active);
        if Self::identity(&self.dir) != Some(self.identity) { return; }
        let Ok(entries) = fs::read_dir(&self.dir) else { return };
        let socket = |path: &Path| {
            let m = fs::symlink_metadata(path).ok()?;
            (m.file_type().is_socket() && m.uid() == fleetd_infra::fs::current_uid()).then_some((m.dev(), m.ino()))
        };
        let mut paths = Vec::new();
        for entry in entries.flatten() {
            if remaining().is_zero() { break; }
            let name = entry.file_name();
            if name.len() != 40 || !name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit) { continue; }
            let path = entry.path();
            if let Some(id) = socket(&path) { paths.push((path, id)); }
        }
        // Share one stop budget. A stalled master cannot take every other one's turn.
        // `-O stop`, not `-O exit`: exit sets the master's quit_pending and severs a shared call
        // still in flight past the wait above; stop unlinks the path, refuses new clients, and the
        // master leaves as soon as its open channels close (OpenSSH mux.c, client_stop_mux).
        while let Some((path, id)) = paths.pop() {
            let timeout = remaining() / u32::try_from(paths.len() + 1).unwrap_or(u32::MAX);
            if timeout.is_zero() || Self::identity(&self.dir) != Some(self.identity) { break; }
            if socket(&path) != Some(id) { continue; }
            let mut cmd = Command::new("ssh");
            cmd.args(["-F", "/dev/null", "-S"]).arg(&path).args(["-O", "stop", "--", "localhost"]);
            if !capped(&mut cmd, None, timeout, 1024).is_ok_and(|r| r.ok()) {
                // Nobody listens there: a master that was killed left its socket behind.
                if fleetd_infra::accept::connect(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused) && socket(&path) == Some(id) {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                eprintln!("fabd: ssh master stop not confirmed at {}", path.display());
            }
        }
    }
}

/// ssh's exit 255 that names no attempt: a handshake sshd reset or closed (MaxStartups drops the surplus of a burst), or
/// no text at all (a shared connection that ended under the call). A connect timeout or an unreachable host is not one.
pub(crate) fn ssh_refused_at_handshake(stderr: &str) -> bool {
    let s = stderr.trim();
    s.is_empty() || ["kex_exchange_identification", "ssh_exchange_identification", "Connection reset by", "Connection closed by"]
        .iter().any(|sig| s.contains(sig))
}

/// A per-host cap on calls at once: `enter` waits while `cap` calls to that host are open; the guard leaves on drop. The
/// key is a host, or whatever else shares one bound (`NodeRunnerExecutor::ship_turn`).
pub(crate) struct HostGate { cap: usize, open: Mutex<HashMap<String, usize>>, freed: std::sync::Condvar }

pub(crate) struct HostGateGuard<'a> { gate: &'a HostGate, host: String }

impl HostGate {
    pub(crate) fn new(cap: usize) -> Self { Self { cap: cap.max(1), open: Mutex::new(HashMap::new()), freed: std::sync::Condvar::new() } }
    pub(crate) fn enter(&self, host: &str) -> Result<HostGateGuard<'_>, FabError> {
        self.enter_unless(host, Duration::from_secs(60), || Ok(()))
    }

    /// `enter`, with `look` asked each time the caller has to wait, and every `every` of that wait: its error ends the wait.
    pub(crate) fn enter_unless(&self, host: &str, every: Duration, mut look: impl FnMut() -> Result<(), FabError>) -> Result<HostGateGuard<'_>, FabError> {
        let poisoned = || FabError::internal("node runner host gate poisoned");
        let mut open = self.open.lock().map_err(|_| poisoned())?;
        while open.get(host).copied().unwrap_or(0) >= self.cap {
            look()?;
            open = self.freed.wait_timeout(open, every).map_err(|_| poisoned())?.0;
        }
        *open.entry(host.to_owned()).or_insert(0) += 1;
        Ok(HostGateGuard { gate: self, host: host.to_owned() })
    }
}

impl Drop for HostGateGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut open) = self.gate.open.lock() {
            if let Some(n) = open.get_mut(&self.host) { *n = n.saturating_sub(1); if *n == 0 { open.remove(&self.host); } }
        }
        self.gate.freed.notify_all();
    }
}

impl NodeRunnerExecutor {
    pub fn from_fab_config(config: &FabConfig, nr_cfg: NodeRunnerConfig, snap: &StoreSnapshot) -> Self {
        let (mut executor_ids, mut per_executor_roots) = (BTreeSet::new(), BTreeMap::new());
        if let Some(execs) = config.extra.get("executors").and_then(Value::as_object) {
            for (id, ex) in execs {
                if ex.get("driver").and_then(Value::as_str) == Some("node-runner") {
                    executor_ids.insert(id.clone());
                    if let Some(nr) = nonempty_str(ex, "node_root") { per_executor_roots.insert(id.clone(), nr.to_owned()); }
                }
            }
        }
        executor_ids.insert(crate::lent::EXECUTOR.to_owned());
        if !nr_cfg.ssh_cmd.is_empty() { executor_ids.insert("node-runner".to_owned()); executor_ids.insert("fab-nodes".to_owned()); }
        let compute_slice = nr_cfg.compute_slice.clone();
        let own_dial = dial_argv(config, &nr_cfg.ssh_cmd);
        let control = ssh_control_dir(&config.data_dir);
        let ssh_shared = shared_dial(&own_dial, control.as_deref(), SSH_PERSIST_S);
        let lent_dial = dial_argv(config, &crate::lent::base_argv());
        let lent_shared = shared_dial(&lent_dial, control.as_deref(), SSH_PERSIST_S);
        let masters = control.and_then(|dir| {
            let generated = format!("ControlPath={}/%C", dir.display());
            if !ssh_shared.iter().any(|a| a == &generated) || own_dial.contains(&generated) { return None; }
            Some(SharedMasters {
                identity: SharedMasters::identity(&dir)?, dir,
                budget: Duration::from_secs(extra_u64(config, "service.stop_drain_s", crate::DEFAULT_STOP_DRAIN_S)),
                active: Mutex::new(0), idle: Condvar::new(),
            })
        });
        let exec = Self {
            handing_off: AtomicBool::new(false), session_wake: Condvar::new(),
            walls: Default::default(),
            results_dir: config.data_dir.join("results"), inputs_dir: config.inputs_dir(), timeout_secs: config.default_job_timeout_secs,
            poll: Duration::from_millis(config.executor_poll_ms), ssh: Dial { argv: own_dial, lent: lent_dial, contact: Arc::clone(&config.node_contact) },
            launch_timeout: Duration::from_secs(extra_u64(config, "launch.timeout_s", DEFAULT_LAUNCH_TIMEOUT_S).max(1)),
            ship_tries: u32::try_from(extra_u64(config, "node.ship_tries", DEFAULT_SHIP_TRIES).max(1)).unwrap_or(u32::MAX),
            ship_link_tries: u32::try_from(extra_u64(config, "node.ship_link_tries", DEFAULT_SHIP_LINK_TRIES).max(1)).unwrap_or(u32::MAX),
            ship_link_wait: Duration::from_millis(extra_u64(config, "node.ship_link_wait_ms", DEFAULT_SHIP_LINK_WAIT_MS)),
            kill_grace_s: kill_grace_s(config).to_string(),
            adopt_grace_s: extra_u64(config, "node.lifeline_adopt_grace_s", DEFAULT_LIFELINE_ADOPT_GRACE_S).to_string(),
            log_stream_poll_ms: extra_u64(config, "node.log_stream_poll_ms", DEFAULT_LOG_STREAM_POLL_MS).max(1).to_string(),
            resize_min_interval_s: config.extra.get("job.resize_min_interval_s").and_then(Value::as_f64)
                .filter(|s| s.is_finite() && *s > 0.0).unwrap_or(DEFAULT_RESIZE_MIN_INTERVAL_S).to_string(),
            test_shard_timeout_s: extra_u64(config, "job.test_shard_timeout_s", DEFAULT_TEST_SHARD_TIMEOUT_S).to_string(),
            max_argv_bytes: extra_u64(config, "job.max_argv_bytes", DEFAULT_MAX_ARGV_BYTES).max(1),
            max_artifact_bytes: usize::try_from(config.pack_max_bytes)
                .unwrap_or(config.max_raw_stream_bytes)
                .max(config.max_raw_stream_bytes),
            max_log_bytes: if config.log_page_bytes == 0 {
                crate::DEFAULT_LOG_PAGE_BYTES
            } else {
                config.log_page_bytes
            }
            .min(config.max_raw_stream_bytes),
            artifact_error_exit: crate::effective_artifact_error_exit(
                snap.settings.get("artifact.error_exit"),
                config.extra.get("artifact.error_exit"),
            ),
            tasks_max: crate::live_setting(&snap.settings, config, TASKS_MAX)
                .and_then(Value::as_u64)
                .filter(|&n| n <= MAX_TASKS_MAX)
                .unwrap_or(DEFAULT_TASKS_MAX),
            cpu_quota_percent_per_core: extra_u64(config, "job.cpu_quota_percent_per_core", DEFAULT_CPU_QUOTA_PERCENT_PER_CORE),
            cpu_share: CpuShare::read(config),
            io_weight_held: extra_u64(config, "job.io_weight_held", DEFAULT_IO_WEIGHT_HELD).clamp(1, 10_000),
            io_weight_elastic: extra_u64(config, "job.io_weight_elastic", DEFAULT_IO_WEIGHT_ELASTIC).clamp(1, 10_000),
            gate_isolation: config.extra.get("job.gate_isolation").and_then(Value::as_bool).unwrap_or(DEFAULT_GATE_ISOLATION),
            own_cores: crate::own_cores::OwnCores::read(config),
            slots: SlotSettings::from_fab_config(config),
            cfg: nr_cfg, compute_slice, executor_ids, per_executor_roots, node_reserve: Mutex::new(HashMap::new()),
            node_meta: Mutex::new(HashMap::new()), active: Mutex::new(HashMap::new()),
            launching: Mutex::new(BTreeMap::new()), observe_cooldown_until: Mutex::new(HashMap::new()), unanswered_since: Mutex::new(HashMap::new()),
            door_asks: Mutex::new(HashMap::new()), door_taken: Mutex::new(HashMap::new()),
            adopt_probe_retries: u32::try_from(extra_u64(config, "node.adopt_probe_retries", DEFAULT_ADOPT_PROBE_RETRIES)).unwrap_or(u32::MAX).min(10),
            ssh_shared: Dial { argv: ssh_shared, lent: lent_shared, contact: Arc::clone(&config.node_contact) }, masters,
            ship_gates: (HostGate::new(1), HostGate::new(SHIPS_AT_ONCE)),
            launch_waits: Mutex::new(HashMap::new()),
            probe_gate: HostGate::new(usize::try_from(extra_u64(config, "node.adopt_ssh_per_node", DEFAULT_ADOPT_SSH_PER_NODE).max(1)).unwrap_or(usize::MAX)),
        };
        for node in snap.nodes.values() { let _ = exec.handles_node(node); }
        exec
    }

    fn lock_active(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, RunningRemote>>, FabError> {
        self.active.lock().map_err(|_| FabError::internal("node runner lock poisoned"))
    }

    fn lock_launching(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, bool>>, FabError> {
        self.launching.lock().map_err(|_| FabError::internal("node runner lock poisoned"))
    }

    fn is_launch_cancelled(&self, attempt_id: &str) -> bool {
        self.launching.lock().ok().and_then(|l| l.get(attempt_id).copied()).unwrap_or(false)
    }

    fn node_answered(&self, host: &str) { if let Ok(mut m) = self.unanswered_since.lock() { m.remove(host); } }

    fn active_target(&self, attempt_id: &str) -> Option<(String, String, PathBuf)> {
        let guard = self.active.lock().ok()?;
        let rc = guard.get(attempt_id)?;
        Some((rc.host.clone(), rc.node_root.clone(), rc.log_path.clone()))
    }

    /// The scope's IOWeight: `job.io_weight_held` for a grant held whole, `job.io_weight_elastic` for an elastic one;
    /// None (systemd's 100, the scope before `job.weight_by_claim`) while that switch is false.
    fn io_weight(&self, claim: &CpuClaim) -> Option<u64> {
        self.cpu_share.weight_by_claim.then(|| if claim.least.is_none() { self.io_weight_held } else { self.io_weight_elastic })
    }

    /// The run and resize scripts' job.gate_isolation words (GATE_HOLD_SH): on ("1" or ""), a gate ("1" or ""), and the
    /// node's reserved threads its budget leaves out.
    fn gate_args(&self, host: &str, gate: bool) -> (&'static str, &'static str, String) {
        let (reserve, _) = self.node_reserve.lock().ok().and_then(|m| m.get(host).copied()).unwrap_or_default();
        (if self.gate_isolation { "1" } else { "" }, if gate { "1" } else { "" }, reserve.effective().0.to_string())
    }

    fn cpu_quota_percent(&self, cores: u32, claim: &CpuClaim) -> Option<u64> {
        let cores = cores.max(claim.most.unwrap_or(0));
        (!self.cpu_share.bursts(claim) && self.cpu_quota_percent_per_core > 0).then(|| u64::from(cores.max(1)).saturating_mul(self.cpu_quota_percent_per_core))
    }

    /// A running attempt's resize (REMOTE_RESIZE_SH): its grant file and CPUWeight at `new_cores`, its CPUQuota as its
    /// claim's class gives it (`cpu_quota_percent`), or, `hold` (`Executor::hold_attempt`), at `new_cores` x
    /// `hold_percent_per_core` even where the scope would burst by its weight alone, or `cap` (`Executor::cap_attempt`)
    /// at an explicit CPU count (or `None` to restore exact `cpu_quota_percent`, confirmed). A confirmed move the node
    /// did not acknowledge is an error; a plain resize stays best effort.
    fn resize_scope(&self, attempt_id: &str, new_cores: u32, confirm: bool, hold: bool, cap: Option<u32>) -> Result<u32, FabError> {
        let target = self.lock_active()?.get_mut(attempt_id).map(|e| {
            let was = std::mem::replace(&mut e.cores, new_cores);
            (e.host.clone(), e.node_root.clone(), e.claim.clone(), was)
        });
        let Some((host, node_root, claim, was)) = target else {
            return if confirm { Err(FabError::new(ErrorCode::Unavailable, format!("attempt {attempt_id} runs on no node this executor follows: nothing held"))) } else { Ok(new_cores) };
        };
        let (cores_s, weight_s) = (new_cores.max(1).to_string(), self.cpu_share.weight(new_cores, &claim).to_string());
        let quota = if let Some(cap) = cap { Some(u64::from(cap.max(1)) * 100) } else if hold { Some(u64::from(new_cores.max(1)).saturating_mul(self.cpu_quota_percent_per_core.max(100))) } else { self.cpu_quota_percent(new_cores, &claim) };
        let quota_s = quota.map(|q| format!("{q}%")).unwrap_or_default();
        let (iso_s, gate_s, resv_s) = self.gate_args(&host, claim.gate());
        let out = self.ssh_quick(&host, &node_root, &format!("_GH_LOCK={GATE_LOCK_CMD}\n{GATE_HOLD_SH}{REMOTE_RESIZE_SH}"), &[attempt_id, &cores_s, &weight_s, &quota_s, iso_s, gate_s, &resv_s, &self.compute_slice], self.cfg.ssh_timeout);
        if let Err(e) = &out {
            // No answer, or one too late: the caller takes its claim back, and this attempt's cores are what they were.
            if let Some(entry) = self.lock_active()?.get_mut(attempt_id) { entry.cores = was; }
            if !confirm { return Err(FabError::new(ErrorCode::Unavailable, format!("{host} did not answer the resize of {attempt_id} to {new_cores} cores: {}", e.message))); }
        }
        if confirm {
            // The script's status is its last test's (a scope that is no gate ends on a false `[ -n "$GATE" ]`): its line says.
            let confirmed = out.as_ref().is_ok_and(|o| o.stdout.lines().any(|l| l == format!("fabd-node: RESIZED {attempt_id}")));
            if !confirmed {
                let why = match &out { Ok(o) => format!("rc {}: {}", o.rc, o.stdout.trim()), Err(e) => e.message.clone() };
                return Err(FabError::new(ErrorCode::Unavailable, format!("{host} did not confirm the hold of {attempt_id} at {quota_s}: {why}")));
            }
        }
        Ok(new_cores)
    }

    fn node_root_for(&self, host: &str) -> String {
        self.node_meta.lock().ok().and_then(|m| m.get(host).map(|(_, r)| r.clone())).unwrap_or_else(|| self.cfg.node_root.clone())
    }

    fn ssh_quick(&self, host: &str, node_root: &str, script: &str, args: &[&str], timeout: Duration) -> Result<SshOutput, FabError> {
        let call = |dial: &Dial| {
            let cmd = ssh_fed_cmd(dial, host, node_root, script, args)?;
            run_ssh_fed(cmd, host, None, timeout, ErrorCode::Unavailable)
        };
        let Some(masters) = &self.masters else { return call(&self.ssh_shared) };
        {
            let mut active = masters.active.lock().unwrap_or_else(|e| e.into_inner());
            if self.handing_off.load(Ordering::SeqCst) {
                // A late explicit cancel still runs, but must not create another master.
                drop(active);
                return call(&self.ssh);
            }
            *active += 1;
        }
        let result = call(&self.ssh_shared);
        let mut active = masters.active.lock().unwrap_or_else(|e| e.into_inner());
        *active -= 1;
        if *active == 0 { masters.idle.notify_all(); }
        result
    }

    fn remote_cancel(&self, host: &str, node_root: &str, key: &str) -> Result<bool, FabError> {
        valid_ssh_host(host)?;
        valid_remote_key(key)?;
        if !self.ssh.reaches(host) {
            return Err(FabError::new(ErrorCode::Unavailable, "node runner has no ssh command configured"));
        }
        let grace = self.kill_grace_s.parse::<u64>().unwrap_or(DEFAULT_KILL_GRACE_S);
        let timeout = self.cfg.ssh_timeout.saturating_add(Duration::from_secs(grace.saturating_add(5)));
        let out = self.ssh_quick(host, node_root, REMOTE_CANCEL_SH, &[key, &self.kill_grace_s], timeout).map_err(|mut e| {
            if e.code == ErrorCode::Unavailable && e.message.starts_with("ssh call timed out") { e.details = Some(serde_json::json!({"unanswered": true})); }
            e
        })?;
        if out.rc != 0 {
            let detail = if out.stderr.is_empty() { format!("exit {}", out.rc) } else { format!("exit {}: {}", out.rc, out.stderr) };
            let message = format!("remote cancel failed on {host} for {key}: {detail}");
            if out.rc == 255 && ship_link_dropped(&out.stderr) {
                return Err(FabError::with_details(ErrorCode::Unavailable, message, serde_json::json!({"unanswered": true})));
            }
            return Err(FabError::new(ErrorCode::Unavailable, message));
        }
        match out.stdout.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim) {
            Some("STOPPED") => Ok(true),
            Some("ABSENT") => Ok(false),
            other => Err(FabError::new(ErrorCode::Unavailable, format!("remote cancel on {host} for {key} returned unexpected output {other:?}"))),
        }
    }

    /// The node root of a host an attempt of the last process ran on: the node's record, else its executor's.
    fn persisted_root(&self, host: &str, executor_hint: Option<&str>) -> String {
        self.node_meta.lock().ok()
            .and_then(|m| m.get(host).map(|(_, r)| r.clone()))
            .or_else(|| executor_hint.and_then(|ex| self.per_executor_roots.get(ex).cloned()))
            .unwrap_or_else(|| self.cfg.node_root.clone())
    }

    /// What the node holds of attempt `key` (REMOTE_ADOPT_SH probe).
    fn node_attempt(&self, host: &str, node_root: &str, key: &str) -> Result<NodeAttempt, FabError> {
        valid_ssh_host(host)?;
        valid_remote_key(key)?;
        if !self.ssh.reaches(host) {
            return Err(FabError::new(ErrorCode::Unavailable, "node runner has no ssh command configured"));
        }
        let script = format!("{LIFELINE_SH}{REMOTE_ADOPT_SH}");
        let args = [key, "probe", self.kill_grace_s.as_str(), self.adopt_grace_s.as_str(), self.log_stream_poll_ms.as_str()];
        // ssh refused at its handshake (exit 255 with a reset or closed connection: sshd past MaxStartups) or a shared
        // connection that ended under the call says nothing of the attempt: asked again (node.adopt_probe_retries), at most
        // node.adopt_ssh_per_node at once per node. A timeout or an unreachable node is not asked again: a dead node's
        // probes would hold a restart's recover_orphans for each retry.
        let mut tried = 0u32;
        loop {
            let out = { let _turn = self.probe_gate.enter(host)?; self.ssh_quick(host, node_root, &script, &args, self.cfg.ssh_timeout)? };
            let line = out.stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
            let state = match (out.rc, parse_node_attempt(line)) {
                (0, Some(state)) => return Ok(state),
                (rc, _) => format!("attempt probe on {host} for {key}: exit {rc}, {line:?} {}", out.stderr),
            };
            if !(out.rc == 255 && ssh_refused_at_handshake(&out.stderr)) || tried >= self.adopt_probe_retries {
                let after = if tried > 0 { format!(" (after {} tries, node.adopt_probe_retries)", tried + 1) } else { String::new() };
                return Err(FabError::new(ErrorCode::Unavailable, format!("{state}{after}")));
            }
            std::thread::sleep(Duration::from_secs(1u64 << tried.min(5)));
            tried += 1;
        }
    }

    /// Follow an attempt's session (`execute`'s or `adopt_attempt`'s) until it ends, its attempt is cancelled, or the
    /// request's timeout passes (an overrun: the session's ssh group stopped and the node attempt cancelled); then close
    /// its lifeline.
    // writes: fleet's own
    fn follow_session(&self, req: &ExecutionRequest, node_root: &str, log_path: &Path, mut lifeline: Option<std::process::ChildStdin>, mut frame: &[u8], mut attach: Option<(&Path, &mut dyn FnMut())>) -> Result<Followed, FabError> {
        use std::os::fd::AsRawFd;
        let mut wall_expired = req.wall_expired(self.walls.get(), self.timeout_secs);
        let (mut exit_code, mut cancelled, mut overrun, mut lost) = (-1, false, false, None::<String>);
        loop {
            let expired = wall_expired();
            let done = {
                let mut guard = self.lock_active()?;
                let Some(entry) = guard.get_mut(&req.attempt_id) else {
                    if self.handing_off.load(Ordering::SeqCst) { return Err(FabError::draining("attempt.handoff", false)); }
                    break;
                };
                if entry.cancelled { cancelled = true; }
                match entry.child.try_wait()? {
                    Some(status) => {
                        exit_code = status.code().unwrap_or(-1);
                        if status.code().is_none() { lost = Some(status.to_string()); }
                        guard.remove(&req.attempt_id);
                        Some(false)
                    }
                    None if expired => {
                        overrun = true;
                        stop_group(&mut entry.child);
                        guard.remove(&req.attempt_id);
                        Some(true)
                    }
                    None => None,
                }
            };
            // Read only until the node acknowledges; a fast exit can race the first poll.
            // Never call back while holding the active-session lock (the callback updates the store).
            if let Some((path, ready)) = attach.take() {
                if read_regular(path).is_ok_and(|bytes| bytes.split(|&b| b == b'\n').any(|line| line == b"FABD-ADOPT READY")) {
                    ready();
                } else {
                    attach = Some((path, ready));
                }
            }
            if let Some(timed_out) = done {
                // Its wall ends a run only once its node says so: unsaid, it is a lost session's (`take_over`).
                if let Some(e) = timed_out.then(|| self.remote_cancel(&req.host, node_root, &req.attempt_id).err()).flatten() {
                    (overrun, lost) = (false, Some(format!("past its wall, and not known to have stopped: {}", e.message)));
                }
                break;
            }
            // A script or command can exceed the pipe before ssh reads a byte. Feed without the
            // active lock and under the same wall as the run. Keep stdin open as its lifeline.
            if !frame.is_empty() {
                if let Some(pipe) = lifeline.as_mut() {
                    match pipe.write(frame) {
                        Ok(0) => lifeline = None,
                        Ok(n) => frame = &frame[n..],
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if fleetd_infra::wait::ready(&[Some((pipe.as_raw_fd(), true))], Some(self.poll)).is_ok() { continue; }
                            lifeline = None;
                        }
                        Err(_) => lifeline = None, // as for a broken pipe, read the session's exit
                    }
                    continue;
                }
            }
            // Recheck membership under the lock so a handoff between poll and wait is not missed.
            let _wait = self.session_wake.wait_timeout_while(self.lock_active()?, self.poll, |active| {
                active.contains_key(&req.attempt_id)
            }).unwrap_or_else(|e| e.into_inner());
        }
        drop(lifeline);
        if overrun {
            if let Ok(mut f) = open_no_follow(log_path, fs::OpenOptions::new().append(true), false) {
                let note = format!("\n[fab] attempt {} exceeded timeout\n", req.attempt_id);
                let _ = f.write_all(note.as_bytes());
            }
        }
        if !cancelled && self.is_launch_cancelled(&req.attempt_id) {
            if overrun { cancelled = true; overrun = false; }
            else { lost = Some("cancel not confirmed by node".to_owned()); }
        }
        // REMOTE_RUN_SH refuses a short command frame before it can start the payload. Once the last
        // byte went into the pipe, even a lone ssh error could be job output, not a failed dial.
        Ok(Followed { exit_code, cancelled, overrun, lost, unsent: !frame.is_empty() })
    }

    /// Follow `req`'s attempt to its end once the session that held it is gone: the last process's (a restart's
    /// adoption), or this one's own (`lost`: how it ended). Its node says what became of it. One that ended by itself
    /// keeps its exit. One that still runs is taken over (`attach`), again and again for as long as its node keeps it
    /// without a session (node.lifeline_adopt_grace_s). One that is gone is an `Unavailable` error. A node that gives
    /// no answer is asked for that same time (unless we never sent the whole command), past a cancel and the wall too;
    /// where it still does not say that the run stopped, that is `ExecutorUnreachable`: it may live on there, and the
    /// node's next answer settles it (`JobEngine::settle_silent`). No time that passes here proves its end: its node
    /// counts from the end of its session, which a cut link shows it only by the keepalive of its sshd (TCP's own: two
    /// hours).
    fn take_over(&self, req: &ExecutionRequest, node_root: &str, log_path: &Path, mut lost: Option<String>, mut unsent: bool, confirmed: &mut dyn FnMut()) -> Result<ExecutionOutput, FabError> {
        let ended = |cancelled: bool| ExecutionOutput {
            exit_code: -1, log_path: log_path.to_string_lossy().into_owned(), cancelled, overrun: !cancelled, reserved_cpus: Vec::new(), cpu_s: None,
        };
        let stop = || self.remote_cancel(&req.host, node_root, &req.attempt_id).is_ok();
        let grace = Duration::from_secs(self.adopt_grace_s.parse().unwrap_or(DEFAULT_LIFELINE_ADOPT_GRACE_S));
        let mut wall_expired = req.wall_expired(self.walls.get(), self.timeout_secs);
        let (mut since, mut tries) = (Instant::now(), 0u32);
        loop {
            // Between two sessions it reads as one being launched: a look finds it alive, and a cancel leaves its word there.
            self.lock_launching()?.entry(req.attempt_id.clone()).or_insert(false);
            let found = self.node_attempt(&req.host, node_root, &req.attempt_id);
            let cancelled = self.is_launch_cancelled(&req.attempt_id);
            let handing_off = || if self.handing_off.load(Ordering::SeqCst) { Err(FabError::draining("attempt.handoff", false)) } else { Ok(()) };
            let spent = tries > 0 && since.elapsed() >= grace;
            let (alive, ended_there) = (matches!(found, Ok(NodeAttempt::Alive)), matches!(found, Ok(NodeAttempt::Ended(_))));
            unsent &= found.is_err();
            let gone = match found {
                Ok(NodeAttempt::Exited { code, log }) if !cancelled => { confirmed(); return self.exited_output(req, node_root, log_path, code, log); }
                // The session can fail just before the health probe sees the new boot.
                // The same proof must refund the try whichever thread arrives first.
                Ok(NodeAttempt::Ended(why)) if !cancelled && why.starts_with("rebooted ") => {
                    return Err(FabError::with_details(ErrorCode::Unavailable, format!("{} {why}", req.host), serde_json::json!({"node_rebooted":true})));
                }
                Ok(NodeAttempt::Ended(why)) if !cancelled => Some(why),
                Err(ref e) if spent || unsent => Some(e.message.clone()),
                Ok(_) if spent => Some(format!("no session to it held for {} s", grace.as_secs())),
                _ => None,
            };
            if !cancelled { handing_off()?; }
            let over = cancelled || (gone.is_none() && wall_expired());
            if over || gone.is_some() {
                let stopped = ended_there || unsent || stop();
                if over && stopped { return Ok(ended(cancelled)); }
                if let Some(why) = gone {
                    let how = lost.map(|how| format!("ssh session to {} lost ({how}); ", req.host)).unwrap_or_default();
                    let (code, end) = if stopped { (ErrorCode::Unavailable, "ended without its exit") } else { (ErrorCode::ExecutorUnreachable, "may still run") };
                    return Err(FabError::new(code, format!("{how}attempt {} on {} {end} ({why})", req.attempt_id, req.host)));
                }
                handing_off()?;
            } else if alive {
                let mut taken = false;
                match self.attach(req, node_root, log_path, &mut || { taken = true; confirmed(); })? {
                    Ok(out) => return Ok(out),
                    Err(how) => lost = Some(how),
                }
                if taken { (since, tries) = (Instant::now(), 0); }
            }
            let next = Instant::now() + Duration::from_secs(1 << tries.min(4));
            tries += 1;
            while Instant::now() < next && !self.handing_off.load(Ordering::SeqCst) && self.is_launch_cancelled(&req.attempt_id) == cancelled { std::thread::sleep(self.poll); }
        }
    }

    /// One session that takes over `req`'s running attempt (REMOTE_ADOPT_SH): a lifeline of this process, its node's log
    /// streamed into the hub log from the start, followed as `execute` follows its own. The inner Err says how it was lost.
    // writes: fleet's own
    fn attach(&self, req: &ExecutionRequest, node_root: &str, log_path: &Path, ready: &mut dyn FnMut()) -> Result<Result<ExecutionOutput, String>, FabError> {
        let output = |exit_code: i32, cancelled: bool, overrun: bool| ExecutionOutput {
            exit_code, log_path: log_path.to_string_lossy().into_owned(), cancelled, overrun, reserved_cpus: Vec::new(), cpu_s: None,
        };
        // The node log is the whole of the attempt's output: the hub log restarts from it.
        let _had = HadLog::aside(log_path);
        let log_file = File::create(log_path)?;
        let status_path = log_path.with_extension("adopt");
        let status_file = File::create(&status_path)?;
        let args = [req.attempt_id.as_str(), "attach", &self.kill_grace_s, &self.adopt_grace_s, &self.log_stream_poll_ms];
        let mut cmd = ssh_base_cmd(&self.ssh, &req.host, node_root, &format!("{LIFELINE_SH}{REMOTE_ADOPT_SH}"), &args)?;
        cmd.stdin(Stdio::piped()).stdout(Stdio::from(log_file)).stderr(Stdio::from(status_file));
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;
        let lifeline = {
            let mut guard = self.lock_active()?;
            if self.handing_off.load(Ordering::SeqCst) { return Err(FabError::draining("attempt.handoff", false)); }
            // As a launch: whoever cancels from here on finds the session.
            let mut launching = self.lock_launching()?;
            if launching.get(&req.attempt_id).copied().unwrap_or(false) { return Ok(Err("cancelled".to_owned())); }
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(e) => return Ok(Err(format!("ssh spawn failed: {e}"))),
            };
            launching.remove(&req.attempt_id);
            let stdin = child.stdin.take();
            guard.insert(req.attempt_id.clone(), RunningRemote {
                child, host: req.host.clone(), node_root: node_root.to_owned(),
                log_path: log_path.to_owned(), cancelled: false, cores: req.cores, claim: req.cpu_claim.clone(),
            });
            stdin
        };
        let f = self.follow_session(req, node_root, log_path, lifeline, &[], Some((&status_path, &mut *ready)))?;
        // fail-open-allow: fails closed: a status the hub cannot read says nothing of the run, so its node is asked.
        let status = fs::read_to_string(&status_path).unwrap_or_default();
        let _ = fs::remove_file(&status_path);
        if f.cancelled || f.overrun { return Ok(Ok(output(f.exit_code, f.cancelled, f.overrun))); }
        if self.is_launch_cancelled(&req.attempt_id) { return Ok(Err("cancel pending".to_owned())); }
        let state = status.lines().rev().find_map(|l| l.strip_prefix("FABD-ADOPT ")).map(str::trim).unwrap_or_default();
        if let Some(NodeAttempt::Exited { code, .. }) = parse_node_attempt(state) { ready(); return Ok(Ok(output(code, false, false))); }
        if state == "ENDED superseded" {
            // Another session holds the attempt now: it is that one's to end.
            return Err(FabError::new(ErrorCode::Unavailable, format!("attempt {} on {} ended without its exit here (superseded: another session holds it)", req.attempt_id, req.host)));
        }
        Ok(Err(f.lost.unwrap_or_else(|| format!("exit {}{}", f.exit_code, status.lines().last().map(|l| format!(", {l}")).unwrap_or_default()))))
    }

    /// The end of a run its node says ended by itself with `code`: that code stands, whatever becomes of the connection from
    /// here on, and nothing is told to stop it. Its node's log (`log`; a run from before it has none) is the whole of its
    /// output: it takes the hub log's place once it is all here; until then, and when it cannot be read, the hub log stays.
    // writes: fleet's own
    fn exited_output(&self, req: &ExecutionRequest, node_root: &str, log_path: &Path, code: i32, log: bool) -> Result<ExecutionOutput, FabError> {
        if log {
            let part = log_path.with_extension("log.part");
            if let Err(e) = self.read_exited_log(req, node_root, &part).and_then(|()| Ok(fs::rename(&part, log_path)?)) {
                let _ = fs::remove_file(&part);
                if e.code == ErrorCode::Draining { return Err(e); }
                // fail-open-allow: a note in the log; the run's exit is answered either way.
                if let Ok(mut f) = open_no_follow(log_path, fs::OpenOptions::new().create(true).append(true), false) {
                    let note = format!("\n[fab] this log may lack its end: {} did not give it whole ({}); it keeps it as ~/fab/logs/{}.log\n", req.host, e.message, req.attempt_id);
                    let _ = f.write_all(note.as_bytes());
                }
            }
        }
        Ok(ExecutionOutput { exit_code: code, log_path: log_path.to_string_lossy().into_owned(), cancelled: false, overrun: false, reserved_cpus: Vec::new(), cpu_s: None })
    }

    /// The node's log of a run that ended, into `part`: Ok only when it is whole.
    // writes: fleet's own
    fn read_exited_log(&self, req: &ExecutionRequest, node_root: &str, part: &Path) -> Result<(), FabError> {
        let status_path = part.with_extension("adopt");
        let args = [req.attempt_id.as_str(), "attach", &self.kill_grace_s, &self.adopt_grace_s, &self.log_stream_poll_ms];
        let mut cmd = ssh_base_cmd(&self.ssh, &req.host, node_root, &format!("{LIFELINE_SH}{REMOTE_ADOPT_SH}"), &args)?;
        cmd.stdin(Stdio::null()).stdout(Stdio::from(File::create(part)?)).stderr(Stdio::from(File::create(&status_path)?));
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;
        let mut child = cmd.spawn()?;
        let began = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? { break status; }
            let handed = self.handing_off.load(Ordering::SeqCst);
            if handed || began.elapsed() >= self.launch_timeout {
                stop_group(&mut child);
                let _ = fs::remove_file(&status_path);
                return Err(if handed { FabError::draining("attempt.handoff", false) }
                    else { FabError::new(ErrorCode::Unavailable, format!("not read in {:?} (launch.timeout_s)", self.launch_timeout)) });
            }
            std::thread::sleep(self.poll);
        };
        // fail-open-allow: fails closed: a status the hub cannot read does not say the log is whole.
        let said = fs::read_to_string(&status_path).unwrap_or_default();
        let _ = fs::remove_file(&status_path);
        let whole = status.success() && matches!(said.lines().rev().find_map(|l| l.strip_prefix("FABD-ADOPT ")).and_then(parse_node_attempt), Some(NodeAttempt::Exited { .. }));
        if whole { Ok(()) } else { Err(FabError::new(ErrorCode::Unavailable, format!("the connection ended first ({status})"))) }
    }

    /// Make the attempt's room on its node's overflow volume (SPILL_ROOM_SH) before anything is shipped into it. A node
    /// that cannot is an infra failure of the attempt, never a quiet fallback onto the hot store admission refused.
    fn spill_room(&self, req: &ExecutionRequest, node_root: &str) -> Result<(), FabError> {
        let out = self.ssh_quick(&req.host, node_root, SPILL_ROOM_SH, &[&req.attempt_id], self.cfg.ssh_timeout)?;
        if out.rc != 0 {
            return Err(FabError::new(ErrorCode::Unavailable, format!(
                "{}: no room on its overflow volume for {} (rc {}): {}", req.host, req.attempt_id, out.rc, out.stderr.chars().take(300).collect::<String>())));
        }
        Ok(())
    }

    /// This push's turn: its mirror's first, so a queue behind one node takes no turn from another.
    /// Both end with the guards, however the push ends. None: the attempt was cancelled while it waited. The wait is the
    /// attempt's `launch_wait`, is bounded by launch.timeout_s and is no part of the push's own time.
    fn ship_turn(&self, req: &ExecutionRequest, mirror_path: &str) -> Result<Option<ShipTurn<'_>>, FabError> {
        let (mirrors, all) = &self.ship_gates;
        let (began, since_ms) = (Instant::now(), now_ms());
        let before = self.launch_wait(&req.attempt_id).map_or(0, |w| w.waited_ms);
        let mut waited = false;
        let mut look = |why: String| {
            waited = true;
            if self.is_launch_cancelled(&req.attempt_id) { return Err(FabError::internal("cancelled while waiting to ship")); }
            if self.handing_off.load(Ordering::SeqCst) { return Err(FabError::draining("attempt.handoff", false)); }
            if began.elapsed() >= self.launch_timeout {
                return Err(FabError::new(ErrorCode::Unavailable, format!("{why}: no turn in {:?} (launch.timeout_s)", self.launch_timeout)));
            }
            if let Ok(mut m) = self.launch_waits.lock() {
                m.insert(req.attempt_id.clone(), LaunchWait { why, since_ms, waited_ms: before, waiting: true });
            }
            Ok(())
        };
        let held = mirrors.enter_unless(&format!("{}:{mirror_path}", req.host), SHIP_WAIT_LOOK, || {
            look(format!("waiting to ship its source: another job is shipping this repo to {}, one at a time", req.host))
        }).and_then(|mirror| {
            let slot = all.enter_unless("", SHIP_WAIT_LOOK, || {
                look(format!("waiting to ship its source: {} other source ships are packing, the most at once", all.cap))
            })?;
            Ok((mirror, slot))
        });
        let spent = began.elapsed();
        if waited {
            if let Some(w) = self.launch_waits.lock().ok().as_mut().and_then(|m| m.get_mut(&req.attempt_id)) {
                w.waited_ms = before.saturating_add(u64::try_from(spent.as_millis()).unwrap_or(u64::MAX));
                w.waiting = false;
            }
        }
        match held {
            Ok(held) => Ok(Some(ShipTurn { _held: held, waited: spent })),
            Err(_) if self.is_launch_cancelled(&req.attempt_id) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn ship_tip_if_needed(&self, req: &ExecutionRequest, node_root: &str) -> Result<Option<String>, FabError> {
        if req.workdir.is_some() { return Ok(req.workdir.clone()); }
        let Some(ref tip) = req.tip else { return Ok(None); };
        // A tree-ish never starts with '-' (git check-ref-format), so one that does is an option git would take.
        if tip.is_empty() || tip.starts_with('-') || tip.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(FabError::bad_request(format!("invalid tip '{tip}'")));
        }
        let bare = req.source_bare_dir.as_ref().ok_or_else(|| {
            FabError::not_found(format!("source bare repository missing for requested tip '{tip}'"))
        })?;
        // Resolve to a full 40-hex commit OID first so `git push` accepts short SHAs/refs too.
        let rev_spec = format!("{tip}^{{commit}}");
        let mut rev_cmd = Command::new("git");
        scrub_git_cmd(&mut rev_cmd);
        rev_cmd.arg("--git-dir").arg(bare).args(["rev-parse", "--verify", "--end-of-options", rev_spec.as_str()]);
        let rev_res = bounded(&mut rev_cmd, None, self.launch_timeout)
            .map_err(|e| FabError::internal(format!("git rev-parse {tip} spawn failed: {e}")))?;
        if !rev_res.finished() {
            return Err(FabError::internal(format!("git rev-parse {tip} timed out after {:?}", self.launch_timeout)));
        }
        if rev_res.code() != Some(0) {
            return Err(FabError::internal(format!("git rev-parse {tip} failed: {}", rev_res.err_text().trim())));
        }
        let resolved_tip = rev_res.out_text().trim().to_owned();
        if resolved_tip.len() != 40 || !resolved_tip.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(FabError::internal(format!("git rev-parse {tip} returned invalid commit '{resolved_tip}'")));
        }
        let mirror_key = mirror_key_for_request(req, bare);
        let mirror_path = format!("{}/hot/mirrors/{mirror_key}.git", node_root.trim_end_matches('/'));
        let remote_spec = if req.host.contains(':') && !req.host.starts_with('[') {
            format!("[{}]:{mirror_path}", req.host)
        } else {
            format!("{}:{mirror_path}", req.host)
        };
        let mut deadline = Instant::now() + self.launch_timeout;

        let refspec = format!("+{resolved_tip}:refs/fab/{}", req.attempt_id);
        let (mut raced, mut dropped) = (0u32, 0u32);
        for tried in 1.. {
            self.ssh.may(&req.host)?;
            let Some(turn) = self.ship_turn(req, &mirror_path)? else { return Ok(None); };
            deadline += turn.waited;
            let rp_arg = format!("--receive-pack={}", remote_receive_pack_cmd(tried > 1));
            let mut push_cmd = Command::new("git");
            scrub_git_cmd(&mut push_cmd);
            push_cmd
                .env("GIT_SSH_COMMAND", git_ssh_command(&self.ssh.to(&req.host, node_root).0))
                .arg("--git-dir").arg(bare)
                // One delta thread, as the store's roll-up (sources.rs compact_store): each thread keeps a window of its own.
                .args(["-c", "pack.threads=1", "push", "--porcelain", rp_arg.as_str(), remote_spec.as_str(), refspec.as_str()])
                .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            fleetd_infra::isolation::configure_child_isolation(&mut push_cmd, &[], None)?;
            let mut push_child = push_cmd.spawn()
                .map_err(|e| FabError::new(ErrorCode::Unavailable, format!("git push ship tip failed on {}: {e}", req.host)))?;
            let push_out = drain_capped(push_child.stdout.take(), SHIP_STDOUT_CAP);
            let push_err = drain_capped(push_child.stderr.take(), SHIP_STDERR_CAP);
            let mut push_status = None;
            let stopped = loop {
                if push_status.is_none() { push_status = push_child.try_wait()?; }
                if push_status.is_some() { break None; }
                if self.is_launch_cancelled(&req.attempt_id) { break Some("cancelled"); }
                if Instant::now() >= deadline { break Some("timed out"); }
                thread::sleep(self.poll.min(Duration::from_millis(50)));
            };
            if let Some(why) = stopped {
                if push_status.is_none() { stop_group(&mut push_child); }
                let _ = joined(push_out);
                let _ = joined(push_err);
                if why == "cancelled" { return Ok(None); }
                return Err(FabError::new(ErrorCode::Unavailable, format!("ssh ship tip {why} on {} after {:?}", req.host, self.launch_timeout)));
            }
            let (push_out_s, push_err_s) = (joined(push_out), joined(push_err));
            drop(turn);
            if push_status.is_some_and(|s| s.success()) { break; }
            // A link refused at connect goes again after node.ship_link_wait_ms, up to node.ship_link_tries pushes; a lost pack
            // race at once, up to node.ship_tries; any other refusal is final.
            let again = if ship_link_dropped(&push_err_s) { dropped += 1; dropped < self.ship_link_tries }
                else if ship_lost_pack_race(&push_err_s) { raced += 1; raced < self.ship_tries }
                else { false };
            if !again {
                let detail = if !push_err_s.trim().is_empty() { push_err_s.trim() } else { push_out_s.trim() };
                return Err(FabError::new(ErrorCode::Unavailable, format!("ssh ship tip push failed on {}: {detail}", req.host)));
            }
            if ship_link_dropped(&push_err_s) {
                let until = Instant::now() + self.ship_link_wait;
                while Instant::now() < until {
                    if self.is_launch_cancelled(&req.attempt_id) { return Ok(None); }
                    if Instant::now() >= deadline {
                        return Err(FabError::new(ErrorCode::Unavailable, format!("ssh ship tip timed out on {} after {:?}", req.host, self.launch_timeout)));
                    }
                    thread::sleep(self.poll.min(Duration::from_millis(50)));
                }
            }
        }

        let mut cmd = ssh_base_cmd(&self.ssh, &req.host, node_root, CHECKOUT_WT_SH, &[&req.attempt_id, &mirror_key, &resolved_tip, req.env.get(SPARE_CHECKOUTS_ENV).map_or("", String::as_str)])?;
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;
        let mut ssh_child = cmd.spawn()
            .map_err(|e| FabError::new(ErrorCode::Unavailable, format!("ssh checkout tip failed on {}: {e}", req.host)))?;
        let (ssh_out, ssh_err) = (drain_capped(ssh_child.stdout.take(), SHIP_STDOUT_CAP), drain_capped(ssh_child.stderr.take(), SHIP_STDERR_CAP));
        let mut ssh_status = None;
        let stopped = loop {
            if ssh_status.is_none() { ssh_status = ssh_child.try_wait()?; }
            if ssh_status.is_some() { break None; }
            if self.is_launch_cancelled(&req.attempt_id) { break Some("cancelled"); }
            if Instant::now() >= deadline { break Some("timed out"); }
            thread::sleep(self.poll.min(Duration::from_millis(50)));
        };
        if let Some(why) = stopped {
            if ssh_status.is_none() { stop_group(&mut ssh_child); }
            let _ = joined(ssh_out);
            let _ = joined(ssh_err);
            if why == "cancelled" { return Ok(None); }
            return Err(FabError::new(ErrorCode::Unavailable, format!("ssh ship tip checkout {why} on {} after {:?}", req.host, self.launch_timeout)));
        }
        let ssh_err = joined(ssh_err);
        if !ssh_status.is_some_and(|s| s.success()) {
            return Err(FabError::new(ErrorCode::Unavailable, format!("ssh ship tip checkout failed on {}: {}", req.host, ssh_err.trim())));
        }
        let ssh_out = whole_reply(ssh_out, &req.host)?;
        let wt = ssh_out.lines().next_back().unwrap_or("").trim().to_owned();
        Ok((!wt.is_empty()).then_some(wt))
    }

    /// Run `script` on the node with `writer` feeding its stdin. A reply past `reply_cap` bytes is an error, never a shorter reply.
    fn ssh_stream_input<F>(&self, req: &ExecutionRequest, node_root: &str, script: &str, args: &[&str], reply_cap: usize, writer: F) -> Result<Option<SshOutput>, FabError>
    where F: FnOnce(&mut std::process::ChildStdin) -> Result<(), FabError> + Send + 'static {
        let cmd = ssh_base_cmd(&self.ssh, &req.host, node_root, script, args)?;
        stream_into(cmd, &req.host, reply_cap, self.launch_timeout, self.poll, &|| self.is_launch_cancelled(&req.attempt_id), writer)
    }

}

/// Feeds one script of the input layout its stdin, wherever it runs: (script, args, reply cap, writer). None: cancelled.
type RunThere<'a> = dyn Fn(&str, &[&str], usize, StdinWriter) -> Result<Option<SshOutput>, FabError> + 'a;
type StdinWriter = Box<dyn FnOnce(&mut std::process::ChildStdin) -> Result<(), FabError> + Send>;

fn send_bytes(run: &RunThere, script: &str, args: &[&str], payload: Vec<u8>) -> Result<Option<SshOutput>, FabError> {
    run(script, args, SHIP_STDOUT_CAP, Box::new(move |stdin| Ok(stdin.write_all(&payload)?)))
}

/// Runs `cmd` with `writer` feeding its stdin. A reply past `reply_cap` bytes is an error, never a shorter reply.
fn stream_into(mut cmd: Command, host: &str, reply_cap: usize, timeout: Duration, poll: Duration, cancelled: &dyn Fn() -> bool,
    writer: impl FnOnce(&mut std::process::ChildStdin) -> Result<(), FabError> + Send + 'static) -> Result<Option<SshOutput>, FabError> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;
    let mut ssh_child = cmd.spawn().map_err(|e| FabError::new(ErrorCode::Unavailable, format!("input spawn failed on {host}: {e}")))?;
    let mut stdin = ssh_child.stdin.take().ok_or_else(|| FabError::internal("input child has no stdin"))?;
    let (ssh_out, ssh_err) = (drain_capped(ssh_child.stdout.take(), reply_cap), drain_capped(ssh_child.stderr.take(), SHIP_STDERR_CAP));
    let write_handle = thread::spawn(move || -> Result<(), FabError> { let res = writer(&mut stdin); drop(stdin); res });
    let deadline = Instant::now() + timeout;
    let mut status = None;
    let stopped = loop {
        if let Some(st) = ssh_child.try_wait()? { status = Some(st); break None; }
        if cancelled() { break Some("cancelled"); }
        if Instant::now() >= deadline { break Some("timed out"); }
        thread::sleep(poll.min(Duration::from_millis(50)));
    };
    if let Some(why) = stopped {
        stop_group(&mut ssh_child);
        let _ = write_handle.join();
        let _ = joined(ssh_out);
        let _ = joined(ssh_err);
        if why == "cancelled" { return Ok(None); }
        return Err(FabError::new(ErrorCode::Unavailable, format!("input ship {why} on {host} after {:?}", timeout)));
    }
    let write_res = write_handle.join().map_err(|_| FabError::internal("input writer thread panicked"))?;
    let stderr = joined(ssh_err);
    let rc = status.and_then(|s| s.code()).unwrap_or(255);
    if rc == 0 || matches!(&write_res, Err(e) if matches!(e.code, ErrorCode::BadRequest | ErrorCode::NotFound)) {
        write_res?;
    }
    // A failed script's stdout is only shown; a finished one's is acted on.
    let stdout = if rc == 0 { whole_reply(ssh_out, host)? } else { joined(ssh_out) };
    Ok(Some(SshOutput { rc, stdout, stderr: stderr.trim().to_owned(), via_watch: false }))
}

fn staged_input_candidates(inputs_dir: &Path, project: &str, digest: &str) -> Result<StagedCandidates, FabError> {
    let proj = crate::path_segment(project)?.to_owned();
    let dig = validate_sha256_hex(digest)?.to_owned();
    let proj_dir = inputs_dir.join(&proj);
    let manifest = proj_dir.join("manifests").join(format!("{dig}.json"));
    let tar = proj_dir.join("blobs").join(&dig);
    Ok(StagedCandidates { proj, dig, proj_dir, manifest, tar })
}

fn resolve_staged_input(inputs_dir: &Path, project: &str, digest: &str) -> Result<StagedInput, FabError> {
    let c = staged_input_candidates(inputs_dir, project, digest)?;
    if existing_regular_file(&c.manifest)? {
        let raw = read_regular(&c.manifest).map_err(|e| FabError::internal(format!("read input manifest: {e}")))?;
        let actual = sha256_hex(&raw);
        if actual != c.dig {
            return Err(FabError::bad_request(format!("input manifest sha256 mismatch: expected {}, computed {actual}", c.dig)));
        }
        let entries = parse_manifest_entries(&raw)?;
        let mut blobs: BTreeMap<String, (PathBuf, u64)> = BTreeMap::new();
        for entry in &entries {
            let InputEntryKind::File { ref sha256, size } = entry.kind else { continue };
            if let Some((_, prev_size)) = blobs.get(sha256) {
                if *prev_size != size { return Err(FabError::bad_request(format!("manifest lists conflicting sizes for blob {sha256}"))); }
                continue;
            }
            let blob_path = c.proj_dir.join("blobs").join(sha256);
            if !existing_regular_file(&blob_path)? {
                return Err(FabError::not_found(format!("input blob '{sha256}' not found in project '{}'", c.proj)));
            }
            let meta = fs::symlink_metadata(&blob_path)?;
            if meta.len() != size {
                return Err(FabError::bad_request(format!("input blob '{sha256}' size mismatch: expected {size}, found {}", meta.len())));
            }
            blobs.insert(sha256.clone(), (blob_path, size));
        }
        return Ok(StagedInput::Manifest { digest: c.dig, entries, blobs });
    }
    if existing_regular_file(&c.tar)? {
        let entries = validate_tar_and_digest(&c.tar, &c.dig)?;
        return Ok(StagedInput::LegacyTar { digest: c.dig, tar_path: c.tar, entries });
    }
    Err(FabError::not_found(format!("input '{}' not found in project '{}'", c.dig, c.proj)))
}

fn ship_manifest_input(run: &RunThere, req: &ExecutionRequest, digest: String, entries: Vec<InputManifestEntry>, blobs: BTreeMap<String, (PathBuf, u64)>) -> Result<Option<String>, FabError> {
    // Lost between the node's word and its use (a clean-up), a blob is asked for and sent again.
    for tries_left in (0..INPUT_TRIES).rev() {
        if !send_missing_blobs(run, req, &blobs)? { return Ok(None); }
        let mat_payload = encode_materialize_records(&digest, &entries);
        let Some(mat_out) = send_bytes(run, INPUT_MATERIALIZE_SH, &[&req.attempt_id], mat_payload)? else { return Ok(None); };
        if mat_out.rc == 0 && mat_out.stdout.trim().starts_with("OK ") { break; }
        let err = input_ssh_error(&req.host, "input-materialize", &mat_out);
        if tries_left == 0 || mat_out.rc == 255 { return Err(err); }
        eprintln!("fabd: {} attempt {}: {}; its input is laid out again", req.job_id, req.attempt_id, err.message);
    }
    Ok(Some(digest))
}

/// Sends the node every blob of `blobs` it says it lacks. False: the attempt was cancelled meanwhile.
fn send_missing_blobs(run: &RunThere, req: &ExecutionRequest, blobs: &BTreeMap<String, (PathBuf, u64)>) -> Result<bool, FabError> {
    if !blobs.is_empty() {
        let mut want_payload = Vec::new();
        for (sha, (_, sz)) in blobs {
            let sz_s = sz.to_string();
            push_nul(&mut want_payload, &[sha.as_bytes(), sz_s.as_bytes()]);
        }
        // The node names at most every blob asked about, one line each.
        let want_cap = blobs.keys().map(|sha| sha.len() + 1).sum::<usize>() + SHIP_STDOUT_CAP;
        let Some(want_out) = run(INPUT_WANT_SH, &[], want_cap, Box::new(move |stdin| Ok(stdin.write_all(&want_payload)?)))? else { return Ok(false); };
        if want_out.rc != 0 { return Err(input_ssh_error(&req.host, "input-want", &want_out)); }
        let mut to_send: Vec<(String, PathBuf, u64)> = Vec::new();
        for line in want_out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Some((path, sz)) = blobs.get(line) else {
                return Err(FabError::internal(format!("node {} asked for unknown input blob '{line}'", req.host)));
            };
            to_send.push((line.to_owned(), path.clone(), *sz));
        }
        if !to_send.is_empty() {
            let Some(put_out) = run(INPUT_BLOBS_SH, &[], SHIP_STDOUT_CAP, Box::new(move |stdin| {
                for (sha, path, expected_size) in to_send {
                    let f = open_verified_regular(&path)?;
                    let mut header = Vec::with_capacity(512);
                    push_tar_header(&mut header, b'0', sha.as_bytes(), b"", expected_size);
                    stdin.write_all(&header)?;
                    stream_verified_file(f, stdin, &sha, Some(expected_size), "blob")?;
                    let pad = pad_512(expected_size) as usize;
                    if pad > 0 { stdin.write_all(&[0u8; 512][..pad])?; }
                }
                stdin.write_all(&[0u8; 1024])?;
                Ok(())
            }))? else { return Ok(false); };
            if put_out.rc != 0 || put_out.stdout.trim() != "PUT" { return Err(input_ssh_error(&req.host, "input-blobs", &put_out)); }
        }
    }
    Ok(true)
}

fn ship_tar_input(run: &RunThere, req: &ExecutionRequest, digest: String, tar_path: PathBuf, entries: Vec<String>) -> Result<Option<String>, FabError> {
    let Some(has_out) = send_bytes(run, HAS_TAR_INPUT_SH, &[&digest], Vec::new())? else { return Ok(None); };
    if has_out.rc == 255 { return Err(input_ssh_error(&req.host, "input-has-tar", &has_out)); }
    if !(has_out.rc == 0 && has_out.stdout.trim() == "HELD") {
        let expected = digest.clone();
        let Some(put_out) = run(PUT_TAR_INPUT_SH, &[&digest], SHIP_STDOUT_CAP, Box::new(move |stdin| {
            stream_verified_file(open_verified_regular(&tar_path)?, stdin, &expected, None, "tar")
        }))? else { return Ok(None); };
        if put_out.rc != 0 || put_out.stdout.trim() != "PUT" { return Err(input_ssh_error(&req.host, "input-put-tar", &put_out)); }
    }
    let manifest_bytes = json!({ "format": INPUT_LEGACY_FORMAT, "sha256": &digest, "entries": entries }).to_string().into_bytes();
    let Some(ext_out) = send_bytes(run, EXTRACT_TAR_INPUT_SH, &[&req.attempt_id, &digest], manifest_bytes)? else { return Ok(None); };
    if ext_out.rc != 0 || !ext_out.stdout.trim().starts_with("OK ") { return Err(input_ssh_error(&req.host, "input-extract-tar", &ext_out)); }
    Ok(Some(digest))
}

/// Lays a staged input out where `run`'s scripts have their node root. False: the attempt was cancelled meanwhile.
fn ship_input(run: &RunThere, req: &ExecutionRequest, staged: StagedInput) -> Result<bool, FabError> {
    Ok(match staged {
        StagedInput::Manifest { digest, entries, blobs } => ship_manifest_input(run, req, digest, entries, blobs)?,
        StagedInput::LegacyTar { digest, tar_path, entries } => ship_tar_input(run, req, digest, tar_path, entries)?,
    }.is_some())
}

/// What a machine without the GNU tools has in their place, for the input scripts run on it: a Mac has shasum, and its
/// stat, mv and chmod take other words. Where the GNU tool answers, nothing is put in its place.
const LOCAL_TOOLS_SH: &str = r#"
BIN="$R/bin"
mkdir -p "$BIN" || exit 4
shim() { printf '#!/bin/sh\n%s\n' "$2" >"$BIN/$1" && chmod 0755 "$BIN/$1" || exit 4; }
command -v sha256sum >/dev/null || shim sha256sum 'exec shasum -a 256 "$@"'
stat -c %s / >/dev/null 2>&1 || shim stat "[ \"\$1\" != -c ] || { shift 2; exec '$(command -v stat)' -f '%z %N' \"\$@\"; }; exec '$(command -v stat)' \"\$@\""
mv --version >/dev/null 2>&1 || shim mv "[ \"\$2\" != -t ] || { d=\$3; shift 3; [ \"\$1\" != -- ] || shift; exec '$(command -v mv)' -f -- \"\$@\" \"\$d\"; }; exec '$(command -v mv)' \"\$@\""
chmod --version >/dev/null 2>&1 || shim chmod "m=\$1; shift; [ \"\$1\" != -- ] || shift; exec '$(command -v chmod)' \"\$m\" \"\$@\""
PATH="$BIN:$PATH"
"#;

/// The input of a job that runs on this machine, laid out at `scratch`/input by the same scripts a node runs, with
/// `scratch`/lay as their node root. False: the attempt was cancelled meanwhile.
// writes: fleet's own
pub(crate) fn lay_out_input_here(inputs_dir: &Path, req: &ExecutionRequest, scratch: &Path, timeout: Duration, poll: Duration,
    cancelled: &dyn Fn() -> bool) -> Result<bool, FabError> {
    let Some((ref project, ref digest)) = req.input else { return Ok(true) };
    let staged = resolve_staged_input(inputs_dir, project, digest)?;
    let lay = scratch.join("lay");
    fs::create_dir_all(&lay)?;
    let root = shell_quote(&lay.to_string_lossy());
    let run = |script: &str, args: &[&str], cap: usize, writer: StdinWriter| {
        let mut cmd = Command::new("bash");
        cmd.args(["-c", &format!("R={root}{LOCAL_TOOLS_SH}{script}"), "fabd-input"]).args(args);
        stream_into(cmd, &req.host, cap, timeout, poll, cancelled, writer)
    };
    let sent = ship_input(&run, req, staged)?;
    if sent { fs::rename(lay.join("hot/jobs").join(&req.attempt_id).join("input"), scratch.join("input"))?; }
    fs::remove_dir_all(&lay)?;
    Ok(sent)
}

/// How often an attempt lays its input out before it gives up on the node.
const INPUT_TRIES: u32 = 3;
const INPUT_LEGACY_FORMAT: &str = "fabd-input-1";
const INPUT_TAR_META_CAP: u64 = 1 << 20;

const INPUT_WANT_SH: &str = r#"
umask 077
BLOBS="$R/hot/blobs"
if [ -d "$BLOBS" ] && [ ! -L "$BLOBS" ]; then
  if [ -n "$(find "$BLOBS" -maxdepth 0 -perm /077 2>/dev/null)" ]; then
    chmod 0700 -- "$BLOBS" || exit 4
    find "$BLOBS" -xdev -type d -perm /077 -exec chmod 0700 -- {} + 2>/dev/null || true
  fi
else
  mkdir -p -m 700 "$BLOBS" || exit 4
fi
chmod 0700 -- "$BLOBS" || exit 4
IN="$R/hot/input"
if [ -d "$IN" ] && [ ! -L "$IN" ] && [ -n "$(find "$IN" -maxdepth 0 -perm /077 2>/dev/null)" ]; then
  chmod 0700 -- "$IN" 2>/dev/null || true
  find "$IN" -xdev -type f -perm /077 -exec chmod go-rwx -- {} + 2>/dev/null || true
fi
JOBS="$R/hot/jobs"
if [ -d "$JOBS" ] && [ ! -L "$JOBS" ] && [ -n "$(find "$JOBS" -maxdepth 0 -perm /077 2>/dev/null)" ]; then
  chmod 0700 -- "$JOBS" 2>/dev/null || true
  find "$JOBS" -xdev -mindepth 2 -maxdepth 2 -name input -type d -perm /077 -exec chmod 0700 -- {} + 2>/dev/null || true
fi
ASK_SHA=()
ASK_SZ=()
ASK_PATH=()
while IFS= read -r -d '' SHA && IFS= read -r -d '' SZ; do
  ASK_SHA+=("$SHA")
  ASK_SZ+=("$SZ")
  ASK_PATH+=("$BLOBS/${SHA:0:2}/$SHA")
done
# Marked as used first and looked for after: the clean-up (node_gc_remote.sh) takes a blob by its age, and one it took
# before the mark is then seen missing and asked for.
if [ "${#ASK_PATH[@]}" -gt 0 ]; then
  printf '%s\0' "${ASK_PATH[@]}" | xargs -0 touch -c -h -- 2>/dev/null || true
fi
CAND_SHA=()
CAND_SZ=()
CAND_PATH=()
for ((i = 0; i < ${#ASK_SHA[@]}; i++)); do
  SHA=${ASK_SHA[$i]}
  SZ=${ASK_SZ[$i]}
  B=${ASK_PATH[$i]}
  if [ -f "$B" ] && [ ! -L "$B" ]; then
    CAND_SHA+=("$SHA")
    CAND_SZ+=("$SZ")
    CAND_PATH+=("$B")
  else
    printf '%s\n' "$SHA"
  fi
done
if [ "${#CAND_PATH[@]}" -gt 0 ]; then
  declare -A HAVE_SZ=()
  while IFS= read -r LINE; do
    HAVE_SZ["${LINE##*/}"]=${LINE%% *}
  done < <(printf '%s\0' "${CAND_PATH[@]}" | xargs -0 stat -c '%s %n' -- 2>/dev/null || true)
  for ((i = 0; i < ${#CAND_SHA[@]}; i++)); do
    SHA=${CAND_SHA[$i]}
    [ "${HAVE_SZ[$SHA]:-}" = "${CAND_SZ[$i]}" ] || printf '%s\n' "$SHA"
  done
fi
exit 0
"#;

const INPUT_BLOBS_SH: &str = r#"
umask 077
BLOBS="$R/hot/blobs"
if [ -d "$BLOBS" ] && [ ! -L "$BLOBS" ]; then
  if [ -n "$(find "$BLOBS" -maxdepth 0 -perm /077 2>/dev/null)" ]; then
    chmod 0700 -- "$BLOBS" || exit 4
    find "$BLOBS" -xdev -type d -perm /077 -exec chmod 0700 -- {} + 2>/dev/null || true
  fi
else
  mkdir -p -m 700 "$BLOBS" || exit 4
fi
chmod 0700 -- "$BLOBS" || exit 4
TMP=$(mktemp -d "$BLOBS/.put.XXXXXX") || exit 4
trap 'rm -rf -- "$TMP"' EXIT
tar --no-same-owner -xf - -C "$TMP" || exit 4
FILES=()
MANY=; declare -A BY_PFX=() 2>/dev/null && MANY=1
for F in "$TMP"/*; do
  [ -e "$F" ] || [ -L "$F" ] || continue
  NAME=${F##*/}
  if [ "${#NAME}" -ne 64 ]; then echo "REFUSED $NAME is not a blob" >&2; exit 4; fi
  case "$NAME" in *[!0-9a-f]*) echo "REFUSED $NAME is not a blob" >&2; exit 4;; esac
  [ -f "$F" ] && [ ! -L "$F" ] || { echo "REFUSED $NAME is not a regular file" >&2; exit 4; }
  FILES+=("$F")
  [ -z "$MANY" ] || BY_PFX["${NAME:0:2}"]+="$NAME "
done
if [ "${#FILES[@]}" -gt 0 ]; then
  printf '%s\0' "${FILES[@]}" | xargs -0 sha256sum -- > "$TMP/.sums" || exit 4
  COUNT=0
  while IFS= read -r LINE; do
    GOT=${LINE%% *}
    GOT=${GOT#\\}
    NAME=${LINE##*/}
    if [ "$GOT" != "$NAME" ]; then
      echo "REFUSED the bytes sent as $NAME are not that sha256" >&2
      exit 4
    fi
    COUNT=$((COUNT + 1))
  done < "$TMP/.sums"
  [ "$COUNT" -eq "${#FILES[@]}" ] || exit 4
  printf '%s\0' "${FILES[@]}" | xargs -0 chmod 0444 -- || exit 4
  if [ -n "$MANY" ]; then
  SUBS=()
  for PFX in "${!BY_PFX[@]}"; do SUBS+=("$BLOBS/$PFX"); done
  mkdir -p -m 700 -- "${SUBS[@]}" && chmod 0700 -- "${SUBS[@]}" || exit 4
  for PFX in "${!BY_PFX[@]}"; do
    GROUP=()
    for N in ${BY_PFX[$PFX]}; do GROUP+=("$TMP/$N"); done
    if [ "${#GROUP[@]}" -le 256 ]; then
      mv -f -t "$BLOBS/$PFX" -- "${GROUP[@]}" || exit 4
    else
      printf '%s\0' "${GROUP[@]}" | xargs -0 mv -f -t "$BLOBS/$PFX" -- || exit 4
    fi
  done
  else
    for F in "${FILES[@]}"; do
      N=${F##*/}
      mkdir -p -m 700 -- "$BLOBS/${N:0:2}" && chmod 0700 -- "$BLOBS/${N:0:2}" && mv -f -- "$F" "$BLOBS/${N:0:2}/$N" || exit 4
    done
  fi
fi
printf 'PUT\n'
"#;

const INPUT_MATERIALIZE_SH: &str = r#"
umask 077
ATT="$1"
BLOBS="$R/hot/blobs"
DEST="$R/hot/jobs/$ATT/input"
DATA="$DEST/data"
if [ -d "$DEST" ]; then
  find "$DEST" -type d -exec chmod u+rwx -- {} + 2>/dev/null || true
  rm -rf -- "$DEST" || exit 4
fi
mkdir -p -m 700 "$R/hot/jobs" "$R/hot/jobs/$ATT" "$DEST" && chmod 0700 -- "$R/hot/jobs" "$R/hot/jobs/$ATT" "$DEST" || exit 4
umask 022
mkdir -p -m 755 "$DATA" && chmod 0755 -- "$DATA" || exit 4
DIRS=()
DMODES=()
LP=()
LT=()
FP=()
FEX=()
FSHA=()
FSZ=()
MANY=; declare -A NEED_DIRS=() 2>/dev/null && MANY=1
if [ -n "$MANY" ]; then need() { NEED_DIRS["$1"]=1; }; else NEED=(); need() { NEED+=("$1"); }; fi
while IFS= read -r -d '' KIND; do
  case "$KIND" in
    T) break;; # the records end here; the tar of links follows
    D)
      IFS= read -r -d '' P || exit 4
      IFS= read -r -d '' M || exit 4
      need "$DATA/$P"
      DIRS+=("$DATA/$P")
      DMODES+=("$M")
      ;;
    L)
      IFS= read -r -d '' P || exit 4
      IFS= read -r -d '' T || exit 4
      case "$P" in */*) need "$DATA/${P%/*}";; esac
      LP+=("$P")
      LT+=("$T")
      ;;
    F)
      IFS= read -r -d '' P || exit 4
      IFS= read -r -d '' EX || exit 4
      IFS= read -r -d '' SHA || exit 4
      IFS= read -r -d '' SZ || exit 4
      case "$P" in */*) need "$DATA/${P%/*}";; esac
      FP+=("$P")
      FEX+=("$EX")
      FSHA+=("$SHA")
      FSZ+=("$SZ")
      ;;
    M)
      IFS= read -r -d '' MJSON || exit 4
      printf '%s\n' "$MJSON" > "$DEST/manifest.json" || exit 4
      chmod 0600 -- "$DEST/manifest.json" || true
      ;;
    *)
      echo "unknown input record kind: $KIND" >&2
      exit 4
      ;;
  esac
done
if [ -n "$MANY" ]; then NEED=("${!NEED_DIRS[@]}"); fi
if [ "${#NEED[@]}" -gt 0 ]; then
  printf '%s\0' "${NEED[@]}" | xargs -0 mkdir -p -- || exit 4
fi
if [ "${#FP[@]}" -gt 0 ] && [ -z "$MANY" ]; then
  # One file at a time, to the same places.
  FSRC=()
  FMODE=()
  for ((i = 0; i < ${#FP[@]}; i++)); do
    SHA=${FSHA[$i]}
    B="$BLOBS/${SHA:0:2}/$SHA"
    [ -f "$B" ] && [ ! -L "$B" ] || { echo "missing blob $SHA" >&2; exit 4; }
    ACTUAL=$(($(wc -c <"$B")))
    [ "$ACTUAL" = "${FSZ[$i]}" ] || { echo "blob $SHA size mismatch: $ACTUAL != ${FSZ[$i]}" >&2; exit 4; }
    MODE=0444
    if [ "${FEX[$i]}" = 1 ]; then
      [ -f "$B.x" ] || { cp -- "$B" "$B.x" && chmod 0555 -- "$B.x"; } || exit 4
      B="$B.x"; MODE=0555
    fi
    chmod "$MODE" -- "$B" 2>/dev/null || true
    FSRC+=("$B")
    FMODE+=("$MODE")
  done
elif [ "${#FP[@]}" -gt 0 ]; then
  declare -A UNIQ_B=()
  UNIQ_B_LIST=()
  for ((i = 0; i < ${#FP[@]}; i++)); do
    SHA=${FSHA[$i]}
    if [ -z "${UNIQ_B[$SHA]+x}" ]; then
      B="$BLOBS/${SHA:0:2}/$SHA"
      [ -f "$B" ] && [ ! -L "$B" ] || { echo "missing blob $SHA" >&2; exit 4; }
      UNIQ_B["$SHA"]=$B
      UNIQ_B_LIST+=("$B")
    fi
    [ "${FEX[$i]}" != 1 ] || UNIQ_B_LIST+=("$BLOBS/${SHA:0:2}/$SHA.x")
  done
  declare -A BLOB_SZ=()
  while IFS= read -r LINE; do
    BLOB_SZ["${LINE##*/}"]=${LINE%% *}
  done < <(printf '%s\0' "${UNIQ_B_LIST[@]}" | xargs -0 stat -c '%s %n' -- 2>/dev/null)
  declare -A TOUCH_R=()
  declare -A TOUCH_X=()
  declare -A BX_OK=()
  FSRC=()
  FMODE=()
  for ((i = 0; i < ${#FP[@]}; i++)); do
    SHA=${FSHA[$i]}
    SZ=${FSZ[$i]}
    B=${UNIQ_B[$SHA]}
    ACTUAL=${BLOB_SZ[$SHA]:-}
    [ "$ACTUAL" = "$SZ" ] || { echo "blob $SHA size mismatch: $ACTUAL != $SZ" >&2; exit 4; }
    if [ "${FEX[$i]}" = 1 ]; then
      BX="$B.x"
      if [ -z "${BX_OK[$SHA]+x}" ]; then
        if [ ! -f "$BX" ] || [ -L "$BX" ] || [ "${BLOB_SZ[$SHA.x]:-}" != "$SZ" ]; then
          TMPX=$(mktemp "$BLOBS/${SHA:0:2}/.x.XXXXXX") || exit 4
          cp -- "$B" "$TMPX" && chmod 0555 -- "$TMPX" && mv -f -- "$TMPX" "$BX" || { rm -f -- "$TMPX"; exit 4; }
        fi
        BX_OK["$SHA"]=1
      fi
      SRC="$BX"; MODE=0555; TOUCH_X["$SRC"]=1
    else
      SRC="$B"; MODE=0444; TOUCH_R["$SRC"]=1
    fi
    FSRC+=("$SRC")
    FMODE+=("$MODE")
  done
  if [ "${#TOUCH_R[@]}" -gt 0 ]; then
    printf '%s\0' "${!TOUCH_R[@]}" | xargs -0 chmod 0444 -- 2>/dev/null || true
    printf '%s\0' "${!TOUCH_R[@]}" | xargs -0 touch -c -- 2>/dev/null || true
  fi
  if [ "${#TOUCH_X[@]}" -gt 0 ]; then
    printf '%s\0' "${!TOUCH_X[@]}" | xargs -0 chmod 0555 -- 2>/dev/null || true
    printf '%s\0' "${!TOUCH_X[@]}" | xargs -0 touch -c -- 2>/dev/null || true
  fi
fi
# One tar makes every link; the loops below only do what it could not (blobs on another filesystem: a copy).
{ tar -P -m --no-same-owner -xf - -C "$DATA" 2>/dev/null; cat >/dev/null; } || true
for ((i = 0; i < ${#LP[@]}; i++)); do
  [ -L "$DATA/${LP[$i]}" ] || ln -s -- "${LT[$i]}" "$DATA/${LP[$i]}" || exit 4
done
for ((i = 0; i < ${#FP[@]}; i++)); do
  P=${FP[$i]}
  SRC=${FSRC[$i]}
  MODE=${FMODE[$i]}
  [ -f "$DATA/$P" ] || ln -- "$SRC" "$DATA/$P" 2>/dev/null || { cp -- "$SRC" "$DATA/$P" && chmod "$MODE" -- "$DATA/$P"; } || exit 4
done
# Last entry first, so no directory closes before those under it; one chmod per run of equal modes.
I=${#DIRS[@]}
while [ "$I" -gt 0 ]; do
  MODE=${DMODES[$((I - 1))]}
  RUN=()
  while [ "$I" -gt 0 ] && [ "${DMODES[$((I - 1))]}" = "$MODE" ]; do
    I=$((I - 1))
    RUN+=("${DIRS[$I]}")
  done
  printf '%s\0' "${RUN[@]}" | xargs -0 chmod "$MODE" -- || exit 4
done
printf 'OK %s\n' "$DATA"
"#;

const HAS_TAR_INPUT_SH: &str = r#"
T="$R/hot/input/$1.tar"
if [ -f "$T" ] && [ ! -L "$T" ]; then
  GOT=$(sha256sum -- "$T" 2>/dev/null | awk '{print $1}')
  if [ "$GOT" = "$1" ]; then
    chmod 0700 -- "$R/hot/input" 2>/dev/null || true
    chmod go-rwx -- "$T" 2>/dev/null || true
    touch -c -- "$T" 2>/dev/null || true
    printf 'HELD\n'
  fi
fi
exit 0
"#;

const PUT_TAR_INPUT_SH: &str = r#"
umask 077
DIG="$1"
I="$R/hot/input"
if [ -d "$I" ] && [ ! -L "$I" ]; then
  if [ -n "$(find "$I" -maxdepth 0 -perm /077 2>/dev/null)" ]; then
    chmod 0700 -- "$I" || exit 4
    find "$I" -xdev -type f -perm /077 -exec chmod go-rwx -- {} + 2>/dev/null || true
  fi
else
  mkdir -p -m 700 "$I" || exit 4
fi
chmod 0700 -- "$I" || exit 4
TMP=$(mktemp "$I/.put.XXXXXX") || exit 4
trap 'rm -f -- "$TMP"' EXIT
cat > "$TMP" || exit 4
GOT=$(sha256sum -- "$TMP" | awk '{print $1}')
if [ "$GOT" != "$DIG" ]; then
  echo "REFUSED tar bytes are not sha256 $DIG" >&2
  exit 4
fi
chmod 0400 -- "$TMP" || exit 4
mv -f -- "$TMP" "$I/$DIG.tar" || exit 4
printf 'PUT\n'
"#;

const EXTRACT_TAR_INPUT_SH: &str = r#"
umask 077
ATT="$1"; DIG="$2"
TAR="$R/hot/input/$DIG.tar"
[ -f "$TAR" ] && [ ! -L "$TAR" ] || { echo "missing input tar $DIG" >&2; exit 4; }
GOT=$(sha256sum -- "$TAR" | awk '{print $1}')
[ "$GOT" = "$DIG" ] || { echo "input tar $DIG digest mismatch" >&2; exit 4; }
DEST="$R/hot/jobs/$ATT/input"
DATA="$DEST/data"
if [ -d "$DEST" ]; then
  find "$DEST" -type d -exec chmod u+rwx -- {} + 2>/dev/null || true
  rm -rf -- "$DEST" || exit 4
fi
mkdir -p -m 700 "$R/hot/jobs" "$R/hot/jobs/$ATT" "$DEST" && chmod 0700 -- "$R/hot/jobs" "$R/hot/jobs/$ATT" "$DEST" || exit 4
umask 022
mkdir -p -m 755 "$DATA" && chmod 0755 -- "$DATA" || exit 4
tar --no-same-owner -xf "$TAR" -C "$DATA" || exit 4
find "$DATA" -type d -exec chmod u+rwx,go+rx,go-w -- {} + || exit 4
find "$DATA" -type f -exec chmod a+rX,go-w -- {} + || exit 4
cat > "$DEST/manifest.json" || exit 4
chmod 0600 -- "$DEST/manifest.json" || true
printf 'OK %s\n' "$DATA"
"#;

/// Unlink one ended input's kept blobs (and `.x` executable copies) and legacy tars from a node's hot store.
/// Never follows symlinks and never touches running jobs' hard-linked materialized inputs under `$R/hot/jobs`.
pub(crate) const DROP_INPUT_SH: &str = r#"
BLOBS="$R/hot/blobs"
IN="$R/hot/input"
BN=0
TN=0
while IFS= read -r -d '' KIND && IFS= read -r -d '' SHA; do
  [ "${#SHA}" -eq 64 ] || { echo "REFUSED invalid sha256" >&2; exit 4; }
  case "$SHA" in *[!0-9a-f]*) echo "REFUSED invalid sha256" >&2; exit 4;; esac
  case "$KIND" in
    B)
      for P in "$BLOBS/${SHA:0:2}/$SHA" "$BLOBS/${SHA:0:2}/$SHA.x"; do
        if [ -f "$P" ] && [ ! -L "$P" ]; then
          rm -f -- "$P" && BN=$((BN + 1)) || exit 4
        fi
      done
      ;;
    T)
      P="$IN/$SHA.tar"
      if [ -f "$P" ] && [ ! -L "$P" ]; then
        rm -f -- "$P" && TN=$((TN + 1)) || exit 4
      fi
      ;;
    *) echo "REFUSED unknown drop record $KIND" >&2; exit 4;;
  esac
done
printf 'DROPPED %d %d\n' "$BN" "$TN"
"#;

/// Removes the room shipped for an attempt when its launch ends before its run is spawned, whichever way it ends.
struct UnstartedRoom<'a> { runner: &'a NodeRunnerExecutor, host: &'a str, node_root: &'a str, attempt_id: &'a str, armed: bool }

impl Drop for UnstartedRoom<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.runner.ssh_quick(self.host, self.node_root, &format!("{ROOM_RM_SH}{DROP_UNSTARTED_ROOM_SH}"), &[self.attempt_id], self.runner.cfg.ssh_timeout);
        }
    }
}

struct StagedCandidates {
    proj: String,
    dig: String,
    proj_dir: PathBuf,
    manifest: PathBuf,
    tar: PathBuf,
}

enum InputEntryKind {
    File { sha256: String, size: u64 },
    Dir,
    Link { target: String },
}

struct InputManifestEntry { path: String, kind: InputEntryKind, mode: u32 }

enum StagedInput {
    Manifest { digest: String, entries: Vec<InputManifestEntry>, blobs: BTreeMap<String, (PathBuf, u64)> },
    LegacyTar { digest: String, tar_path: PathBuf, entries: Vec<String> },
}

struct HashingReader<R> { inner: R, hasher: Sha256Running }

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 { self.hasher.update(&buf[..n]); }
        Ok(n)
    }
}

fn pad_512(size: u64) -> u64 { (512 - (size % 512)) % 512 }

fn cstr_bytes(field: &[u8]) -> &[u8] { &field[..field.iter().position(|&b| b == 0).unwrap_or(field.len())] }

fn stream_verified_file(mut f: File, dst: &mut impl Write, expected_sha: &str, expected_size: Option<u64>, kind: &str) -> Result<(), FabError> {
    let (mut hasher, mut buf, mut written) = (Sha256Running::new(), [0u8; 65_536], 0u64);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 { break; }
        hasher.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
        written = written.saturating_add(n as u64);
    }
    if let Some(expected) = expected_size {
        if written != expected {
            return Err(FabError::bad_request(format!("input {kind} '{expected_sha}' changed size during ship: expected {expected}, read {written}")));
        }
    }
    let got = hasher.hexdigest();
    if got != expected_sha {
        return Err(FabError::bad_request(format!("input {kind} sha256 mismatch: expected {expected_sha}, computed {got}")));
    }
    Ok(())
}

/// Whether the node failed to lay out an attempt's input (every phase of input_ssh_error is named input-*): its command never ran.
pub(crate) fn input_not_laid_out(err: &FabError) -> bool {
    err.code == ErrorCode::Internal && err.message.starts_with("input-")
}

fn input_ssh_error(host: &str, phase: &str, out: &SshOutput) -> FabError {
    let detail = if !out.stderr.is_empty() { out.stderr.as_str() } else { out.stdout.trim() };
    let msg = format!("{phase} on {host} failed (rc={}): {detail}", out.rc);
    FabError::new(if out.rc == 255 { ErrorCode::Unavailable } else { ErrorCode::Internal }, msg)
}

fn validate_sha256_hex(digest: &str) -> Result<&str, FabError> {
    if !fleetd_infra::crypto::is_lower_hex(digest, 64) {
        return Err(FabError::bad_request(format!("invalid sha256 digest '{digest}'")));
    }
    Ok(digest)
}

fn validate_input_rel_path(path: &str) -> Result<(), FabError> {
    let words: Vec<&str> = path.split('/').collect();
    if path.is_empty()
        || path.len() > INPUT_PATH_MAX
        || path.contains('\0')
        || path.starts_with('/')
        || words.iter().any(|w| w.is_empty() || *w == "." || *w == "..")
        || words[0] == ".git"
    {
        return Err(FabError::bad_request(format!("{path:?} is not a plain path under the DATA")));
    }
    Ok(())
}

fn existing_regular_file(path: &Path) -> Result<bool, FabError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(FabError::bad_request(format!("refusing symlinked input store path '{}'", path.display()))),
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(FabError::bad_request(format!("input store path '{}' is not a regular file", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn open_verified_regular(path: &Path) -> Result<File, FabError> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let file = open_no_follow(path, &mut opts, true)?;
    if !file.metadata()?.is_file() {
        return Err(FabError::bad_request(format!("input path '{}' is not a regular file", path.display())));
    }
    Ok(file)
}

fn parse_manifest_entries(raw: &[u8]) -> Result<Vec<InputManifestEntry>, FabError> {
    let doc: Value = serde_json::from_slice(raw)?;
    if doc.get("format").and_then(Value::as_str) != Some(INPUT_MANIFEST_FORMAT) {
        return Err(FabError::bad_request(format!("the manifest is not {INPUT_MANIFEST_FORMAT}")));
    }
    let rows = doc.get("entries").and_then(Value::as_array)
        .ok_or_else(|| FabError::bad_request("the manifest carries no entries"))?;
    let mut entries = Vec::with_capacity(rows.len());
    for entry in rows {
        let Some(row) = entry.as_array().filter(|r| r.len() == 5) else {
            return Err(FabError::bad_request("a manifest entry is not [path, kind, mode, value, size]"));
        };
        let path = row[0].as_str().ok_or_else(|| FabError::bad_request("a manifest entry path must be a string"))?;
        validate_input_rel_path(path)?;
        let kind_str = row[1].as_str().ok_or_else(|| FabError::bad_request(format!("{path} is not a file, directory or link")))?;
        let (Some(mode_u64), Some(size)) = (row[2].as_u64().filter(|&m| m <= 0o7777), row[4].as_u64()) else {
            return Err(FabError::bad_request(format!("{path} has no whole mode and size")));
        };
        let kind = match kind_str {
            "file" => {
                let sha = row[3].as_str().ok_or_else(|| FabError::bad_request(format!("{path} names no sha256")))?;
                validate_sha256_hex(sha)?;
                InputEntryKind::File { sha256: sha.to_owned(), size }
            }
            "dir" => {
                if !row[3].is_null() || size != 0 { return Err(FabError::bad_request(format!("{path} is not a valid directory entry"))); }
                InputEntryKind::Dir
            }
            "link" => {
                let target = row[3].as_str().ok_or_else(|| FabError::bad_request(format!("{path} is a link with no target")))?;
                if size != 0 { return Err(FabError::bad_request(format!("{path} is a link with non-zero size"))); }
                InputEntryKind::Link { target: target.to_owned() }
            }
            _ => return Err(FabError::bad_request(format!("{path} is not a file, directory or link"))),
        };
        entries.push(InputManifestEntry { path: path.to_owned(), kind, mode: mode_u64 as u32 });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    validate_input_links(entries.iter().map(|e| match &e.kind {
        InputEntryKind::File { .. } => (e.path.as_str(), "file", None),
        InputEntryKind::Dir => (e.path.as_str(), "dir", None),
        InputEntryKind::Link { target } => (e.path.as_str(), "link", Some(target.as_str())),
    }))?;
    Ok(entries)
}

fn encode_materialize_records(digest: &str, entries: &[InputManifestEntry]) -> Vec<u8> {
    let (mut out, mut tar, mut names) = (Vec::new(), Vec::new(), Vec::with_capacity(entries.len()));
    for entry in entries {
        names.push(entry.path.as_str());
        match &entry.kind {
            InputEntryKind::Dir => {
                let mode = format!("{:04o}", (entry.mode & 0o777) | 0o700);
                push_nul(&mut out, &[b"D", entry.path.as_bytes(), mode.as_bytes()]);
            }
            InputEntryKind::Link { target } => {
                push_nul(&mut out, &[b"L", entry.path.as_bytes(), target.as_bytes()]);
                push_tar_header(&mut tar, b'2', entry.path.as_bytes(), target.as_bytes(), 0);
            }
            InputEntryKind::File { sha256, size } => {
                let exec = if (entry.mode & 0o111) != 0 { b"1" } else { b"0" };
                let sz = size.to_string();
                push_nul(&mut out, &[b"F", entry.path.as_bytes(), exec, sha256.as_bytes(), sz.as_bytes()]);
                // From hot/jobs/ATTEMPT/input/data to hot/blobs.
                let blob = format!("../../../../blobs/{}/{sha256}{}", &sha256[..2], if exec == b"1" { ".x" } else { "" });
                push_tar_header(&mut tar, b'1', entry.path.as_bytes(), blob.as_bytes(), 0);
            }
        }
    }
    let manifest_json = json!({ "format": INPUT_MANIFEST_FORMAT, "sha256": digest, "entries": names }).to_string();
    push_nul(&mut out, &[b"M", manifest_json.as_bytes()]);
    push_nul(&mut out, &[b"T"]);
    out.append(&mut tar);
    out.extend_from_slice(&[0u8; 1024]);
    out
}

/// One tar member's header: `kind` 0 a file of `size` bytes (its bytes follow), 1 a hard link and 2 a symlink to `link`.
/// A name or link past the header's 100 bytes goes ahead of it whole, as GNU tar's own long-name member.
fn push_tar_header(out: &mut Vec<u8>, kind: u8, name: &[u8], link: &[u8], size: u64) {
    let mut hdr = [0u8; 512];
    for (long, at, text) in [(b'K', 157, link), (b'L', 0, name)] {
        if text.len() > 100 {
            let len = text.len() as u64 + 1;
            push_tar_header(out, long, b"././@LongLink", b"", len);
            out.extend_from_slice(text);
            out.resize(out.len() + 1 + pad_512(len) as usize, 0);
        }
        let head = &text[..text.len().min(100)];
        hdr[at..at + head.len()].copy_from_slice(head);
    }
    hdr[100..108].copy_from_slice(b"0000444\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    if size < (1u64 << 33) {
        hdr[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    } else {
        hdr[124] = 0x80;
        hdr[128..136].copy_from_slice(&size.to_be_bytes());
    }
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = kind;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&hdr);
}

fn parse_tar_octal(field: &[u8]) -> Result<u64, FabError> {
    if field.first().is_some_and(|&b| (b & 0x80) != 0) {
        if (field[0] & 0x40) != 0 {
            return Err(FabError::bad_request("negative tar header size"));
        }
        let mut val = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(b)))
                .ok_or_else(|| FabError::bad_request("tar header size overflow"))?;
        }
        return Ok(val);
    }
    let text = std::str::from_utf8(cstr_bytes(field))
        .map_err(|_| FabError::bad_request("non-utf8 tar numeric header"))?.trim();
    if text.is_empty() { return Ok(0); }
    u64::from_str_radix(text, 8).map_err(|_| FabError::bad_request(format!("invalid tar octal field '{text}'")))
}

fn parse_tar_str(field: &[u8]) -> Result<String, FabError> {
    std::str::from_utf8(cstr_bytes(field)).map(str::to_owned)
        .map_err(|_| FabError::bad_request("non-utf8 tar header string"))
}

fn verify_tar_checksum(hdr: &[u8; 512]) -> Result<(), FabError> {
    let expected = parse_tar_octal(&hdr[148..156])?;
    let (mut unsigned_sum, mut signed_sum) = (0u64, 0i64);
    for (idx, &b) in hdr.iter().enumerate() {
        let byte = if (148..156).contains(&idx) { b' ' } else { b };
        unsigned_sum += u64::from(byte);
        signed_sum += i64::from(byte as i8);
    }
    if expected == unsigned_sum || (signed_sum >= 0 && expected == signed_sum as u64) { Ok(()) }
    else { Err(FabError::bad_request("corrupt tar header checksum")) }
}

fn parse_pax_records(data: &[u8]) -> Result<BTreeMap<String, String>, FabError> {
    let (mut out, mut pos) = (BTreeMap::new(), 0usize);
    while pos < data.len() {
        let Some(sp_rel) = data[pos..].iter().position(|&b| b == b' ') else {
            return Err(FabError::bad_request("malformed PAX header record"));
        };
        let len_bytes = &data[pos..pos + sp_rel];
        if len_bytes.is_empty() || !len_bytes.iter().all(u8::is_ascii_digit) {
            return Err(FabError::bad_request("invalid PAX record length"));
        }
        let len_str = std::str::from_utf8(len_bytes)
            .map_err(|_| FabError::bad_request("non-utf8 PAX record length"))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| FabError::bad_request("invalid PAX record length"))?;
        let Some(end) = pos.checked_add(rec_len) else {
            return Err(FabError::bad_request("truncated PAX header record"));
        };
        if rec_len < sp_rel + 2 || end > data.len() {
            return Err(FabError::bad_request("truncated PAX header record"));
        }
        let body = data[pos + sp_rel + 1..end]
            .strip_suffix(b"\n")
            .ok_or_else(|| FabError::bad_request("unterminated PAX header record"))?;
        let eq = body
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| FabError::bad_request("malformed PAX header record"))?;
        let k = std::str::from_utf8(&body[..eq])
            .map_err(|_| FabError::bad_request("non-utf8 PAX record key"))?;
        let v = std::str::from_utf8(&body[eq + 1..])
            .map_err(|_| FabError::bad_request("non-utf8 PAX record value"))?;
        out.insert(k.to_owned(), v.to_owned());
        pos = end;
    }
    Ok(out)
}

fn read_tar_block<R: Read>(r: &mut R) -> Result<Option<[u8; 512]>, FabError> {
    let (mut buf, mut got) = ([0u8; 512], 0usize);
    while got < 512 {
        let n = r.read(&mut buf[got..])?;
        if n == 0 {
            return if got == 0 { Ok(None) } else { Err(FabError::bad_request("truncated tar archive")) };
        }
        got += n;
    }
    Ok(Some(buf))
}

fn skip_exact<R: Read>(r: &mut R, remaining: u64) -> Result<(), FabError> {
    if io::copy(&mut io::Read::take(r, remaining), &mut io::sink())? < remaining {
        return Err(FabError::bad_request("truncated tar entry payload"));
    }
    Ok(())
}

fn read_exact_vec<R: Read>(r: &mut R, len: usize) -> Result<Vec<u8>, FabError> {
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).map_err(|_| FabError::bad_request("truncated tar metadata payload"))?;
    Ok(buf)
}

fn validate_tar_and_digest(path: &Path, expected_digest: &str) -> Result<Vec<String>, FabError> {
    let mut reader = HashingReader { inner: open_verified_regular(path)?, hasher: Sha256Running::new() };
    let (mut global_pax, mut next_pax) = (BTreeMap::new(), None::<BTreeMap<String, String>>);
    let (mut gnu_long_name, mut gnu_long_link) = (None::<String>, None::<String>);
    let (mut entries, mut saw_block) = (Vec::<(String, &'static str, Option<String>)>::new(), false);

    while let Some(hdr) = read_tar_block(&mut reader)? {
        saw_block = true;
        if hdr.iter().all(|&b| b == 0) {
            io::copy(&mut reader, &mut io::sink())?;
            break;
        }
        verify_tar_checksum(&hdr)?;
        let typeflag = hdr[156];
        let mut size = parse_tar_octal(&hdr[124..136])?;
        if matches!(typeflag, b'x' | b'g' | b'L' | b'K') {
            if size > INPUT_TAR_META_CAP { return Err(FabError::bad_request("tar extended header exceeds cap")); }
            let payload = read_exact_vec(&mut reader, size as usize)?;
            skip_exact(&mut reader, pad_512(size))?;
            match typeflag {
                b'x' => next_pax.get_or_insert_default().extend(parse_pax_records(&payload)?),
                b'g' => global_pax.extend(parse_pax_records(&payload)?),
                b'L' | b'K' => {
                    let label = if typeflag == b'L' { "name" } else { "link" };
                    let text = std::str::from_utf8(payload.strip_suffix(b"\0").unwrap_or(&payload))
                        .map_err(|_| FabError::bad_request(format!("non-utf8 GNU long {label}")))?.to_owned();
                    if typeflag == b'L' { gnu_long_name = Some(text); } else { gnu_long_link = Some(text); }
                }
                _ => {}
            }
            continue;
        }
        let mut pax = global_pax.clone();
        if let Some(p) = next_pax.take() { pax.extend(p); }
        if let Some(sz_str) = pax.get("size") {
            size = sz_str.parse::<u64>().map_err(|_| FabError::bad_request("invalid PAX size override"))?;
        }
        let raw_name = match (pax.remove("path"), gnu_long_name.take()) {
            (Some(p), Some(g)) if p != g => {
                return Err(FabError::bad_request("conflicting PAX path and GNU long name headers"));
            }
            (Some(p), _) => p,
            (None, Some(g)) => g,
            (None, None) => {
                let (base, prefix) = (parse_tar_str(&hdr[..100])?, parse_tar_str(&hdr[345..500])?);
                if prefix.is_empty() { base } else { format!("{prefix}/{base}") }
            }
        };
        let raw_link = match (pax.remove("linkpath"), gnu_long_link.take()) {
            (Some(p), Some(g)) if p != g => {
                return Err(FabError::bad_request("conflicting PAX linkpath and GNU long link headers"));
            }
            (Some(p), _) => p,
            (None, Some(g)) => g,
            (None, None) => parse_tar_str(&hdr[157..257])?,
        };
        let skip = size
            .checked_add(pad_512(size))
            .ok_or_else(|| FabError::bad_request("tar entry size overflow"))?;
        skip_exact(&mut reader, skip)?;
        if raw_name.starts_with('/') {
            return Err(FabError::bad_request(format!("{raw_name:?} is not a plain path under the DATA")));
        }
        let mut norm = raw_name.as_str();
        while let Some(rest) = norm.strip_prefix("./") { norm = rest; }
        if typeflag == b'5' {
            norm = norm.trim_end_matches('/');
            if norm.is_empty() || norm == "." { continue; }
        }
        validate_input_rel_path(norm)?;
        match typeflag {
            b'0' | 0 => entries.push((norm.to_owned(), "file", None)),
            b'5' => entries.push((norm.to_owned(), "dir", None)),
            b'2' => entries.push((norm.to_owned(), "link", Some(raw_link))),
            other => return Err(FabError::bad_request(format!("unsupported tar entry type '{}' for '{norm}'", other as char))),
        }
    }
    if !saw_block { return Err(FabError::bad_request("empty tar archive")); }
    let actual = reader.hasher.hexdigest();
    if actual != expected_digest {
        return Err(FabError::bad_request(format!("input tar sha256 mismatch: expected {expected_digest}, computed {actual}")));
    }
    validate_input_links(entries.iter().map(|(p, k, t)| (p.as_str(), *k, t.as_deref())))?;
    let mut names: Vec<String> = entries.into_iter().map(|(p, _, _)| p).collect();
    names.sort();
    Ok(names)
}

/// What a ship script that answers one word or path may say; one whose answer grows with what it was asked adds that
/// length (`ship_manifest_input`). Its stderr is kept for the refusal's detail.
const SHIP_STDOUT_CAP: usize = 64 * 1024;
const SHIP_STDERR_CAP: usize = 64 * 1024;

/// What a child's pipe said, and why that is not all of it (None: it is).
struct Drained { kept: Vec<u8>, cut: Option<String> }

/// Read a child's pipe on a thread, keeping at most `cap` bytes and discarding the rest so the child never blocks.
fn drain_capped<R: Read + Send + 'static>(pipe: Option<R>, cap: usize) -> Option<thread::JoinHandle<Drained>> {
    let mut pipe = pipe?;
    Some(thread::spawn(move || {
        let (mut got, mut buf) = (Drained { kept: Vec::new(), cut: None }, [0u8; 8192]);
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let keep = n.min(cap - got.kept.len());
                    got.kept.extend_from_slice(&buf[..keep]);
                    if keep < n { got.cut = Some(format!("is past its {cap}-byte cap")); }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => { got.cut = Some(format!("did not read to its end: {e}")); break; }
            }
        }
        got
    }))
}

/// A drained pipe as text to show, cut or not. A reply that is acted on goes through `whole_reply`.
fn joined(h: Option<thread::JoinHandle<Drained>>) -> String {
    h.and_then(|h| h.join().ok()).map(|d| String::from_utf8_lossy(&d.kept).into_owned()).unwrap_or_default()
}

/// A node's reply to act on: all of it, or an error naming what cut it.
fn whole_reply(h: Option<thread::JoinHandle<Drained>>, host: &str) -> Result<String, FabError> {
    let why = match h.map(thread::JoinHandle::join) {
        Some(Ok(Drained { kept, cut: None })) => return Ok(String::from_utf8_lossy(&kept).into_owned()),
        Some(Ok(Drained { cut: Some(why), .. })) => why,
        Some(Err(_)) | None => "was not read".to_owned(),
    };
    Err(FabError::internal(format!("node {host}'s reply {why}")))
}

#[cfg(test)]
mod cold_mirror_tests {
    use super::remote_receive_pack_cmd;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
        Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@e", "-c", "commit.gpgsign=false"]).args(args).output().unwrap()
    }

    /// A mirror node gc moved to the cold tier is a link at its hot path; with the cold copy gone (the tier unmounted) the
    /// link dangles until the next gc pass drops it. A push in between makes the mirror again in the hot store instead of
    /// failing on the dangling path.
    #[test]
    fn a_push_into_a_dangling_mirror_link_makes_the_mirror_in_the_hot_store() {
        let dir = std::env::temp_dir().join(format!("rp-dangling-{}-{}", std::process::id(), crate::now_ms()));
        let (work, mirrors) = (dir.join("work"), dir.join("hot/mirrors"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&mirrors).unwrap();
        let m = mirrors.join("k.git");
        std::os::unix::fs::symlink(dir.join("gone/k.git"), &m).unwrap();
        assert!(git(&work, &["init", "-q"]).status.success());
        std::fs::write(work.join("f"), "x").unwrap();
        assert!(git(&work, &["add", "f"]).status.success() && git(&work, &["commit", "-qm", "one"]).status.success());
        let rp = format!("--receive-pack={}", remote_receive_pack_cmd(false));
        let out = git(&work, &["push", "-q", &rp, m.to_str().unwrap(), "HEAD:refs/heads/main"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let meta = std::fs::symlink_metadata(&m).unwrap();
        assert!(meta.is_dir(), "the mirror is a directory in the hot store again");
        assert!(git(&m, &["rev-parse", "refs/heads/main"]).status.success());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod whole_reply_tests {
    use super::*;

    #[test]
    fn a_reply_at_its_cap_is_whole_and_one_byte_past_it_is_an_error_text_only_readers_still_see() {
        let drain = |said: &'static [u8]| drain_capped(Some(said), 4);
        assert_eq!(whole_reply(drain(b"four"), "build-a").unwrap(), "four");
        assert_eq!(whole_reply(drain(b"fives"), "build-a").unwrap_err().message, "node build-a's reply is past its 4-byte cap");
        assert_eq!(joined(drain(b"fives")), "five");
    }
}

#[cfg(test)]
mod long_command_tests {
    use super::*;

    // danger: reached-people: node gc stopped on two nodes, its script and lists being more than one argument holds, and their disks filled.
    #[test]
    fn a_script_and_list_past_one_argument_run_with_their_args_stdin_and_exit() {
        let root = std::env::temp_dir().join(format!("fab-long-command-{}", std::process::id()));
        // As ssh and sshd do it: the remote command is one argument here and again to the far shell.
        let ssh = Dial { argv: ["sh", "-c", r#"exec sh -c "$1""#].map(String::from).to_vec(), lent: Vec::new(), contact: Arc::default() };
        let script = format!("{}printf '%s|' \"$0\" \"$#\" \"$1\" \"${{#2}}\" é; cat; echo said >&2; exit 7", ": a line of a long script\n".repeat(9000));
        let (first, list) = ("it's\ntwo lines", "x".repeat(200_000));
        let cmd = ssh_fed_cmd(&ssh, "node-a", root.to_str().unwrap(), &script, &[first, &list]).unwrap();
        let out = run_ssh_fed(cmd, "node-a", Some(b"payload"), Duration::from_secs(60), ErrorCode::Internal);
        let _ = fs::remove_dir_all(&root);
        let out = out.unwrap();
        assert_eq!((out.rc, out.stdout, out.stderr), (7, format!("fabd-exec|2|{first}|200000|é|payload"), "said".to_owned()));
        // A run is known alive by the attempt id in its argv: a long script's short args stay there.
        let script = format!("{}grep -z -Fx -- att_1 /proc/$$/cmdline | tr -d '\\0'", ": a line of a long script\n".repeat(9000));
        let cmd = ssh_fed_cmd(&ssh, "node-a", root.to_str().unwrap(), &script, &["att_1"]).unwrap();
        let out = run_ssh_fed(cmd, "node-a", None, Duration::from_secs(60), ErrorCode::Internal).unwrap();
        let _ = fs::remove_dir_all(&root);
        assert_eq!((out.rc, out.stdout.as_str()), (0, "att_1"));
    }
}

/// Stop a child that has not been reaped: its whole process group first (it leads one, configure_child_isolation),
/// then the child itself, then reap it.
fn stop_group(child: &mut Child) {
    let _ = fleetd_infra::isolation::kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

impl Executor for NodeRunnerExecutor {
    fn handoff_remote_attempts(&self) {
        // Stop only our isolated ssh client (also unblocks a stalled stdin write). EOF
        // starts node.lifeline_adopt_grace_s. Never issue remote_cancel on this path.
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let start = Instant::now();
        let first = !self.handing_off.swap(true, Ordering::SeqCst);
        active.retain(|_, session| {
            // A real exit or explicit cancellation still belongs to the worker.
            if session.cancelled || matches!(session.child.try_wait(), Ok(Some(_))) { return true; }
            stop_group(&mut session.child);
            false
        });
        self.session_wake.notify_all();
        drop(active);
        if let Some(masters) = self.masters.as_ref().filter(|_| first) { masters.drain(start); }
    }

    fn bind_wall_lookup(&self, lookup: WallLookup) { let _ = self.walls.set(lookup); }

    fn dials_any(&self) -> bool { !self.ssh.is_empty() || self.ssh.contact.any_lent() }

    fn sandbox_node_root(&self, host: &str) -> Option<String> { Some(self.node_root_for(host)) }

    fn handles_node(&self, node: &NodeRecord) -> bool {
        if !self.ssh.reaches(&node.host) { return false; }
        let Some(exec_id) = node.executor.as_deref() else { return false; };
        if matches!(exec_id, "local" | "local-process") || !self.executor_ids.contains(exec_id) { return false; }
        let node_root = node.extra.get("node_root").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| self.per_executor_roots.get(exec_id).cloned())
            .unwrap_or_else(|| self.cfg.node_root.clone());
        if let Ok(mut m) = self.node_meta.lock() { m.insert(node.host.clone(), (exec_id.to_owned(), node_root)); }
        if let Ok(mut m) = self.node_reserve.lock() { m.insert(node.host.clone(), (node.reserve(), node.memory_total_bytes)); }
        true
    }

    fn prepare(&self, req: &ExecutionRequest) -> Result<(), FabError> {
        if !self.ssh.reaches(&req.host) {
            return Err(FabError::new(ErrorCode::Unavailable, "node runner has no ssh command configured"));
        }
        if req.workdir.is_none() {
            if let Some(ref tip) = req.tip {
                let bare = req.source_bare_dir.as_ref().ok_or_else(|| {
                    FabError::not_found(format!("source bare repository missing for requested tip '{tip}'"))
                })?;
                if !bare.join("HEAD").exists() {
                    return Err(FabError::not_found(format!("source bare repository '{}' is absent for requested tip '{tip}'", bare.display())));
                }
            }
        }
        if let Some((ref project, ref digest)) = req.input {
            let c = staged_input_candidates(&self.inputs_dir, project, digest)?;
            let has_manifest = existing_regular_file(&c.manifest)?;
            let has_tar = existing_regular_file(&c.tar)?;
            if !has_manifest && !has_tar {
                return Err(FabError::not_found(format!("input '{}' not found in project '{}'", c.dig, c.proj)));
            }
        }
        Ok(())
    }

    // writes: fleet's own
    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
        if req.command.is_empty() { return Err(FabError::bad_request("job command cannot be empty")); }
        valid_ssh_host(&req.host)?;
        valid_remote_key(&req.attempt_id)?;
        valid_remote_key(&req.job_id)?;
        if !self.ssh.reaches(&req.host) {
            return Err(FabError::new(ErrorCode::Unavailable, "node runner has no ssh command configured"));
        }
        // Placement refused it already (crate::lent::refusal): nothing of another project is shipped to a lent machine.
        if let Some(row) = self.ssh.contact.lent(&req.host) {
            if !req.env.get("FAB_PROJECT_ID").is_some_and(|p| row.projects.contains(p)) {
                return Err(FabError::bad_request(format!("{} was joined for {} only: nothing was sent there", req.host, row.projects.join(", "))));
            }
        }
        let argv_frame = encode_remote_argv(&req.command, self.max_argv_bytes)?;
        let node_root = self.node_root_for(&req.host);
        let mut unstarted = UnstartedRoom { runner: self, host: &req.host, node_root: &node_root, attempt_id: &req.attempt_id, armed: false };
        if req.env.get(INTERNAL_SCRATCH_VOLUME_ENV).map(String::as_str) == Some(SCRATCH_VOLUME_OVERFLOW) {
            self.spill_room(req, &node_root).inspect_err(|e| {
                unstarted.armed = e.code != ErrorCode::Draining;
            })?;
            unstarted.armed = true;
        }
        // A ship the node failed or never answered may have made the room; one refused here (a bad tip) reached no node.
        // A drain does not wait on the node: this process is going.
        let remote_workdir = self.ship_tip_if_needed(req, &node_root).inspect_err(|e| match e.code {
            ErrorCode::Unavailable => unstarted.armed = true,
            ErrorCode::Draining => unstarted.armed = false,
            _ => {}
        })?;
        unstarted.armed |= req.tip.is_some() || req.input.is_some();
        let remote_input = match req.input {
            Some((ref project, ref digest)) => {
                let staged = resolve_staged_input(&self.inputs_dir, project, digest)?;
                let run = |script: &str, args: &[&str], cap: usize, writer: StdinWriter| self.ssh_stream_input(req, &node_root, script, args, cap, writer);
                ship_input(&run, req, staged)?.then(|| digest.clone())
            }
            None => None,
        };

        let job_dir = self.results_dir.join(&req.job_id);
        fs::create_dir_all(&job_dir)?;
        let log_path = job_dir.join(format!("{}.log", req.attempt_id));
        let log_file = File::create(&log_path)?;
        let err_file = log_file.try_clone()?;

        let isolated_home = req.env.get("FAB_HOME_PROFILE").map(String::as_str) != Some(OPEN_HOME_MARKER);
        let art_err_exit = req
            .env
            .get(INTERNAL_ARTIFACT_ERROR_EXIT_ENV)
            .and_then(|raw| raw.parse::<i32>().ok())
            .filter(|code| (1..=254).contains(code))
            .unwrap_or(self.artifact_error_exit);
        let tasks_max = req
            .env
            .get(INTERNAL_TASKS_MAX_ENV)
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|&n| n <= MAX_TASKS_MAX)
            .unwrap_or(self.tasks_max);
        let mut forward_env = req.env.clone();
        forward_env.remove(INTERNAL_ARTIFACT_ERROR_EXIT_ENV);
        forward_env.remove(INTERNAL_TASKS_MAX_ENV);
        forward_env.remove(INTERNAL_SCRATCH_VOLUME_ENV);
        forward_env.remove(INTERNAL_SCRATCH_ASK_GB_ENV);
        forward_env.remove(INTERNAL_FOLDER_MAX_ENV);
        forward_env.remove(INTERNAL_SPILL_TARGET_ENV);
        forward_env.remove(INTERNAL_BUILD_KIND_ENV);
        forward_env.remove(INTERNAL_OWN_CORES_ENV);
        forward_env.remove("FAB_KEY");
        if !isolated_home {
            forward_env.remove("FAB_HOME_PROFILE");
        }
        let mut stdin_frame = encode_remote_env(&forward_env)?;
        let cores_s = req.cores.max(1).to_string();
        let (wdir_s, insha_s) = (remote_workdir.as_deref().unwrap_or(""), remote_input.as_deref().unwrap_or(""));
        let rkey_s = repo_key_for_env(req);
        let iso_home_s = if isolated_home { "1" } else { "" };
        let sha_s = req.tip.as_deref().unwrap_or("");
        let mut props = vec![format!("CPUWeight={}", self.cpu_share.weight(req.cores, &req.cpu_claim))];
        props.extend(self.cpu_quota_percent(req.cores, &req.cpu_claim).map(|q| format!("CPUQuota={q}%")));
        props.extend(self.io_weight(&req.cpu_claim).map(|w| format!("IOWeight={w}")));
        props.extend(req.memory_props.iter().cloned());
        let props_s = props.join(",");
        let (iso_s, gate_s, resv_s) = self.gate_args(&req.host, req.cpu_claim.gate());
        let ct_s = format!("{} {}", self.slots.run_word(&req.host, &req.cargo_target, spill_target_word(req)), req.env.get(INTERNAL_BUILD_KIND_ENV).map_or("- -", String::as_str));
        if let Some(bad) = req.artifacts.iter().find(|s| s.contains('\n') || s.contains('\0')) {
            return Err(FabError::new(
                ErrorCode::Invalid,
                format!("an artifact is a literal relative path: {bad:?}; {}", crate::engine::ARTIFACT_LITERAL_WAY),
            ));
        }
        push_nul(&mut stdin_frame, &[req.artifacts.join("\n").as_bytes()]);
        stdin_frame.extend_from_slice(&argv_frame);
        let art_cap_s = self.max_artifact_bytes.to_string();
        let art_err_exit_s = art_err_exit.to_string();
        let door_max_s = DOOR_ASK_MAX_BYTES.to_string();
        let args: Vec<&str> = vec![
            &req.attempt_id, &req.job_id, &cores_s, &self.compute_slice, wdir_s, &props_s, &self.kill_grace_s,
            iso_s, gate_s, &resv_s, &ct_s, insha_s, &rkey_s, iso_home_s, sha_s, &self.test_shard_timeout_s,
            &art_cap_s, &self.adopt_grace_s, &self.log_stream_poll_ms, &self.resize_min_interval_s, &door_max_s, &art_err_exit_s,
        ];
        let browsers_dir = if valid_browsers_dir(&self.cfg.browsers_dir) { self.cfg.browsers_dir.as_str() } else { "" };
        let (reserve, ram) = self.node_reserve.lock().ok().and_then(|m| m.get(&req.host).copied()).unwrap_or_default();
        let reserve_ram = reserve.effective().1;
        let mem_share = (self.cfg.compute_memory_percent * 100.0) as u64;
        let own = self.own_cores.run_words(req.env.get(INTERNAL_OWN_CORES_ENV));
        let boxed = req.command.first().map(String::as_str) == Some("bash")
            && req.command.get(1).map(String::as_str) == Some("-c")
            && req.command.get(2).map(String::as_str) == Some(SANDBOX_SH)
            && req.command.get(3).map(String::as_str) == Some("fabd-sandbox");
        let boxed_s = if boxed { "1" } else { "" };
        let docker_s = if req.env.contains_key(DOCKER_LEAST_CPUS_ENV) { "1" } else { "" };  // the engine's word on a docker job
        let scratch_ask_gb = req.env.get(INTERNAL_SCRATCH_ASK_GB_ENV).map(String::as_str).unwrap_or("0");
        let folder_max = req.env.get(INTERNAL_FOLDER_MAX_ENV).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let run_script = format!("{own}_GH_LOCK={GATE_LOCK_CMD}\n_FOLDER_MAX={folder_max}\n_BOXED={boxed_s}\n_DOCKER={docker_s}\n_TASKS_MAX={tasks_max}\n_JOB_ENV_SH={}\n_BROWSERS_DIR={}\n_FAB_MIN_FREE_GB={}\n_FAB_SCRATCH_ASK_GB={}\n_MEM_SHARE={mem_share}\n_MEM_RESV={reserve_ram}\n_MEM_RAM={ram}\n_MJ_EVERY_MS={JOB_MEMORY_EVERY_MS}\n_MJ_MIN={JOB_MEMORY_MIN_SAMPLES}\n_CT_CLOSEST_S={}\n_CT_CLOSEST_PCT={}\n_CT_SETTLE_S={}\n{}{GATE_HOLD_SH}{MEM_HOLD_SH}{SLOT_SWEEP_SH}{LIFELINE_SH}{DOOR_SH}{EXIT_COST_SH}{LINK_SLOTS_SH}{JOB_MEM_SH}{OWN_CORES_SH}{ROOM_RM_SH}{SPARE_CHECKOUT_SH}{}{}{REMOTE_RUN_SH}", shell_quote(JOB_ENV_SH), shell_quote(browsers_dir),
            self.cfg.node_min_free_gb, scratch_ask_gb, SLOT_CLOSEST_S, SLOT_CLOSEST_MIN_PCT, SLOT_SETTLE_S, fab_read_sh!(), crate::cache_ram::run_sh(), crate::layers::run_sh().to_owned() + crate::pkg_base::run_sh());
        // Its comment lines, an eighth of it, stay here: past one argument's bound it goes over stdin (remote_exec_cmd).
        let run_script = run_script.split_inclusive('\n').filter(|l| !l.trim_start().starts_with("# ")).collect::<String>();
        let (mut cmd, mut lead) = ssh_fed_cmd(&self.ssh, &req.host, &node_root, &run_script, &args)?;
        // The lifeline + job pipe: env pairs, the artifact list and the command are written first, then stdin stays open
        // until the attempt ends.
        cmd.stdin(Stdio::piped()).stdout(Stdio::from(log_file)).stderr(Stdio::from(err_file));
        // Its own process group, so an overrun or a cancel stops ssh and anything it started (a ProxyCommand) together.
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;

        let lifeline = {
            let mut guard = self.lock_active()?;
            let cancelled_first = self.lock_launching()?.remove(&req.attempt_id).unwrap_or(false);
            if cancelled_first {
                return Ok(ExecutionOutput {
                    exit_code: -1, log_path: log_path.to_string_lossy().into_owned(),
                    cancelled: true, overrun: false, reserved_cpus: Vec::new(), cpu_s: None,
                });
            }
            if self.handing_off.load(Ordering::SeqCst) {
                unstarted.armed = false;
                return Err(FabError::draining("attempt.handoff", false));
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    return Err(FabError::new(ErrorCode::Unavailable, format!("ssh spawn failed for {}: {e}", req.host)));
                }
            };
            if let Some(pipe) = child.stdin.as_ref() {
                if let Err(e) = fleetd_infra::child::nonblocking_stdin(pipe) {
                    stop_group(&mut child);
                    return Err(e.into());
                }
            }
            unstarted.armed = false; // its run removes the room from here on
            self.node_answered(&req.host); // it took the run's source and room just now
            let stdin = child.stdin.take();
            guard.insert(req.attempt_id.clone(), RunningRemote {
                child, host: req.host.clone(), node_root: node_root.clone(),
                log_path: log_path.clone(), cancelled: false, cores: req.cores, claim: req.cpu_claim.clone(),
            });
            stdin
        };
        lead.extend_from_slice(&stdin_frame);
        let f = self.follow_session(req, &node_root, &log_path, lifeline, &lead, None)?;
        if !f.cancelled && !f.overrun && (f.exit_code == 255 || f.lost.is_some()) {
            // 255 is ssh's word for a lost connection and also a job's own exit, and a session can drop just as its run
            // ends: the node's record says which, and a run that goes on is taken over again.
            let how = f.lost.unwrap_or_else(|| "exit 255".to_owned());
            let out = self.take_over(req, &node_root, &log_path, Some(how), f.unsent, &mut || {})?;
            let _ = finish_audits_into_log(&job_dir, &log_path);
            return Ok(out);
        }
        let _ = finish_audits_into_log(&job_dir, &log_path);
        Ok(ExecutionOutput {
            exit_code: f.exit_code, log_path: log_path.to_string_lossy().into_owned(),
            cancelled: f.cancelled, overrun: f.overrun, reserved_cpus: Vec::new(), cpu_s: None,
        })
    }

    /// A restarted fabd's re-adoption of `req`'s attempt: `take_over`, whose session was the last process's.
    fn adopt_attempt(&self, req: &ExecutionRequest, confirmed: &mut dyn FnMut()) -> Result<ExecutionOutput, FabError> {
        valid_ssh_host(&req.host)?;
        valid_remote_key(&req.attempt_id)?;
        valid_remote_key(&req.job_id)?;
        let job_dir = self.results_dir.join(&req.job_id);
        fs::create_dir_all(&job_dir)?;
        self.take_over(req, &self.node_root_for(&req.host), &job_dir.join(format!("{}.log", req.attempt_id)), None, false, confirmed)
    }

    fn probe_persisted_attempt(&self, host: &str, key: &str, executor_hint: Option<&str>) -> Result<PersistedAttempt, FabError> {
        if matches!(executor_hint, Some("local" | "local-process")) { return Ok(PersistedAttempt::Unsupported); }
        let node_root = self.persisted_root(host, executor_hint);
        Ok(match self.node_attempt(host, &node_root, key)? {
            NodeAttempt::Alive => PersistedAttempt::Alive,
            NodeAttempt::Exited { code, .. } => PersistedAttempt::Exited(code),
            NodeAttempt::Ended(_) => PersistedAttempt::Ended,
        })
    }

    fn lost_to_reboot(&self, host: &str, attempt: &str, boot: &str) -> bool {
        matches!(self.node_attempt(host, &self.node_root_for(host), attempt), Ok(NodeAttempt::Ended(why)) if why == format!("rebooted {boot}"))
    }

    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError> {
        let (host, node_root) = {
            let active = self.lock_active()?;
            let Some(entry) = active.get(attempt_id) else {
                // The attempt has no session of this process yet: it is launching, or a restart's adoption has not reached
                // its first session. Record the cancel for the attempt's own thread to carry (a re-adopting worker reads
                // it under `launching` and ends the run). Setting it only when the key already exists loses a cancel that
                // arrives before the thread registers its launch window, and the attempt then runs on with no way to end.
                self.lock_launching()?.insert(attempt_id.to_owned(), true);
                return Ok(false);
            };
            // Carry the request across a lost session, even if ssh exits during the call to the node.
            self.lock_launching()?.insert(attempt_id.to_owned(), true);
            (entry.host.clone(), entry.node_root.clone())
        };
        let stopped = self.remote_cancel(&host, &node_root, attempt_id);
        if let Some(entry) = self.lock_active()?.get_mut(attempt_id) {
            entry.cancelled = stopped.is_ok();
            let _ = fleetd_infra::isolation::kill_process_group(entry.child.id());
            let _ = entry.child.kill();
        }
        stopped.map(|_| true)
    }

    fn cancel_persisted_attempt(&self, host: &str, key: &str, executor_hint: Option<&str>) -> Result<bool, FabError> {
        if matches!(executor_hint, Some("local" | "local-process")) { return Ok(false); }
        let node_root = self.persisted_root(host, executor_hint);
        self.remote_cancel(host, &node_root, key)
    }

    fn resize_attempt(&self, attempt_id: &str, new_cores: u32) -> Result<u32, FabError> { self.resize_scope(attempt_id, new_cores, false, false, None) }

    fn hold_attempt(&self, attempt_id: &str, cores: u32) -> Result<u32, FabError> { self.resize_scope(attempt_id, cores, true, true, None) }

    fn cap_attempt(&self, attempt_id: &str, cores: u32, cap: Option<u32>) -> Result<(), FabError> { self.resize_scope(attempt_id, cores, true, false, cap).map(|_| ()) }

    fn book_cores(&self, host: &str, key: &str, take: Option<(u32, u64)>) -> Result<String, FabError> {
        valid_ssh_host(host)?;
        let (act, (cores, until)) = (if take.is_some() { "take" } else { "give" }, take.unwrap_or_default());
        let script = format!("_GH_LOCK={GATE_LOCK_CMD}\n{GATE_HOLD_SH}{OWN_CORES_SH}{BOOK_CORES_SH}");
        let out = self.ssh_quick(host, &self.node_root_for(host), &script, &[act, key, &cores.to_string(), &until.to_string(), self.gate_args(host, false).0, &self.compute_slice], self.cfg.ssh_timeout)?;
        let said = |word: &str| out.stdout.lines().find_map(|l| l.strip_prefix(word)).map(|l| l.trim().to_owned());
        said(if take.is_some() { "BOOKED " } else { "GAVE" }).ok_or_else(|| FabError::conflict(format!("{host} holds no cores apart for {key}: {}",
            said("NOT BOOKED ").unwrap_or_else(|| format!("rc {}: {}", out.rc, out.stdout.trim())))))
    }

    fn fixed_size(&self, host: &str, cpus: u32) -> Result<(u32, u32), FabError> {
        valid_ssh_host(host)?;
        let script = format!("_GH_LOCK={GATE_LOCK_CMD}\n{GATE_HOLD_SH}{OWN_CORES_SH}{BOOK_CORES_SH}");
        let out = self.ssh_quick(host, &self.node_root_for(host), &script, &["size", "size", &cpus.to_string(), "0", self.gate_args(host, false).0, &self.compute_slice], self.cfg.ssh_timeout)?;
        let said = |word: &str| out.stdout.lines().find_map(|l| l.strip_prefix(word)).map(|l| l.trim().to_owned());
        said("SIZE ").and_then(|l| { let (c, k) = l.split_once(' ')?; Some((c.parse().ok()?, k.parse().ok()?)) })
            .ok_or_else(|| FabError::conflict(format!("NOT_FIXED: {host} cannot hold {cpus} CPUs as fixed cores: {}",
                said("NOT BOOKED ").unwrap_or_else(|| format!("rc {}: {}", out.rc, out.stdout.trim())))))
    }

    fn door_ask(&self, attempt_id: &str) -> Option<DoorAsk> {
        let ask = self.door_asks.lock().ok()?.remove(attempt_id)?;
        if let Ok(mut t) = self.door_taken.lock() {
            let seq = t.entry(attempt_id.to_owned()).or_insert(0);
            *seq = (*seq).max(ask.seq);
        }
        Some(ask)
    }

    fn answer_door(&self, attempt_id: &str, ask: &DoorAsk, line: &str) {
        let Some((host, node_root, _)) = self.active_target(attempt_id) else { return };
        let script = format!("{DOOR_SH}{REMOTE_DOOR_ANSWER_SH}");
        let (seq_s, cores_s) = (ask.seq.to_string(), ask.cores.to_string());
        let _ = self.ssh_quick(&host, &node_root, &script, &[attempt_id, &seq_s, &cores_s, line], self.cfg.ssh_timeout);
    }

    fn expect_launch(&self, attempt_id: &str) {
        if let Ok(mut l) = self.launching.lock() { l.insert(attempt_id.to_owned(), false); }
    }

    fn settled(&self, attempt_id: &str) {
        if let Ok(mut l) = self.launching.lock() { l.remove(attempt_id); }
        if let Ok(mut w) = self.launch_waits.lock() { w.remove(attempt_id); }
        if let Ok(mut m) = self.door_asks.lock() { m.remove(attempt_id); }
        if let Ok(mut t) = self.door_taken.lock() { t.remove(attempt_id); }
    }

    fn launch_wait(&self, attempt_id: &str) -> Option<LaunchWait> { self.launch_waits.lock().ok()?.get(attempt_id).cloned() }

    fn is_attempt_alive(&self, attempt_id: &str) -> Option<bool> {
        if self.launching.lock().ok().is_some_and(|l| l.contains_key(attempt_id)) { return Some(true); }
        let mut guard = self.active.lock().ok()?;
        Some(guard.get_mut(attempt_id).is_some_and(|rc| matches!(rc.child.try_wait(), Ok(None))))
    }

    /// The run's session brings its log: one that is gone, or whose node answers nothing, brings none.
    fn log_unread(&self, attempt_id: &str) -> Option<String> {
        if self.launching.lock().ok()?.contains_key(attempt_id) { return None; }
        let Some((host, ..)) = self.active_target(attempt_id) else { return Some("no connection to its node holds it now".to_owned()) };
        let since = self.unanswered_since.lock().ok()?.get(&host).copied()?;
        Some(format!("{host} has not answered for {} s", now_ms().saturating_sub(since) / 1000))
    }

    fn observe_attempt(&self, attempt_id: &str) -> AttemptSight { self.observe_attempts(&[attempt_id]).pop().unwrap_or(AttemptSight::Unread) }

    fn observe_attempts(&self, attempt_ids: &[&str]) -> Vec<AttemptSight> {
        // The launch window first: `execute` leaves it under the `active` lock it inserts under, so an attempt not in it
        // is in `active` by the time that lock is ours, or ended.
        let launching: Vec<bool> = self.launching.lock().map_or_else(|_| vec![false; attempt_ids.len()], |l| attempt_ids.iter().map(|a| l.contains_key(*a)).collect());
        let started: Vec<&str> = attempt_ids.iter().zip(&launching).filter(|(_, l)| !**l).map(|(a, _)| *a).collect();
        let mut seen = self.observe_launched(&started).into_iter();
        launching.iter().map(|l| if *l { AttemptSight::Launching } else { seen.next().flatten().map_or(AttemptSight::Unread, AttemptSight::Seen) }).collect()
    }

    fn terminal_resources(&self, host: &str, attempt_id: &str) -> Option<TerminalResources> {
        if !self.ssh.reaches(host) || valid_ssh_host(host).is_err() || valid_remote_key(attempt_id).is_err() { return None; }
        let out = self.ssh_quick(host, &self.node_root_for(host), &lookup_sh(), &[attempt_id], self.cfg.ssh_timeout).ok()?;
        if out.rc != 0 { return None; }
        // Its first line is the node's boot id; then one row per key asked.
        out.stdout.lines().skip(1).filter_map(parse_lookup_row).find(|o| o.key == attempt_id)?.terminal_resources
    }

    fn attempt_top(&self, attempt_id: &str, sample_s: f64) -> Result<Option<serde_json::Value>, FabError> {
        let gone = || FabError::new(ErrorCode::Unavailable, "its node holds no running cgroup of it");
        let (host, node_root, _) = self.active_target(attempt_id).ok_or_else(gone)?;
        let out = self.ssh_quick(&host, &node_root, crate::job_top::SCRIPT, &[attempt_id, &sample_s.to_string()], self.cfg.ssh_timeout + Duration::from_secs(sample_s.ceil() as u64))?;
        if out.rc == 5 { return Err(gone()); }
        crate::job_top::reading(&out.stdout).map(Some)
            .ok_or_else(|| FabError::new(ErrorCode::Unavailable, format!("{host} answered no whole sample (rc {})", out.rc)))
    }

    fn capture_attempt_snapshot(&self, attempt_id: &str, cap: usize, why: &str) -> Option<Vec<u8>> {
        let (host, node_root, _) = self.active_target(attempt_id)?;
        // Half of the call's wait is gdb's; the other half stays with the rest of the script and the way back.
        let gdb_s = (self.cfg.ssh_timeout.as_secs() / 2).to_string();
        let out = self.ssh_quick(&host, &node_root, REMOTE_SNAPSHOT_SH, &[attempt_id, why, &gdb_s], self.cfg.ssh_timeout).ok()?;
        if out.rc != 0 || out.stdout.is_empty() { return None; }
        let mut raw = out.stdout.into_bytes();
        if raw.len() > cap {
            let mark = b"\n[fab-node: snapshot cut at job.silent_snapshot_bytes]\n";
            raw.truncate(cap.saturating_sub(mark.len()));
            raw.extend_from_slice(mark);
        }
        Some(raw)
    }

    /// The run's session brings the log here as it is written, so the test a node's job stands on is read as a local one's is.
    fn attempt_log_tail(&self, attempt_id: &str) -> Option<String> {
        crate::engine::running_log_tail(&self.active_target(attempt_id)?.2)
    }

    fn mark_artifacts_fetched(&self, host: &str, attempt_key: &str, manifest: &str) -> Result<bool, FabError> {
        self.mark_artifacts_fetched_at(host, attempt_key, None, manifest)
    }

    fn mark_artifacts_fetched_at(
        &self,
        host: &str,
        attempt_key: &str,
        root: Option<&str>,
        manifest: &str,
    ) -> Result<bool, FabError> {
        valid_ssh_host(host)?;
        valid_remote_key(attempt_key)?;
        if let Some(r) = root {
            crate::cold_outputs::valid_cold_out_root(r)?;
        }
        if manifest.len() != 64 || !manifest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(FabError::bad_request("manifest must be a sha256 in 64 lower-case hex digits"));
        }
        if !self.ssh.reaches(host) {
            return Ok(false);
        }
        let args: Vec<&str> = match root {
            Some(r) => vec![attempt_key, manifest, r],
            None => vec![attempt_key, manifest],
        };
        let out = self.ssh_quick(host, &self.node_root_for(host), MARK_FETCHED_SH, &args, self.cfg.ssh_timeout)?;
        match out.rc {
            0 => Ok(true),
            3 => Ok(false),
            rc => Err(FabError::internal(format!("artifact mark on {host} exited {rc}: {}", out.stderr.trim()))),
        }
    }

    fn fetch_artifacts_tar(
        &self,
        host: &str,
        attempt_key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        self.fetch_artifacts_tar_at(host, attempt_key, None, None, max_bytes)
    }

    fn fetch_artifacts_tar_at(
        &self,
        host: &str,
        attempt_key: &str,
        root: Option<&str>,
        only: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        fetch_artifacts_tar_with(&self.ssh, host, &self.node_root_for(host), attempt_key, (root, only), max_bytes, self.cfg.ssh_timeout)
    }

    fn read_remote_log(
        &self,
        host: &str,
        remote_key: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<RemoteLogSlice>, FabError> {
        valid_ssh_host(host)?;
        valid_remote_key(remote_key)?;
        if !self.ssh.reaches(host) {
            return Ok(None);
        }
        let effective_limit = limit.min(self.max_log_bytes);
        let clamped_offset = offset.min((i64::MAX as u64).saturating_sub(1));
        let max_stdout = effective_limit.saturating_add(64);
        let off_s = clamped_offset.to_string();
        let lim_s = effective_limit.to_string();
        let node_root = self.node_root_for(host);
        let mut cmd = ssh_base_cmd(
            &self.ssh,
            host,
            &node_root,
            REMOTE_LOG_READ_SH,
            &[remote_key, &off_s, &lim_s],
        )?;
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        fleetd_infra::isolation::configure_child_isolation(&mut cmd, &[], None)?;
        let mut child = cmd.spawn().map_err(|e| {
            FabError::new(
                ErrorCode::ExecutorUnreachable,
                format!("ssh remote log read spawn failed for {host}: {e}"),
            )
        })?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| FabError::internal("remote log read missing stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| FabError::internal("remote log read missing stderr"))?;
        let overflowed = Arc::new(AtomicBool::new(false));
        let overflow_flag = Arc::clone(&overflowed);
        let err_reader = thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.by_ref().take(8192).read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).trim().to_owned()
        });
        let out_reader = thread::spawn(move || -> io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 65_536.min(max_stdout.max(1024))];
            loop {
                let n = stdout.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                if buf.len().saturating_add(n) > max_stdout {
                    overflow_flag.store(true, Ordering::SeqCst);
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Ok(buf)
        });
        let deadline = Instant::now() + self.cfg.ssh_timeout;
        let status = loop {
            if overflowed.load(Ordering::SeqCst) {
                stop_group(&mut child);
                break None;
            }
            if let Some(st) = child.try_wait()? {
                break Some(st);
            }
            if Instant::now() >= deadline {
                stop_group(&mut child);
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let stderr_text = err_reader.join().unwrap_or_default();
        let mut out_bytes = out_reader
            .join()
            .map_err(|_| FabError::internal("remote log stdout reader panicked"))??;
        if overflowed.load(Ordering::SeqCst) {
            return Err(FabError::new(
                ErrorCode::TooLarge,
                "remote log stream exceeds log page limit",
            ));
        }
        let Some(status) = status else {
            return Err(FabError::new(
                ErrorCode::ExecutorUnreachable,
                format!("remote log read timed out on {host}"),
            ));
        };
        let rc = status.code().unwrap_or(255);
        if rc == 3 {
            return Ok(None);
        }
        if rc != 0 {
            return Err(FabError::new(
                ErrorCode::ExecutorUnreachable,
                format!("{host} unreachable reading remote log (exit {rc}): {stderr_text}"),
            ));
        }
        let Some(nl) = out_bytes.iter().position(|&b| b == b'\n') else {
            return Err(FabError::new(
                ErrorCode::ExecutorUnreachable,
                format!("remote log read on {host} returned no size header"),
            ));
        };
        let total_size = std::str::from_utf8(&out_bytes[..nl])
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .ok_or_else(|| {
                FabError::new(
                    ErrorCode::ExecutorUnreachable,
                    format!("remote log read on {host} returned invalid size header"),
                )
            })?;
        let mut bytes = out_bytes.split_off(nl + 1);
        if bytes.len() > effective_limit {
            bytes.truncate(effective_limit);
        }
        let eff_offset = if bytes.is_empty() {
            offset.min(total_size)
        } else {
            clamped_offset
        };
        let end = eff_offset.saturating_add(bytes.len() as u64);
        Ok(Some(RemoteLogSlice {
            bytes,
            total_size: total_size.max(end),
            offset: eff_offset,
        }))
    }
}

impl NodeRunnerExecutor {
    /// One observe probe of a spawned attempt over ssh; None when it is not spawned here, its host is in its probe
    /// cooldown (a probe that could not reach the host starts one), or the probe's reply does not read.
    /// What an observe probe read of an attempt's door (`OBS`'s ask word): an ask the engine has not taken yet waits for
    /// `door_ask`; one it took (`door_taken`), still reported until the node writes its `.resize-done`, is dropped.
    fn note_door_ask(&self, attempt_id: &str, ask: Option<DoorAsk>) {
        let taken = self.door_taken.lock().ok().and_then(|t| t.get(attempt_id).copied());
        if let Ok(mut m) = self.door_asks.lock() {
            match ask {
                Some(a) if taken.is_none_or(|s| a.seq > s) => { m.insert(attempt_id.to_owned(), a); }
                _ => { m.remove(attempt_id); }
            }
        }
    }

    /// What the node says of each of `ids`, in their order: one call a node, however many of its attempts are asked. A
    /// node that does not answer leaves all of its attempts unread, never quiet, and is not asked for
    /// OBSERVE_HOST_COOLDOWN_MS.
    fn observe_launched(&self, ids: &[&str]) -> Vec<Option<AttemptObservation>> {
        let mut seen: Vec<Option<AttemptObservation>> = ids.iter().map(|_| None).collect();
        let mut nodes: BTreeMap<(String, String), Vec<(usize, u64)>> = BTreeMap::new();
        for (at, id) in ids.iter().enumerate() {
            let Some((host, node_root, log_path)) = self.active_target(id) else { continue };
            let local_log = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
            nodes.entry((host, node_root)).or_default().push((at, local_log));
        }
        for ((host, node_root), attempts) in &nodes {
            for asked in attempts.chunks(OBSERVE_PER_CALL) {
                let now = now_ms();
                if self.observe_cooldown_until.lock().ok().is_some_and(|m| m.get(host).is_some_and(|&u| now < u)) { break; }
                // Drawn for this call, so nothing a job writes can pass for the line that ends an attempt's part.
                let Ok(mark) = fleetd_infra::crypto::random_bytes::<16>().map(|b| fleetd_infra::crypto::hex_encode(&b)) else { break };
                let one = asked.len() == 1;
                let script = if one { remote_observe_sh() } else { remote_observe_many_sh() };
                let args: Vec<&str> = (!one).then_some(mark.as_str()).into_iter().chain(asked.iter().map(|(at, _)| ids[*at])).collect();
                let out = match self.ssh_quick(host, node_root, &script, &args, self.cfg.ssh_timeout) {
                    Ok(out) if out.rc != 255 => { self.node_answered(host); out }
                    _ => {
                        if let Ok(mut m) = self.observe_cooldown_until.lock() {
                            let t = now_ms();
                            m.retain(|_, u| *u > t);
                            m.insert(host.clone(), t.saturating_add(OBSERVE_HOST_COOLDOWN_MS));
                        }
                        if let Ok(mut m) = self.unanswered_since.lock() { m.entry(host.clone()).or_insert(now); }
                        break;
                    }
                };
                if out.rc != 0 { continue; }
                let mut parts = if one { BTreeMap::from([(ids[asked[0].0], out.stdout.as_str())]) } else { observed_parts(&out.stdout, &mark) };
                for (at, local_log) in asked {
                    seen[*at] = parts.remove(ids[*at]).and_then(|said| self.observation(ids[*at], *local_log, said));
                }
            }
        }
        seen
    }

    /// One attempt's part of an observe answer.
    fn observation(&self, attempt_id: &str, local_log: u64, said: &str) -> Option<AttemptObservation> {
        let mut parts = said.lines().find(|l| l.starts_with("OBS "))?.split_whitespace();
        let (_tag, remote_log, cpu_usec) = (parts.next()?, parts.next()?.parse::<u64>().ok()?, parts.next()?.parse::<u64>().ok()?);
        let expect_min = parts.next().filter(|s| *s != "-").and_then(|s| s.parse::<u64>().ok()).filter(|&m| m > 0);
        let waiting_on = parts.next().filter(|s| *s != "-").map(str::to_owned);
        let ask = parts.next().and_then(parse_door_ask);
        let unmetered = parts.next().filter(|w| *w == "docker").map(|w| vec![w.to_owned()]).unwrap_or_default();
        let disk = DiskObservation::parse(&mut parts).map(Box::new);
        self.note_door_ask(attempt_id, ask);
        let write_io = crate::probe::attempt_write_io(said).map(Box::new);
        // Its own line, so OBS keeps its target path last: the CPU is the scope's whole-life cgroup counter.
        let cpu_scope = said.lines().any(|l| l == "CPUSRC scope");
        // What its containers alone have written (`boxio-v1`, its last word the drives): the silence watch reads it as work.
        let mut drives = Vec::new();
        if let Some(word) = said.lines().find_map(|l| l.strip_prefix("boxio-v1 ")?.split_whitespace().last()) {
            add_drives(&mut drives, word);
        }
        let box_written_bytes = drives.into_iter().filter_map(|d| Some((d.dev, d.written_bytes?))).collect();
        Some(AttemptObservation { box_written_bytes, log_bytes: local_log.max(remote_log), cpu_usec, cpu_scope, box_cpu_usec: observed_bytes(said, "boxcpu-v1 "), expect_min, waiting_on, unmetered, disk, write_io, tmp_bytes: observed_bytes(said, "tmpused-v1 "), mem_bytes: observed_bytes(said, "memused-v1 "), wrote: busiest_drive(said).map(Box::new) })
    }
}

/// How many attempts one observe call asks of a node: a slow one (a docker that does not answer) holds up no more than these.
const OBSERVE_PER_CALL: usize = 16;

/// The part of `stdout` each attempt's own look printed, by attempt: it ends at its `MARK ATTEMPT RC` line, and one whose
/// look failed or never ended has none.
fn observed_parts<'a>(stdout: &'a str, mark: &str) -> BTreeMap<&'a str, &'a str> {
    let (mut parts, mut start, mut at) = (BTreeMap::new(), 0, 0);
    for line in stdout.split_inclusive('\n') {
        let next = at + line.len();
        if let Some((att, rc)) = line.trim_end().strip_prefix(mark).and_then(|l| l.trim_start().split_once(' ')) {
            if rc == "0" { parts.insert(att, &stdout[start..at]); }
            start = next;
        }
        at = next;
    }
    parts
}

/// Composite `Executor` routing `local`/`local-process` nodes to `LocalProcessExecutor`
/// and `node-runner`/`fab-nodes` inventory hosts to `NodeRunnerExecutor`.
pub struct CompositeExecutor {
    local: Arc<dyn Executor>, remote: Option<Arc<dyn Executor>>,
    host_is_remote: Mutex<HashMap<String, bool>>, attempt_is_remote: Mutex<HashMap<String, bool>>,
}

impl CompositeExecutor {
    pub fn new(local: Arc<dyn Executor>, remote: Option<Arc<dyn Executor>>) -> Self {
        Self { local, remote, host_is_remote: Mutex::new(HashMap::new()), attempt_is_remote: Mutex::new(HashMap::new()) }
    }

    /// The remote executor while there is a machine it can reach. With no ssh executor in fabd.json and no machine lent
    /// (crate::lent) an attempt nobody routed is the local one's to answer for, as if there were no other.
    fn remote(&self) -> Option<&dyn Executor> { self.remote.as_deref().filter(|r| r.dials_any()) }
    fn route_host(&self, host: &str) -> bool { self.host_is_remote.lock().ok().and_then(|m| m.get(host).copied()).unwrap_or(false) }
    fn route_attempt(&self, attempt_id: &str) -> Option<bool> { self.attempt_is_remote.lock().ok().and_then(|m| m.get(attempt_id).copied()) }
    fn set_attempt_route(&self, attempt_id: &str, is_remote: bool) {
        if let Ok(mut m) = self.attempt_is_remote.lock() { m.insert(attempt_id.to_owned(), is_remote); }
    }
    fn target(&self, is_remote: bool) -> &dyn Executor {
        if is_remote { self.remote.as_deref().unwrap_or(self.local.as_ref()) } else { self.local.as_ref() }
    }
}

impl Executor for CompositeExecutor {
    fn handoff_remote_attempts(&self) {
        if let Some(remote) = self.remote() { remote.handoff_remote_attempts(); }
    }

    fn bind_wall_lookup(&self, lookup: WallLookup) {
        if let Some(remote) = &self.remote { remote.bind_wall_lookup(lookup.clone()); }
        self.local.bind_wall_lookup(lookup);
    }

    fn owns_host(&self, host: &str) -> bool { self.local.owns_host(host) || self.remote().is_some_and(|r| r.owns_host(host)) }

    fn asked_to_wait(&self, host: &str, attempt_id: &str) -> Option<(String, u64)> { self.target(self.route_host(host)).asked_to_wait(host, attempt_id) }
    fn long_wait(&self, host: &str, waited_ms: u64) -> Option<String> { self.target(self.route_host(host)).long_wait(host, waited_ms) }

    fn sandbox_node_root(&self, host: &str) -> Option<String> {
        self.route_host(host).then(|| self.remote().and_then(|r| r.sandbox_node_root(host))).flatten()
    }

    fn handles_node(&self, node: &NodeRecord) -> bool {
        let matched = if self.remote().is_some_and(|rem| rem.handles_node(node)) { Some(true) }
            else if self.local.handles_node(node) { Some(false) } else { None };
        if let Some(is_remote) = matched {
            if let Ok(mut m) = self.host_is_remote.lock() { m.insert(node.host.clone(), is_remote); }
            return true;
        }
        false
    }

    fn prepare(&self, req: &ExecutionRequest) -> Result<(), FabError> {
        let is_remote = self.route_host(&req.host);
        self.set_attempt_route(&req.attempt_id, is_remote);
        self.target(is_remote).prepare(req)
    }

    fn execute(&self, req: &ExecutionRequest) -> Result<ExecutionOutput, FabError> {
        let is_remote = self.route_attempt(&req.attempt_id).unwrap_or_else(|| self.route_host(&req.host));
        self.set_attempt_route(&req.attempt_id, is_remote);
        self.target(is_remote).execute(req)
    }

    fn cancel_attempt(&self, attempt_id: &str) -> Result<bool, FabError> {
        match self.route_attempt(attempt_id) {
            Some(is_remote) => self.target(is_remote).cancel_attempt(attempt_id),
            None => {
                if let Some(rem) = self.remote() {
                    if rem.cancel_attempt(attempt_id)? { return Ok(true); }
                }
                self.local.cancel_attempt(attempt_id)
            }
        }
    }

    fn cancel_persisted_attempt(&self, host: &str, key: &str, executor_hint: Option<&str>) -> Result<bool, FabError> {
        // A visited computer is the inner composite's (lib.rs default_executor), whatever executor a job names: no node runner dials it.
        if self.local.owns_host(host) || matches!(executor_hint, Some("local" | "local-process")) {
            return self.local.cancel_persisted_attempt(host, key, executor_hint);
        }
        let routed = self.host_is_remote.lock().ok().and_then(|m| m.get(host).copied());
        match routed {
            Some(true) => self.target(true).cancel_persisted_attempt(host, key, executor_hint),
            Some(false) if executor_hint.is_none() => self.local.cancel_persisted_attempt(host, key, executor_hint),
            _ => match self.remote() {
                Some(rem) => rem.cancel_persisted_attempt(host, key, executor_hint),
                None => self.local.cancel_persisted_attempt(host, key, executor_hint),
            },
        }
    }

    fn probe_persisted_attempt(&self, host: &str, key: &str, executor_hint: Option<&str>) -> Result<PersistedAttempt, FabError> {
        if self.local.owns_host(host) || matches!(executor_hint, Some("local" | "local-process")) {
            let seen = self.local.probe_persisted_attempt(host, key, executor_hint);
            if matches!(seen, Ok(PersistedAttempt::Alive | PersistedAttempt::Exited(_))) { self.set_attempt_route(key, false); }
            return seen;
        }
        match self.host_is_remote.lock().ok().and_then(|m| m.get(host).copied()) {
            Some(false) if executor_hint.is_none() => self.local.probe_persisted_attempt(host, key, executor_hint),
            _ => match self.remote() {
                Some(rem) => rem.probe_persisted_attempt(host, key, executor_hint),
                None => self.local.probe_persisted_attempt(host, key, executor_hint),
            },
        }
    }

    fn adopt_attempt(&self, req: &ExecutionRequest, confirmed: &mut dyn FnMut()) -> Result<ExecutionOutput, FabError> {
        // A user scope can outlive fabd just as a remote attempt can. Follow the probe's route
        // even when the old local host isn't in this release's inventory.
        let is_remote = self.route_attempt(&req.attempt_id).unwrap_or_else(|| self.remote().is_some()
            && self.host_is_remote.lock().ok().and_then(|m| m.get(&req.host).copied()) != Some(false));
        self.set_attempt_route(&req.attempt_id, is_remote);
        self.target(is_remote).adopt_attempt(req, confirmed)
    }

    fn resize_attempt(&self, attempt_id: &str, new_cores: u32) -> Result<u32, FabError> {
        self.target(self.route_attempt(attempt_id).unwrap_or(false)).resize_attempt(attempt_id, new_cores)
    }
    fn hold_attempt(&self, attempt_id: &str, cores: u32) -> Result<u32, FabError> {
        self.target(self.route_attempt(attempt_id).unwrap_or(false)).hold_attempt(attempt_id, cores)
    }
    fn cap_attempt(&self, attempt_id: &str, cores: u32, cap: Option<u32>) -> Result<(), FabError> {
        self.target(self.route_attempt(attempt_id).unwrap_or(false)).cap_attempt(attempt_id, cores, cap)
    }
    fn door_ask(&self, attempt_id: &str) -> Option<DoorAsk> {
        match self.route_attempt(attempt_id) {
            Some(r) => self.target(r).door_ask(attempt_id),
            // As observe_attempt: an attempt with no route here (a restart's adoption) is asked of both.
            None => self.remote().and_then(|r| r.door_ask(attempt_id)).or_else(|| self.local.door_ask(attempt_id)),
        }
    }
    fn answer_door(&self, attempt_id: &str, ask: &DoorAsk, line: &str) {
        match self.route_attempt(attempt_id) {
            Some(r) => self.target(r).answer_door(attempt_id, ask, line),
            None => {
                if let Some(r) = self.remote() { r.answer_door(attempt_id, ask, line); }
                self.local.answer_door(attempt_id, ask, line);
            }
        }
    }

    fn expect_launch(&self, attempt_id: &str) {
        match self.route_attempt(attempt_id) {
            Some(is_remote) => self.target(is_remote).expect_launch(attempt_id),
            None => {
                self.local.expect_launch(attempt_id);
                if let Some(rem) = self.remote() { rem.expect_launch(attempt_id); }
            }
        }
    }

    fn settled(&self, attempt_id: &str) {
        match self.attempt_is_remote.lock().ok().and_then(|mut m| m.remove(attempt_id)) {
            Some(r) => self.target(r).settled(attempt_id),
            None => {
                self.local.settled(attempt_id);
                if let Some(rem) = self.remote() { rem.settled(attempt_id); }
            }
        }
    }

    fn log_unread(&self, attempt_id: &str) -> Option<String> {
        match self.route_attempt(attempt_id) {
            Some(r) => self.target(r).log_unread(attempt_id),
            None if self.local.is_attempt_alive(attempt_id) == Some(true) => None,
            None => self.remote().and_then(|r| r.log_unread(attempt_id)),
        }
    }
    fn lost_to_reboot(&self, host: &str, attempt: &str, boot: &str) -> bool {
        self.route_attempt(attempt).is_some_and(|r| self.target(r).lost_to_reboot(host, attempt, boot))
    }
    fn launch_wait(&self, attempt_id: &str) -> Option<LaunchWait> { self.target(self.route_attempt(attempt_id)?).launch_wait(attempt_id) }

    fn is_attempt_alive(&self, attempt_id: &str) -> Option<bool> {
        match self.route_attempt(attempt_id) {
            Some(r) => self.target(r).is_attempt_alive(attempt_id),
            None => self.remote().and_then(|r| r.is_attempt_alive(attempt_id)).or_else(|| self.local.is_attempt_alive(attempt_id)),
        }
    }

    fn observe_attempt(&self, attempt_id: &str) -> AttemptSight {
        match self.route_attempt(attempt_id) {
            Some(r) => self.target(r).observe_attempt(attempt_id),
            // Unrouted, both executors took its launch (`expect_launch`) and the one that did not run it keeps that until
            // `settled`: a sight of it started wins over the other's launch window.
            None => {
                let remote = self.remote().map_or(AttemptSight::Unread, |r| r.observe_attempt(attempt_id));
                if matches!(remote, AttemptSight::Seen(_)) { return remote; }
                match self.local.observe_attempt(attempt_id) { AttemptSight::Unread => remote, local => local }
            }
        }
    }

    fn observe_attempts(&self, attempt_ids: &[&str]) -> Vec<AttemptSight> {
        let on_nodes: Vec<&str> = attempt_ids.iter().copied().filter(|a| self.route_attempt(a) == Some(true)).collect();
        let mut seen: BTreeMap<&str, AttemptSight> = on_nodes.iter().copied().zip(self.target(true).observe_attempts(&on_nodes)).collect();
        attempt_ids.iter().map(|a| seen.remove(a).unwrap_or_else(|| self.observe_attempt(a))).collect()
    }

    fn terminal_resources(&self, host: &str, attempt_id: &str) -> Option<TerminalResources> {
        let is_remote = self.route_attempt(attempt_id).unwrap_or_else(|| self.route_host(host));
        self.target(is_remote).terminal_resources(host, attempt_id)
    }

    fn attempt_top(&self, attempt_id: &str, sample_s: f64) -> Result<Option<serde_json::Value>, FabError> {
        // Unrouted (a restarted fabd's readopted attempt): a node's, as capture_attempt_snapshot asks it first.
        self.target(self.route_attempt(attempt_id).unwrap_or(true)).attempt_top(attempt_id, sample_s)
    }

    fn capture_attempt_snapshot(&self, attempt_id: &str, cap: usize, why: &str) -> Option<Vec<u8>> {
        match self.route_attempt(attempt_id) {
            Some(r) => self.target(r).capture_attempt_snapshot(attempt_id, cap, why),
            None => self.remote().and_then(|r| r.capture_attempt_snapshot(attempt_id, cap, why)).or_else(|| self.local.capture_attempt_snapshot(attempt_id, cap, why)),
        }
    }

    /// The tail of an attempt's log, from whichever executor holds it: the one that routes the attempt, then the node's,
    /// then this box's.
    fn attempt_log_tail(&self, attempt_id: &str) -> Option<String> {
        let routed = self.route_attempt(attempt_id).and_then(|r| self.target(r).attempt_log_tail(attempt_id));
        routed.or_else(|| self.remote().and_then(|r| r.attempt_log_tail(attempt_id)))
            .or_else(|| self.local.attempt_log_tail(attempt_id))
    }

    fn book_cores(&self, host: &str, key: &str, take: Option<(u32, u64)>) -> Result<String, FabError> { self.target(self.route_host(host)).book_cores(host, key, take) }

    fn fixed_size(&self, host: &str, cpus: u32) -> Result<(u32, u32), FabError> { self.target(self.route_host(host)).fixed_size(host, cpus) }

    fn mark_artifacts_fetched(&self, host: &str, attempt_key: &str, manifest: &str) -> Result<bool, FabError> {
        self.mark_artifacts_fetched_at(host, attempt_key, None, manifest)
    }

    fn mark_artifacts_fetched_at(
        &self,
        host: &str,
        attempt_key: &str,
        root: Option<&str>,
        manifest: &str,
    ) -> Result<bool, FabError> {
        if self.route_host(host) {
            return self.target(true).mark_artifacts_fetched_at(host, attempt_key, root, manifest);
        }
        match self.remote() {
            Some(rem) if !matches!(host, "local" | "local-process") => rem.mark_artifacts_fetched_at(host, attempt_key, root, manifest),
            _ => self.local.mark_artifacts_fetched_at(host, attempt_key, root, manifest),
        }
    }

    fn fetch_artifacts_tar(
        &self,
        host: &str,
        attempt_key: &str,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        self.fetch_artifacts_tar_at(host, attempt_key, None, None, max_bytes)
    }

    fn fetch_artifacts_tar_at(
        &self,
        host: &str,
        attempt_key: &str,
        root: Option<&str>,
        only: Option<&str>,
        max_bytes: usize,
    ) -> Result<Option<Vec<u8>>, FabError> {
        if self.route_host(host) {
            return self.target(true).fetch_artifacts_tar_at(host, attempt_key, root, only, max_bytes);
        }
        if let Some(rem) = self.remote() {
            if !matches!(host, "local" | "local-process") {
                return rem.fetch_artifacts_tar_at(host, attempt_key, root, only, max_bytes);
            }
        }
        self.local.fetch_artifacts_tar_at(host, attempt_key, root, only, max_bytes)
    }

    fn read_remote_log(
        &self,
        host: &str,
        remote_key: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Option<RemoteLogSlice>, FabError> {
        match self.host_is_remote.lock().ok().and_then(|m| m.get(host).copied()) {
            Some(true) => self.target(true).read_remote_log(host, remote_key, offset, limit),
            Some(false) => self.local.read_remote_log(host, remote_key, offset, limit),
            None => {
                if let Some(rem) = self.remote() {
                    if !matches!(host, "local" | "local-process") {
                        return rem.read_remote_log(host, remote_key, offset, limit);
                    }
                }
                self.local.read_remote_log(host, remote_key, offset, limit)
            }
        }
    }
}

/// Fold `audit-result.json` into `qualification.json` atomically (`qualification.tmp`, fsync, replace).
/// Returns `None` when nothing to fold or on success; returns `"audit result unreadable, no receipt: <err>"`
/// without touching `qualification.json` on IO/JSON errors.
// writes: fleet's own
pub fn finish_audits(directory: &Path, evidence: Option<&Map<String, Value>>) -> Option<String> {
    let evidence = evidence.filter(|m| !m.is_empty())?;
    let result = directory.join("audit-result.json");
    let err = (|| -> Result<(), String> {
        let bytes = match read_regular(&result) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        let raw = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
        let receipt: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let mut merged = evidence.clone();
        merged.insert("audits".to_owned(), receipt);
        let body = fleetd_infra::pyjson::dumps_value(&Value::Object(merged), None, true);
        replace_atomic(&directory.join("qualification.json"), body.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| e.to_string())
    })()
    .err()?;
    Some(format!("audit result unreadable, no receipt: {err}"))
}

/// Fold `audit-result.json` using `qualification-request.json` and append `"fabd localrun: <reason>\n"`
/// to `log_path` when unreadable.
// writes: fleet's own
pub fn finish_audits_into_log(directory: &Path, log_path: &Path) -> Option<String> {
    let req_path = directory.join("qualification-request.json");
    let bytes = match read_regular(&req_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("qualification request unreadable: {e}")),
    };
    let evidence = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v.as_object().cloned());
    let reason = finish_audits(directory, evidence.as_ref());
    if let Some(ref why) = reason {
        // fail-open-allow: append-only job log line when audit result is unreadable
        if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(log_path) {
            let line = format!("fabd localrun: {why}\n");
            let _ = fh.write_all(line.as_bytes());
        }
    }
    reason
}

#[cfg(test)]
mod zombie_orphan_audit13_tests {
    use super::*;

    #[test]
    fn cpu_quota_and_weight_saturate() {
        let mut cfg = FabConfig::for_dir(std::env::temp_dir().join("fleetd-fab-nr-saturate"));
        cfg.extra.insert("job.cpu_burst".to_owned(), serde_json::json!(false));
        cfg.extra.insert("job.cpu_quota_percent_per_core".to_owned(), serde_json::json!(u64::MAX));
        cfg.extra.insert("job.cpu_weight_per_core".to_owned(), serde_json::json!(u64::MAX));
        let nr = NodeRunnerConfig::from_fab_config(&cfg);
        let exec = NodeRunnerExecutor::from_fab_config(&cfg, nr, &StoreSnapshot::new("nrsat", 1, String::new()));
        assert_eq!(exec.cpu_quota_percent(u32::MAX, &CpuClaim::default()), Some(u64::MAX));
        assert_eq!(exec.cpu_share.weight(u32::MAX, &CpuClaim::default()), 10_000);
        assert_eq!(exec.cpu_share.weight(u32::MAX, &CpuClaim::of_class("p0")), 10_000);
    }

    #[cfg(target_os = "linux")]
    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = stat.rsplit_once(')')?.1.trim_start();
        after.chars().next()
    }

    #[cfg(target_os = "linux")]
    fn wait_pid_file(path: &Path) -> u32 {
        crate::testwait::until(&format!("the pid file {}", path.display()), || {
            std::fs::read_to_string(path).ok()?.trim().parse::<u32>().ok()
        })
    }

    #[cfg(target_os = "linux")]
    /// A node holds no fab program, so the channel needs none; lost, its calls dial ssh until the next sweep reopens it.
    #[test]
    fn a_node_without_fabd_serves_read_calls_and_a_lost_channel_is_noticed() {
        let dir = std::env::temp_dir().join(format!("fab-watch-node-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = NodeRunnerConfig::from_fab_config(&crate::FabConfig::for_dir(dir.join("state")));
        cfg.node_root = dir.to_string_lossy().into_owned();
        // The channel's ssh writes its pid; every ssh runs with a node's PATH.
        let pid = dir.join("channel.pid");
        cfg.ssh_cmd = vec!["/bin/sh".into(), "-c".into(), format!("for l; do :; done; case $l in *WATCHING*) echo $$ > '{}';; esac; PATH=/usr/bin:/bin exec bash -c \"$l\"", pid.display())];
        cfg.node_watch_calls = true;
        cfg.channel_timings.suspect = Duration::from_millis(200); // not zero: sweeps come sooner than it ends
        // The line drops in the middle of a call: the node's end kills what it runs and leaves.
        let call_pid = dir.join("call.pid");
        let mut node = Command::new("python3").args(["-I", "-c", include_str!("watch_server.py")]).env("FABD_LOGIN_HOME", &dir).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        let call = serde_json::json!({ "script": format!("echo $$ > '{}'; exec sleep 600", call_pid.display()), "args": [], "timeout": 600 });
        writeln!(node.stdin.as_mut().unwrap(), "CALL 1 {}", crate::base64_encode(call.to_string().as_bytes())).unwrap();
        let running = wait_pid_file(&call_pid);
        drop(node.stdin.take());
        crate::testwait::until("the node's end leaves", || node.try_wait().unwrap().is_some());
        crate::testwait::until("and its call with it", || matches!(proc_state(running), None | Some('Z')));
        let runner = NodeRunner::new(cfg);
        let read = || { let out = runner.ssh_read("n", "echo \"$1\"", &["two words"], None).unwrap(); assert_eq!((out.rc, out.stdout.as_str()), (0, "two words\n")); out.via_watch };
        let open = || crate::testwait::until("the channel is ready", || { runner.watch(&["n".to_owned()], Arc::new(|| {})); runner.watch_ready("n") });
        open();
        assert!(read(), "a read rides the channel");
        assert!(Command::new("kill").args(["-9", &wait_pid_file(&pid).to_string()]).status().unwrap().success());
        crate::testwait::until("the lost channel is seen", || !runner.watch_ready("n"));
        assert!(!read(), "and ssh answers meanwhile");
        open();
        assert!(read());
        runner.close_watches();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit13_watch_close_kills_process_group_and_reaps_leader() {
        let dir = std::env::temp_dir().join(format!("fab-watch-audit13-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let leader_file = dir.join("leader.pid");
        let grand_file = dir.join("grand.pid");
        let script = format!(
            "echo $$ > '{}'; sleep 600 & echo $! > '{}'; echo 'WATCHING calls-v1'; sleep 600", // both outlast testwait::HANG
            leader_file.display(),
            grand_file.display(),
        );
        let runner = NodeRunner::new(NodeRunnerConfig {
            compute_memory_percent: 90.0,
            cache_credit_pressure_max_pct: DEFAULT_CACHE_CREDIT_PRESSURE_MAX_PCT,
            node_root: dir.to_string_lossy().into_owned(),
            ssh_cmd: vec!["/bin/sh".into(), "-c".into(), script],
            ssh_timeout: Duration::from_secs(2),
            node_watch_calls: true,
            channel_timings: ChannelTimings::default(),
            max_probe_workers: 1,
            compute_slice: DEFAULT_COMPUTE_SLICE.to_owned(),
            docker_slice: DEFAULT_DOCKER_SLICE.to_owned(),
            browsers_dir: DEFAULT_BROWSERS_DIR.to_owned(),
            capability_probes: String::new(),
            node_min_free_gb: crate::DEFAULT_NODE_MIN_FREE_GB,
        });
        runner.watch(&["audit13-node".into()], Arc::new(|| {}));
        crate::testwait::until("the watch channel is ready", || runner.watch_ready("audit13-node"));
        let leader_pid = wait_pid_file(&leader_file);
        let grand_pid = wait_pid_file(&grand_file);

        runner.close_watches();

        let _ = crate::testwait::seen(|| {
            proc_state(leader_pid).is_none() && matches!(proc_state(grand_pid), None | Some('Z'))
        });
        let leader_state = proc_state(leader_pid);
        let grand_state = proc_state(grand_pid);
        if !matches!(grand_state, None | Some('Z')) {
            let _ = Command::new("kill").args(["-9", &grand_pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            leader_state.is_none(),
            "watch leader pid {leader_pid} was not reaped after close_watches (state={leader_state:?}, grand_state={grand_state:?})"
        );
        assert!(
            matches!(grand_state, None | Some('Z')),
            "watch grandchild pid {grand_pid} stayed alive after close_watches (state={grand_state:?})"
        );
    }
}

#[cfg(test)]
mod cargo_fetch_tests {
    use super::*;

    #[test]
    fn a_lock_file_the_job_copies_away_is_looked_at_without_the_checkouts_config() {
        let word = |script: &str| cargo_fetch_word(&["sh".into(), "-c".into(), script.into()], false, false, 4000);
        let room = "work=$(mktemp -d)\ncp rust/Cargo.lock \"$work/Cargo.lock\"\ncd \"$work\"\ncargo build --offline";
        assert_eq!(word(room).as_deref(), Some("300 . rust/Cargo.lock"));
        assert_eq!(word("cp ./Cargo.lock /tmp/x/ && cargo build --offline").as_deref(), Some("300 . ./Cargo.lock"));
        // A command that only reads the file builds in the tree, under its config.
        assert_eq!(word("cd rust && git diff rust/Cargo.lock && cargo test --offline").as_deref(), Some("300 . rust"));
        assert_eq!(word("cp ../other/Cargo.lock . && cargo build --offline").as_deref(), Some("300 ."));
    }
}

#[cfg(test)]
mod probe_gate_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn delayed_gate_uses_standing_threads_after_cached_reserve_expires() {
        let dir = std::env::temp_dir().join(format!("fab-reserve-gate-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = FabConfig::for_dir(&dir);
        let mut nr = NodeRunnerConfig::from_fab_config(&cfg);
        nr.ssh_cmd = vec!["false".into()]; // cache binding only; no remote call
        let exec = NodeRunnerExecutor::from_fab_config(&cfg, nr, &StoreSnapshot::new("reserve", 1, String::new()));
        let mut node: NodeRecord = serde_json::from_value(json!({
            "host": "box", "executor": "node-runner", "total_cores": 128, "status": "online",
            "labels": {}, "last_seen_ms": 0, "disk_total_bytes": 0, "disk_used_bytes": 0, "gc_runs": 0
        })).unwrap();
        node.extra.insert("reserve_threads".into(), json!(4));
        node.extra.insert("reserve_situational".into(), json!({"until": 32472144000_u64, "threads": 76}));
        assert!(exec.handles_node(&node));
        assert_eq!(exec.gate_args("box", true).2, "76");
        // Move the deadline in the cache without another handles_node call or inventory read.
        exec.node_reserve.lock().unwrap().get_mut("box").unwrap().0.situational.as_mut().unwrap().until = 1.0;
        assert_eq!(exec.gate_args("box", true).2, "4");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_gate_holds_each_host_to_its_cap_and_hosts_apart() {
        let gate = Arc::new(HostGate::new(2));
        let (now, most, other_ran) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let sync = Arc::new((Mutex::new((0usize, false)), Condvar::new()));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let (gate, now, most, sync) = (gate.clone(), now.clone(), most.clone(), sync.clone());
            threads.push(std::thread::spawn(move || {
                let _turn = gate.enter("build-b").unwrap();
                let n = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(n, Ordering::SeqCst);
                let (lock, cv) = &*sync;
                let mut state = lock.lock().unwrap();
                state.0 += 1;
                cv.notify_all();
                while !state.1 {
                    state = cv.wait(state).unwrap();
                }
                drop(state);
                now.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        {
            let (lock, cv) = &*sync;
            let (state, _) = cv
                .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(5), |s| s.0 < 2)
                .unwrap();
            assert_eq!(state.0, 2, "two turns must fill build-b while others wait");
        }
        { let _turn = gate.enter("build-a").unwrap(); other_ran.fetch_add(1, Ordering::SeqCst); }   // another host never waits on build-b
        {
            let (lock, cv) = &*sync;
            lock.lock().unwrap().1 = true;
            cv.notify_all();
        }
        for t in threads { t.join().unwrap(); }
        assert_eq!((most.load(Ordering::SeqCst), other_ran.load(Ordering::SeqCst)), (2, 1));
        assert!(gate.open.lock().unwrap().is_empty(), "every turn left");
    }

    #[test]
    fn short_calls_ride_one_shared_master_per_node_long_sessions_and_off_settings_do_not() {
        let own: Vec<String> = ["ssh", "-o", "ConnectTimeout=10", "-F", "/s/ssh_config"].map(String::from).to_vec();
        let dir = Path::new("/srv/fab/state/run/ssh");
        let shared = shared_dial(&own, Some(dir), 60);
        assert_eq!(shared[..7], ["ssh", "-o", "ControlMaster=auto", "-o", "ControlPath=/srv/fab/state/run/ssh/%C", "-o", "ControlPersist=60"].map(String::from));
        assert_eq!(shared[7..], own[1..], "the configured argv follows, whole");
        assert_eq!(shared_dial(&own, Some(dir), 0), own, "0 rides no master");
        assert_eq!(shared_dial(&own, None, 60), own, "no control directory, no master");
        let long = PathBuf::from(format!("/tmp/{}/run/ssh", "x".repeat(SSH_CONTROL_DIR_BYTES)));
        assert_eq!(shared_dial(&own, Some(&long), 60), own, "a socket path past sun_path rides no master");
        let mine: Vec<String> = ["ssh", "-o", "ControlMaster=no"].map(String::from).to_vec();
        assert!(!shared_dial(&mine, Some(dir), 60).iter().any(|a| a == "ControlMaster=auto"), "a configured ControlMaster stands");
        assert!(shared_dial(&[], Some(dir), 60).is_empty());
    }

    #[test]
    fn a_handshake_refusal_is_asked_again_a_timeout_or_unreachable_node_is_not() {
        for refused in ["kex_exchange_identification: read: Connection reset by peer", "Connection closed by 192.0.2.7 port 22", "", "ssh_exchange_identification: Connection closed by remote host"] {
            assert!(ssh_refused_at_handshake(refused), "{refused:?}");
        }
        for dead in ["ssh: connect to host build-c port 22: Connection timed out", "ssh: connect to host build-c port 22: No route to host", "Permission denied (publickey)."] {
            assert!(!ssh_refused_at_handshake(dead), "{dead:?}");
        }
    }
}

#[cfg(test)]
mod input_tar_audit_tests {
    use super::*;

    fn tar_header(name: &[u8], typeflag: u8, size: u64, linkname: &[u8]) -> [u8; 512] {
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let sz = format!("{size:011o}\0");
        hdr[124..136].copy_from_slice(sz.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = typeflag;
        hdr[157..157 + linkname.len()].copy_from_slice(linkname);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let chk = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(chk.as_bytes());
        hdr
    }

    fn push_padded(buf: &mut Vec<u8>, payload: &[u8]) {
        buf.extend_from_slice(payload);
        let pad = (512 - (payload.len() % 512)) % 512;
        if pad > 0 {
            buf.extend_from_slice(&[0u8; 512][..pad]);
        }
    }

    fn pax_record(key: &[u8], val: &[u8]) -> Vec<u8> {
        let mut tail = Vec::with_capacity(key.len() + val.len() + 3);
        tail.push(b' ');
        tail.extend_from_slice(key);
        tail.push(b'=');
        tail.extend_from_slice(val);
        tail.push(b'\n');
        let mut total = tail.len() + 1;
        loop {
            let digits = total.to_string();
            if digits.len() + tail.len() == total {
                let mut out = digits.into_bytes();
                out.extend_from_slice(&tail);
                return out;
            }
            total = digits.len() + tail.len();
        }
    }

    fn write_temp_tar(tag: &str, bytes: &[u8]) -> (PathBuf, String) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "fab-nr-tar-audit-{tag}-{}-{seq}.tar",
            std::process::id(),
        ));
        fs::write(&path, bytes).expect("write temp tar");
        (path, sha256_hex(bytes))
    }

    #[test]
    fn pax_record_length_overflow_returns_bad_request_without_panicking() {
        let overflow_len = usize::MAX.to_string();
        let mut data = b"6 a=b\n".to_vec();
        data.extend_from_slice(overflow_len.as_bytes());
        data.extend_from_slice(b" c=d\n");
        let err = parse_pax_records(&data).expect_err("overflowing PAX rec_len must fail closed");
        assert_eq!(err.code, ErrorCode::BadRequest);
    }

    #[test]
    fn validate_tar_rejects_non_utf8_pax_and_conflicting_gnu_long_overrides() {
        // 1. Non-UTF-8 PAX linkpath escaping DATA must fail closed, never fall back to benign ustar linkname.
        let bad_pax = pax_record(b"linkpath", b"/outside/secret\xff");
        let mut tar1 = Vec::new();
        tar1.extend_from_slice(&tar_header(b"PaxHeader", b'x', bad_pax.len() as u64, b""));
        push_padded(&mut tar1, &bad_pax);
        tar1.extend_from_slice(&tar_header(b"evillink", b'2', 0, b"safe.txt"));
        tar1.extend_from_slice(&[0u8; 1024]);
        let (path1, dig1) = write_temp_tar("nonutf8-pax", &tar1);
        let res1 = validate_tar_and_digest(&path1, &dig1);
        let _ = fs::remove_file(&path1);
        let err1 = res1.expect_err("non-UTF-8 PAX linkpath must be rejected");
        assert_eq!(err1.code, ErrorCode::BadRequest);

        // 2. PAX escaping linkpath paired with a benign GNU K longlink must be rejected in either order
        //    (GNU tar gives PAX precedence over GNU K, so validating GNU K alone lets the escape through).
        let esc_pax = pax_record(b"linkpath", b"/outside/secret");
        let gnu_k = b"safe.txt\0";
        for (tag, pax_first) in [("pax-then-gnuk", true), ("gnuk-then-pax", false)] {
            let mut tar = Vec::new();
            if pax_first {
                tar.extend_from_slice(&tar_header(b"PaxHeader", b'x', esc_pax.len() as u64, b""));
                push_padded(&mut tar, &esc_pax);
                tar.extend_from_slice(&tar_header(b"././@LongLink", b'K', gnu_k.len() as u64, b""));
                push_padded(&mut tar, gnu_k);
            } else {
                tar.extend_from_slice(&tar_header(b"././@LongLink", b'K', gnu_k.len() as u64, b""));
                push_padded(&mut tar, gnu_k);
                tar.extend_from_slice(&tar_header(b"PaxHeader", b'x', esc_pax.len() as u64, b""));
                push_padded(&mut tar, &esc_pax);
            }
            tar.extend_from_slice(&tar_header(b"evillink", b'2', 0, b"safe.txt"));
            tar.extend_from_slice(&[0u8; 1024]);
            let (path, dig) = write_temp_tar(tag, &tar);
            let res = validate_tar_and_digest(&path, &dig);
            let _ = fs::remove_file(&path);
            let err = res.expect_err("conflicting PAX linkpath and GNU K longlink must be rejected");
            assert_eq!(err.code, ErrorCode::BadRequest);
        }

        // 3. Same precedence mismatch on path: PAX escaping path + benign GNU L longname must be rejected.
        let esc_path_pax = pax_record(b"path", b"../../escape.txt");
        let gnu_l = b"safe.txt\0";
        let mut tar3 = Vec::new();
        tar3.extend_from_slice(&tar_header(b"PaxHeader", b'x', esc_path_pax.len() as u64, b""));
        push_padded(&mut tar3, &esc_path_pax);
        tar3.extend_from_slice(&tar_header(b"././@LongLink", b'L', gnu_l.len() as u64, b""));
        push_padded(&mut tar3, gnu_l);
        tar3.extend_from_slice(&tar_header(b"safe.txt", b'0', 0, b""));
        tar3.extend_from_slice(&[0u8; 1024]);
        let (path3, dig3) = write_temp_tar("pax-path-gnul", &tar3);
        let res3 = validate_tar_and_digest(&path3, &dig3);
        let _ = fs::remove_file(&path3);
        let err3 = res3.expect_err("conflicting PAX path and GNU L longname must be rejected");
        assert_eq!(err3.code, ErrorCode::BadRequest);
    }

    #[test]
    fn parse_tar_octal_rejects_base256_overflow_and_negative_sign_bit() {
        // Base-256 value 2^80 exceeds u64::MAX; checked_shl(8) silently truncated high bytes to 0.
        let mut overflow = [0u8; 12];
        overflow[0] = 0x80;
        overflow[1] = 0x01;
        let err_ov = parse_tar_octal(&overflow).expect_err("base-256 size > u64::MAX must overflow");
        assert_eq!(err_ov.code, ErrorCode::BadRequest);

        // GNU tar base-256 uses bit 6 (0x40) as the two's-complement sign bit (0xc0..=0xff are negative).
        let mut neg = [0u8; 12];
        neg[0] = 0xc0;
        neg[11] = 0x01;
        let err_neg = parse_tar_octal(&neg).expect_err("negative base-256 size with sign bit 0x40 must fail");
        assert_eq!(err_neg.code, ErrorCode::BadRequest);

        // Valid large base-256 size (e.g. 1 << 33 as emitted by write_blob_tar_header) still parses cleanly.
        let mut ok_large = [0u8; 12];
        ok_large[0] = 0x80;
        ok_large[4..12].copy_from_slice(&(1u64 << 33).to_be_bytes());
        assert_eq!(parse_tar_octal(&ok_large).expect("valid 8 GiB base-256"), 1u64 << 33);
    }
}

#[cfg(test)]
mod hot_io_tests {
    use super::*;
    use crate::probe::{attempt_write_io, remote_outcome, ProbeOutcome};
    use std::os::unix::fs::symlink;

    #[test]
    fn hot_io_probes_match_the_partition_parent_and_only_its_scope_writes() {
        let root = std::env::temp_dir().join(format!("fleetd-hot-io-{}-{}", std::process::id(), now_ms()));
        fs::create_dir(&root).unwrap();
        let logs = root.join("home/fab/logs");
        let cg = root.join("fab-att.scope");
        let sys = root.join("sys");
        let block = sys.join("dev/block");
        let disk = sys.join("devices/nvme0n1");
        let part = disk.join("nvme0n1p2");
        let proc = root.join("proc");
        for dir in [&logs, &block, &part, &proc.join("sys/kernel/random"), &root.join("hot")] {
            fs::create_dir_all(dir).unwrap();
        }
        symlink(&part, block.join("259:2")).unwrap();
        symlink(&disk, block.join("259:0")).unwrap();
        fs::write(part.join("partition"), "2\n").unwrap();
        fs::write(disk.join("dev"), "259:0\n").unwrap();
        fs::write(proc.join("uptime"), "123.08 901.00\n").unwrap();
        fs::write(proc.join("sys/kernel/random/boot_id"), "boot-test\n").unwrap();
        // The scope appears after the launcher's first systemctl show returned empty.
        let (_, launch) = REMOTE_RUN_SH.split_once("  CG=$(systemctl --user show -p ControlGroup").unwrap();
        let (lookup, _) = launch.split_once("\nelse\n  # No user systemd").unwrap();
        let setup = r#"systemctl() { :; }; _gh_dir() { printf '%s' "$R"; }
ATT=att; UNIT=fab-att; US=fab.slice
  CG=$(systemctl --user show -p ControlGroup"#;
        let status = Command::new("bash").args(["-uc", &format!("{setup}{lookup}\n:")])
            .env_clear().env("R", &root).env("_LOG", &logs).status().unwrap();
        assert!(status.success());
        assert_eq!(read_regular(&logs.join("att.cgroup")).unwrap(), format!("{}\n", cg.display()).as_bytes());
        fs::create_dir(&cg).unwrap();
        fs::write(cg.join("cpu.stat"), "usage_usec 42\n").unwrap();
        let io = cg.join("io.stat");
        fs::write(&io, "259:2 wbytes=81\n259:0 rios=0 wbytes=9007199254740995 rbytes=2\n8:0 wbytes=82\n").unwrap();
        let run = |script: &str, dev: &str, mount: &str| {
            let standins = r#"
stat() {
  [[ $1 == -Lc && $3 == -- ]] || return 1
  if [[ $2 == %Hd:%Ld && $4 == "$R/hot" ]]; then printf '%s\n' "$DEV"
  elif [[ $2 == %Hr:%Lr && $4 == /dev/nvme0n1p2 ]]; then printf '259:2\n'
  else return 1; fi
}
findmnt() { [[ $* == "-nrv -o FSTYPE,SOURCE -T $R/hot" && -n $MOUNT ]] && printf '%s\n' "$MOUNT"; }
test() { if [[ $1 == -b ]]; then [[ $2 == /dev/nvme0n1p2 ]]; else builtin test "$@"; fi; }
df() { printf 'header\nfixture 10 8 2 80%% /\n'; }
cat() { case $1 in /proc/sys/kernel/random/boot_id) command cat "$FABD_PROC_ROOT/sys/kernel/random/boot_id";; /proc/loadavg) printf '0 0 0 1/1 1\n';; esac; }
"#;
            let out = Command::new("bash").args(["-uc", &format!("{standins}{script}"), "probe", "att"])
                .env_clear().env("PATH", "/usr/bin:/bin").env("HOME", root.join("home")).env("R", &root).env("DEV", dev).env("MOUNT", mount)
                .env("FABD_PROC_ROOT", &proc).env("FABD_SYS_ROOT", &sys).env("FABD_CGROUP_ROOT", &cg)
                .env("FABD_PRESSURE_ROOT", proc.join("pressure")).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let probe = |dev: &str| {
            let out = SshOutput { rc: 0, stdout: run(PROBE_SH, dev, ""), stderr: String::new(), via_watch: false };
            let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(out)), 1, 1000, 0.0) else { panic!() };
            assert_eq!(a.hot_disk_bytes, Some((10240, 2048)));
            a.hot_io
        };
        let observe = || {
            let out = run(&remote_observe_sh(), "259:2", "");
            assert_eq!(out.lines().next(), Some("OBS 0 42 - - - - - - - room - -"));
            attempt_write_io(&out)
        };
        assert_eq!(probe("259:2"), Some(crate::write_rate::DeviceSample {
            device: "259:0".into(), boot: "boot-test".into(), time_ms: 123080,
        }));
        assert_eq!(observe(), Some(crate::write_rate::AttemptSample {
            device: "259:0".into(), boot: "boot-test".into(), time_ms: 123080, bytes: 9007199254740995,
        }));
        // Check the wire tags on both entry points, including absence of extra charges.
        let check = |dev: &str, mount: &str, node: &str, attempt: &str| {
            for (script, want) in [(PROBE_SH, node), (remote_observe_sh().as_str(), attempt)] {
                let out = run(script, dev, mount);
                let tags = out.lines().filter(|s| s.starts_with("hot_io") || s.starts_with("write_io")).collect::<Vec<_>>();
                assert_eq!(tags, want.lines().collect::<Vec<_>>(), "{dev} {mount}: {out}");
            }
        };
        let node = "hot_io 259:0 123080";
        let attempt = "write_io 259:0 boot-test 123080 9007199254740995";
        check("0:0", "ext4 /dev/nvme0n1p2", node, attempt);
        check("0:0", "tmpfs tmpfs", "hot_io_memory 1", "");
        for mount in ["", "overlay overlay", "ext4 /dev/../bad", "tmpfs tmpfs\next4 /dev/nvme0n1p2"] {
            check("0:0", mount, "", "");
        }
        let btrfs = sys.join("fs/btrfs/fixture");
        let source = "btrfs /dev/nvme0n1p2";
        fs::create_dir_all(btrfs.join("devices")).unwrap();
        fs::create_dir_all(btrfs.join("devinfo/1")).unwrap();
        symlink(&part, btrfs.join("devices/nvme0n1p2")).unwrap();
        check("0:42", source, node, attempt);
        fs::create_dir(btrfs.join("devinfo/2")).unwrap();
        check("0:0", source, "", ""); // degraded, second device missing
        symlink(&disk, btrfs.join("devices/nvme0n1")).unwrap();
        check("0:42", source, "", "");
        assert_eq!(probe("0:42"), None);
        for bad in ["8:0 wbytes=1\n", "259:0 rbytes=1\n", "259:0 wbytes=bad\n", "259:0 wbytes=1 wbytes=2\n"] {
            fs::write(&io, bad).unwrap();
            assert_eq!(observe(), None, "{bad}");
        }
        fs::write(&io, "259:0 wbytes=0\n").unwrap();
        assert_eq!(observe().unwrap().bytes, 0);
        fs::write(proc.join("uptime"), "invalid\n").unwrap();
        assert_eq!(observe(), None);
        assert_eq!(probe("259:2"), None);
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod observe_unmetered_tests {
    use super::*;

    /// What fab opens in a directory a job may write is that directory's own file, or nothing: no link, at the end of the name
    /// or on the way, hands it another. A slot's plan is held to the slot the same way before anything of it is removed.
    #[test]
    fn a_file_is_opened_and_a_unit_removed_only_inside_its_own_directory() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("fleetd-fab-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["room/sub", "outside/build/pkg/0123456789abcdef", "slot/debug/build/pkg/0123456789abcdef"] { std::fs::create_dir_all(root.join(d)).unwrap(); }
        std::fs::write(root.join("room/sub/own"), "own\n").unwrap();
        std::fs::write(root.join("outside/secret"), "secret\n").unwrap();
        symlink(root.join("outside/secret"), root.join("room/link")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(root.join("room/pipe")).status().unwrap().success());
        symlink(root.join("outside"), root.join("room/dir")).unwrap();
        symlink(root.join("room"), root.join("linked-room")).unwrap();
        symlink(root.join("outside"), root.join("slot/release")).unwrap();
        let sh = |script: &str| {
            let out = std::process::Command::new("bash").args(["-c", script]).current_dir(&root).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        for (name, dir, want) in [("room/sub/own", "room", "own"), ("linked-room/sub/own", "linked-room", "own"), ("room/link", "room", "refused"),
            ("room/dir/secret", "room", "refused"), ("room/none", "room", "refused"), ("room/sub", "room", "refused"), ("room/pipe", "room", "refused"), ("outside/secret", "room", "refused")] {
            assert_eq!(sh(&format!("{}timeout 20 bash -c \"$(declare -f _fab_read); _fab_read {name} {dir} || echo refused\"", fab_read_sh!())), want, "{name} in {dir}");
        }
        for (unit, went) in [("release/build/pkg/0123456789abcdef", false), ("debug/build/pkg/0123456789abcdef", true)] {
            std::fs::write(root.join("plan"), format!("# one unit\n{unit}/fingerprint\n{unit}\n")).unwrap();
            let said = sh(&format!("{SLOT_SWEEP_SH}_sw_apply {r}/slot {r}/plan && echo removed || echo refused", r = root.display()));
            assert_eq!((said.as_str(), root.join("slot").join(unit).exists()), (if went { "removed" } else { "refused" }, !went), "{unit}");
        }
        // A symlinked slot itself is never planned or applied through.
        std::fs::create_dir_all(root.join("victim/debug/build/pkg/0123456789abcdef/fingerprint")).unwrap();
        symlink(root.join("victim"), root.join("linked-slot")).unwrap();
        std::fs::write(root.join("plan"), "# one unit\ndebug/build/pkg/0123456789abcdef/fingerprint\ndebug/build/pkg/0123456789abcdef\n").unwrap();
        let said = sh(&format!("{SLOT_SWEEP_SH}_sw_apply {r}/linked-slot {r}/plan && echo removed || echo refused", r = root.display()));
        assert_eq!((said.as_str(), root.join("victim/debug/build/pkg/0123456789abcdef").exists()), ("refused", true), "symlinked slot");
        let plan_said = sh(&format!("{SLOT_SWEEP_SH}_sw_plan {r}/linked-slot 0 1 2 5 {r}/lplan && echo ok || cat {r}/lplan", r = root.display()));
        assert!(plan_said.contains("slot is not a directory"), "{plan_said}");
        // _SW_AWK never opens a symlink or FIFO planted at fingerprint/<name>.
        let fp = root.join("fpslot/debug/build/evil/0123456789abcdef/fingerprint");
        std::fs::create_dir_all(&fp).unwrap();
        std::fs::write(fp.join("evil.json"), r#"{"rustc":1,"profile":1,"target":1,"deps":[]}"#).unwrap();
        std::fs::write(root.join("outside/hash"), "0123456789abcdef\n").unwrap();
        symlink(root.join("outside/hash"), fp.join("evil")).unwrap();
        let fp_link = sh(&format!("{SLOT_SWEEP_SH}_sw_plan {r}/fpslot 0 1 2 5 {r}/fplan; cat {r}/fplan", r = root.display()));
        assert!(fp_link.contains("unknown packages 1"), "symlink fingerprint/evil must be marked unknown: {fp_link}");
        std::fs::remove_file(fp.join("evil")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(fp.join("evil")).status().unwrap().success());
        let fp_fifo = sh(&format!("{SLOT_SWEEP_SH}_sw_plan {r}/fpslot 0 1 2 2 {r}/fplan; cat {r}/fplan", r = root.display()));
        assert!(fp_fifo.contains("unknown packages 1") && !fp_fifo.contains("did not finish"), "FIFO fingerprint/evil must not block: {fp_fifo}");
        // _fab_links_said reads link-waits through _fab_read, never following a link or blocking on a FIFO.
        std::fs::write(root.join("outside/waits"), "500000 1\n").unwrap();
        symlink(root.join("outside/waits"), root.join("room/link-waits")).unwrap();
        let lw = sh(&format!("{}{LINK_SLOTS_SH}SCRATCH={r}/room FAB_LINK_SLOTS='2 60 100' _fab_links_said", fab_read_sh!(), r = root.display()));
        assert!(lw.is_empty(), "symlinked link-waits must be refused: {lw}");
        std::fs::remove_file(root.join("room/link-waits")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(root.join("room/link-waits")).status().unwrap().success());
        let lw_fifo = sh(&format!("{}{LINK_SLOTS_SH}SCRATCH={r}/room FAB_LINK_SLOTS='2 60 100' _fab_links_said", fab_read_sh!(), r = root.display()));
        assert!(lw_fifo.is_empty(), "FIFO link-waits must not block: {lw_fifo}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A job says in its room's `expect` how long it will be silent. Both readers of it, the lookup and the observe probe, take
    /// the room's own regular file and nothing else, and neither waits on what stands there instead.
    #[test]
    fn an_expect_that_is_not_the_rooms_own_file_says_nothing() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-expect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (logs, cg, room) = (root.join("home/fab/logs"), root.join("cg"), root.join("hot/jobs/att_e"));
        for d in [&logs, &cg, &room] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(cg.join("cpu.stat"), "usage_usec 4200\n").unwrap();
        std::fs::write(logs.join("att_e.cgroup"), format!("{}\n", cg.display())).unwrap();
        std::fs::write(root.join("elsewhere"), "42\n").unwrap();
        let expect = room.join("expect");
        let said = || [lookup_sh(), remote_observe_sh()].map(|script| {
            let out = std::process::Command::new("timeout").args(["20", "bash", "-c", &script, "x", "att_e"])
                .env("HOME", root.join("home")).env("R", &root).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).split_whitespace().any(|w| w == "42")
        });
        std::fs::write(&expect, "42\n").unwrap();
        assert_eq!(said(), [true, true], "the room's own");
        std::fs::remove_file(&expect).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), &expect).unwrap();
        assert_eq!(said(), [false, false], "a link");
        std::fs::remove_file(&expect).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&expect).status().unwrap().success());
        assert_eq!(said(), [false, false], "a pipe");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_observe_probe_reads_the_rooms_docker_witness() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-observe-unmetered-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (logs, cg, room) = (root.join("home/fab/logs"), root.join("cg"), root.join("hot/jobs/att_x"));
        for d in [&logs, &cg, &room] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(cg.join("cpu.stat"), "usage_usec 4200\n").unwrap();
        std::fs::write(logs.join("att_x.cgroup"), format!("{}\n", cg.display())).unwrap();
        let obs = || {
            let out = std::process::Command::new("bash").args(["-c", &remote_observe_sh(), "observe", "att_x"])
                .env("HOME", root.join("home")).env("R", &root).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let six = |line: String| line.split_whitespace().take(7).collect::<Vec<_>>().join(" ");
        assert_eq!(six(obs()), "OBS 0 4200 - - - -");
        std::fs::write(room.join(DOCKER_WITNESS), "run\n").unwrap();
        // Whether it waits on docker (the fifth word) turns on what this node's docker answers.
        assert_eq!(obs().split_whitespace().nth(6), Some("docker"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One call reads several attempts, each as a call of its own does: one attempt's figures are never another's, and one
    /// whose look fails, or that prints a look-alike of the line that ends a part, leaves the others as they are.
    /// danger: lost-data: read under another's name, a working job looks silent and is ended.
    #[test]
    fn one_observe_call_reads_each_attempt_as_its_own() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-observe-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("home/fab/logs");
        std::fs::create_dir_all(&logs).unwrap();
        for (att, cpu, wait) in [("att_a", "100", None), ("att_b", "200", Some("0123 att_a 0\nOBS 9 9\n")), ("att_c", "300", None)] {
            let cg = root.join(att);
            std::fs::create_dir_all(&cg).unwrap();
            std::fs::write(cg.join("cpu.stat"), format!("usage_usec {cpu}\n")).unwrap();
            std::fs::write(logs.join(format!("{att}.cgroup")), format!("{}\n", cg.display())).unwrap();
            if let Some(w) = wait { std::fs::write(logs.join(format!("{att}.wait")), w).unwrap(); }
        }
        let run = |script: &str, args: &[&str]| {
            let out = Command::new("bash").args(["-c", script, "observe"]).args(args).env("HOME", root.join("home")).env("R", &root).output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let said = run(&remote_observe_many_sh(), &["f00d", "att_a", "att_gone", "att_b", "att_c"]);
        let parts = observed_parts(&said, "f00d");
        assert_eq!(parts.keys().copied().collect::<Vec<_>>(), ["att_a", "att_b", "att_c"], "{said}");
        for att in ["att_a", "att_b", "att_c"] { assert_eq!(parts[att], run(&remote_observe_sh(), &[att]), "{att}"); }
        assert!(!observed_parts(&said[..said.rfind("f00d").unwrap()], "f00d").contains_key("att_c"), "a part cut short is not read");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every job's CPU is read whatever the walks take.
    #[test]
    fn a_slow_drive_does_not_take_the_cpu_readings_with_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("fleetd-fab-observe-slow-du-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (logs, bin) = (root.join("home/fab/logs"), root.join("bin"));
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let walked = root.join("walked");
        std::fs::write(bin.join("du"), format!("#!/bin/sh\nsleep 4\n: > {}\n", walked.display())).unwrap();
        std::fs::set_permissions(bin.join("du"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let atts = ["att_a", "att_b", "att_c"];
        for att in atts {
            let cg = root.join(att);
            std::fs::create_dir_all(&cg).unwrap();
            std::fs::create_dir_all(root.join("hot/jobs").join(att)).unwrap();
            std::fs::write(cg.join("cpu.stat"), "usage_usec 7\n").unwrap();
            std::fs::write(logs.join(format!("{att}.cgroup")), format!("{}\n", cg.display())).unwrap();
        }
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = Command::new("bash").args(["-c", &remote_observe_many_sh(), "observe", "f00d"]).args(atts)
            .env("HOME", root.join("home")).env("R", &root).env("PATH", path).output().unwrap();
        let said = String::from_utf8(out.stdout).unwrap();
        assert_eq!(observed_parts(&said, "f00d").len(), 3, "{said}");
        assert!(!walked.exists(), "the call answered before the first walk ended");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The probe tells each from a hang: it reads the containers' CPU, and names a wait on another's lock or a declared
    /// service. A job that waits for a lock of its own still reads as quiet.
    #[test]
    fn the_observe_probe_tells_a_wait_from_a_hang() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-observe-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (logs, cg, room, bin) = (root.join("home/fab/logs"), root.join("cg"), root.join("hot/jobs/att_q"), root.join("bin"));
        for d in [&logs, &cg, &room, &bin] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(cg.join("cpu.stat"), "usage_usec 4200\n").unwrap();
        std::fs::write(logs.join("att_q.cgroup"), format!("{}\n", cg.display())).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let look = || {
            let out = std::process::Command::new("bash").args(["-c", &remote_observe_sh(), "observe", "att_q"])
                .env("HOME", root.join("home")).env("R", &root).env("PATH", &path).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            (said.split_whitespace().nth(4).unwrap_or("").to_owned(), observed_bytes(&said, "boxcpu-v1 "), said.split_whitespace().nth(6) == Some("docker"))
        };
        let procs = |pids: &[u32]| std::fs::write(cg.join("cgroup.procs"), pids.iter().map(|p| format!("{p}\n")).collect::<String>()).unwrap();
        let me = std::process::id();

        let held = fleetd_infra::fs::LockGuard::try_exclusive(&root.join("held")).unwrap();
        let mut waiter = std::process::Command::new(concat!("fl", "ock")).arg(root.join("held")).arg("true").spawn().unwrap();
        procs(&[waiter.id()]);
        crate::testwait::until("a wait on another's lock read as one", || look() == ("file-lock".to_owned(), None, false));
        procs(&[waiter.id(), me]);
        assert_eq!(look(), ("-".to_owned(), None, false), "its own lock");
        drop(held);
        waiter.wait().unwrap();

        std::fs::write(room.join("expect"), "service\n").unwrap();
        assert_eq!(look().0, "service");
        std::fs::remove_file(room.join("expect")).unwrap();

        std::fs::write(room.join(DOCKER_WITNESS), "run\n").unwrap();
        let docker = |body: &str| {
            std::fs::write(bin.join("docker"), format!("#!/bin/bash\n{body}\n")).unwrap();
            assert!(std::process::Command::new("chmod").arg("755").arg(bin.join("docker")).status().unwrap().success());
        };
        docker("exit 1");
        assert_eq!(look(), ("docker".to_owned(), None, true), "containers that could not be read are no evidence of a hang");
        docker(&format!("case $1 in ps) echo c1;; inspect) echo {me};; esac"));
        let (wait, cpu, missed) = look();
        assert!(wait == "-" && cpu.is_some_and(|c| c > 0) && !missed, "a container's CPU is read, and is all the job's reading missed: {wait} {cpu:?} {missed}");
        std::fs::write(room.join(DOCKER_WITNESS), "run\nbuild\n").unwrap();
        assert!(look().2, "an image is built outside every container that is read");

        // A build's container carries no label: the job's own build client is what says one is under way.
        docker("case $1 in ps) ;; esac");
        let client = root.join("proc/77");
        std::fs::create_dir_all(&client).unwrap();
        procs(&[77]);
        // Absolute paths and standalone Compose need not have called the PATH shim even once.
        let commands = [(&["/usr/bin/docker", "build", "."][..], "docker-build"),
            (&["docker-compose", "-f", "c.yml", "build"], "docker-build"),
            (&["docker-buildx", "--builder", "local", "bake"], "docker-build"),
            (&["docker", "exec", "c1", "make", "build"], "-"),
            (&["/usr/libexec/docker/cli-plugins/docker-buildx", "buildx", "build", "-q"], "docker-build"),
            (&["docker-compose", "compose", "-f", "c.yml", "build"], "docker-build"),
            (&["docker", "buildx", "--builder", "local", "build", "."], "docker-build"),
            (&["docker-buildx", "buildx", "--builder", "local", "bake"], "docker-build"),
            (&["docker", "--context", "local", "build", "."], "docker-build"),
            (&["docker", "--context", "build", "ps"], "-"),
            (&["docker-compose", "compose", "-f", "build", "up"], "-"),
            (&["docker-compose", "compose", "up", "--build"], "-"),
        ];
        for witnessed in [true, false] {
            if !witnessed { std::fs::remove_file(room.join(DOCKER_WITNESS)).unwrap(); }
            for (argv, waits) in commands {
                let comm = argv[0].rsplit('/').next().unwrap();
                std::fs::write(client.join("comm"), format!("{comm}\n")).unwrap();
                std::fs::write(client.join("cmdline"), argv.iter().map(|a| format!("{a}\0")).collect::<String>()).unwrap();
                let out = std::process::Command::new("bash").args(["-c", &remote_observe_sh(), "observe", "att_q"])
                    .env("HOME", root.join("home")).env("R", &root).env("PATH", &path).env("FABD_PROC_ROOT", root.join("proc")).output().unwrap();
                assert_eq!(String::from_utf8_lossy(&out.stdout).split_whitespace().nth(4), Some(waits), "{argv:?}, witness={witnessed}");
                if !witnessed { assert_eq!(observed_bytes(&String::from_utf8_lossy(&out.stdout), "boxcpu-v1 "), None); }
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_quiet_drive_cannot_hide_another_containers_writes() {
        let cfg = FabConfig::for_dir(std::env::temp_dir().join("fleetd-fab-boxio-watch"));
        let exec = NodeRunnerExecutor::from_fab_config(&cfg, NodeRunnerConfig::from_fab_config(&cfg), &StoreSnapshot::new("watch", 1, String::new()));
        let sample = |bytes| {
            let said = format!("OBS 0 0 - - - - - - - - - -\nboxio-v1 2 0 8:1:a:0:1073741824,8:2:b:0:{bytes}\n");
            exec.observation("att_io", 0, &said).unwrap().box_written_bytes
        };
        assert_ne!(sample(0), sample(20 << 20), "20 MiB of work on the second drive");
    }

    #[test]
    fn the_observe_probe_reports_the_room_and_its_target_written() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-observe-written-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (logs, cg, room, slot) = (root.join("home/fab/logs"), root.join("cg"), root.join("hot/jobs/att_w"), root.join("hot/target/r.1"));
        for d in [&logs, &cg, &slot] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(cg.join("cpu.stat"), "usage_usec 7\n").unwrap();
        std::fs::write(logs.join("att_w.cgroup"), format!("{}\n", cg.display())).unwrap();
        let obs = || {
            let out = std::process::Command::new("bash").args(["-c", &remote_observe_sh(), "observe", "att_w"])
                .env("HOME", root.join("home")).env("R", &root).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let disk = |line: &str| DiskObservation::parse(&mut line.split_whitespace().skip(7));
        assert_eq!(disk(&obs()), None, "no room, no reading: {}", obs());
        assert_eq!(observed_bytes(&obs(), "tmpused-v1 "), None, "no memory reading, no RAM tmp reading");
        std::fs::write(cg.join("memory.current"), "9000\n").unwrap();
        std::fs::write(cg.join("memory.stat"), "anon 1\nfile 8192\nshmem 8000\n").unwrap();
        std::fs::write(logs.join("att_w.tmpuse"), "6000 4096\n").unwrap();
        assert_eq!(observed_bytes(&obs(), "tmpused-v1 "), Some(4096), "the tmp as its sampler last read it, not the scope's shmem: {}", obs());
        std::fs::write(logs.join("att_w.tmpuse"), "6000 8192 0\n").unwrap();
        assert_eq!(observed_bytes(&obs(), "tmpused-v1 "), None, "an ended run's record is no live reading: {}", obs());
        std::fs::create_dir_all(&room).unwrap();
        std::fs::write(room.join("a"), vec![1u8; 2 << 20]).unwrap();
        std::fs::write(slot.join("b"), vec![1u8; 3 << 20]).unwrap();
        std::fs::write(logs.join("att_w.target"), format!("{}\n", slot.display())).unwrap();
        std::fs::write(logs.join("att_w.lease"), "1 1234\n").unwrap();
        let first = disk(&obs()).expect("a reading");
        assert!(first.room_bytes >= 2 << 20 && first.target_bytes.is_some_and(|t| t >= 3 << 20), "{first:?}");
        assert_eq!((first.target_kind.as_str(), first.lease_bytes, first.target.clone()), ("slot", Some(1234), Some(slot.display().to_string())));
        assert!(first.age_s <= 1, "a fresh sample: {first:?}");
        std::fs::write(room.join("c"), vec![1u8; 4 << 20]).unwrap();
        let again = disk(&obs()).expect("a reading");
        assert_eq!((again.room_bytes, again.target_bytes), (first.room_bytes, first.target_bytes), "one du per WRITTEN_EVERY_S: the cached reading stands");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod exit_cost_tests {
    use super::*;

    /// A word of fab's that the run script does not name would reach no script: its RAM tmp or its cache would be silently off.
    #[test]
    fn the_run_script_exports_every_word_of_fabs() {
        assert!(REMOTE_RUN_SH.contains(&format!("in {}) export", FAB_WORDS.join("|"))), "{FAB_WORDS:?}");
    }

    #[test]
    fn a_job_with_no_shared_base_says_no_shell_error_at_exit() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-cbg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("hot/target")).unwrap();
        // The node's own function text, whole, not a copy of it.
        let rest = &REMOTE_RUN_SH[REMOTE_RUN_SH.find("_cb_ram_said() {").unwrap()..];
        let said = &rest[..rest.find("\n}\n").unwrap() + 3];
        let run = |assign: &str| {
            let script = format!(
                "{said}\n_NR={}; CTK=repo; _CBFILL=0; ATT=att_g; {assign}\n_cb_ram_said 4096\n",
                shell_quote(root.to_str().unwrap()),
            );
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            (String::from_utf8_lossy(&out.stderr).into_owned(), out.status.code())
        };
        // empty, absent and "abc": no line on stderr, same exit code.
        for assign in ["_CBG=''", "", "_CBG=abc"] {
            let (err, code) = run(assign);
            assert!(err.is_empty(), "_CBG unset or {assign:?}: a shell error of fab's reached the log: {err:?}");
            assert_eq!(code, Some(0), "_CBG unset or {assign:?}: the job's exit code changed");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_exit_cost_reads_the_scope_then_systemd_and_lookup_carries_it() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-exit-cost-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (logs, cg) = (root.join("home/fab/logs"), root.join("cg/fab-att.scope"));
        for d in [&logs, &cg] { fs::create_dir_all(d).unwrap(); }
        fs::write(logs.join("att.cgroup"), format!("{}\n", cg.display())).unwrap();
        let cost = logs.join("att.cost");
        let cgstat = logs.join("att.cgstat"); // the launcher's own reading, taken inside the scope before the unit went
        let exit_cost = |unit: &str, shown: &str| {
            let _ = fs::remove_file(&cost);
            let standin = format!("systemctl() {{ [ \"$*\" = '--user show -p CPUUsageNSec --value fab-att.scope' ] && printf '%s\\n' '{shown}'; }}\n");
            let out = Command::new("bash").args(["-uc", &format!("{standin}{EXIT_COST_SH}_fab_cost \"$1\" \"$2\" \"$3\" \"${{4:-}}\""), "cost"])
                .arg(logs.join("att.cgroup")).arg(unit).arg(&cost).arg(&cgstat).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            fs::read_to_string(&cost).ok()
        };
        fs::write(cg.join("cpu.stat"), "usage_usec 1234567\nuser_usec 1000000\n").unwrap();
        assert_eq!(exit_cost("fab-att", "99000").as_deref(), Some("1234567\n"), "the scope's own counter while it is there");
        fs::remove_dir_all(&cg).unwrap();
        assert_eq!(exit_cost("fab-att", "2500000999").as_deref(), Some("2500000\n"), "the stopped scope's CPUUsageNSec, in usec");
        fs::write(&cgstat, "7654321\n").unwrap();
        assert_eq!(exit_cost("fab-att", "[not set]").as_deref(), Some("7654321\n"), "the reading taken inside the scope before the unit went");
        fs::create_dir_all(&cg).unwrap();
        fs::write(cg.join("cpu.stat"), "usage_usec 111\n").unwrap();
        assert_eq!(exit_cost("fab-att", "[not set]").as_deref(), Some("111\n"), "the scope's own counter wins over the launcher's");
        fs::remove_dir_all(&cg).unwrap();
        fs::remove_file(&cgstat).unwrap();
        assert_eq!(exit_cost("fab-att", "[not set]"), None, "nothing read writes nothing");
        assert_eq!(exit_cost("", "2500000999"), None, "no scope (no systemd-run) and no child, no read");
        let (cost_at, own_at) = (REMOTE_RUN_SH.find("\n_fab_cost \"$_LOG").unwrap(), REMOTE_RUN_SH.find("\n_own_end\n").unwrap());
        assert!(REMOTE_RUN_SH[..cost_at].ends_with("wait \"$CPID\"\nRC=$?") && cost_at < own_at, "the cost is read before the ended scope can go");

        // The run's own lines from the command's end to the monitor's stop, whose own end takes both.
        let (_, end) = REMOTE_RUN_SH.split_once("wait \"$CPID\"\nRC=$?\n").unwrap();
        let (end, _) = end.split_once("[ -n \"$MPID\" ]").unwrap();
        fs::create_dir_all(&cg).unwrap();
        fs::write(cg.join("cpu.stat"), "usage_usec 7654321\n").unwrap();
        let _ = fs::remove_file(&cost);
        let out = Command::new("bash").args(["-uc", &format!("systemctl() {{ echo '[not set]'; }}\n{EXIT_COST_SH}_own_end() {{ rm -r -- \"$CG\"; }}\n{end}")])
            .env("_LOG", &logs).env("ATT", "att").env("UNIT", "fab-att").env("CG", &cg).output().unwrap();
        assert!(out.status.success() && !cg.exists(), "the job's own end ran: {out:?}");
        assert_eq!(fs::read_to_string(&cost).ok().as_deref(), Some("7654321\n"), "a job whose own end takes its cgroup still tells its CPU");

        let _ = fs::remove_dir_all(&cg);
        let _ = fs::remove_file(&cost);
        fs::write(&cgstat, "7654321\n").unwrap();
        let out = Command::new("bash").args(["-uc", &format!("systemctl() {{ echo '[not set]'; }}\n{EXIT_COST_SH}_own_end() {{ :; }}\n{end}")])
            .env("_LOG", &logs).env("ATT", "att").env("UNIT", "fab-att").env("CG", &cg).output().unwrap();
        assert!(out.status.success(), "the end ran: {out:?}");
        assert_eq!(fs::read_to_string(&cost).ok().as_deref(), Some("7654321\n"), "the run script passes the launcher's reading to the end cost");

        fs::create_dir_all(&cg).unwrap();
        fs::write(cg.join("cpu.stat"), "usage_usec 4242\nuser_usec 4000\n").unwrap();
        fs::remove_file(&cgstat).unwrap();
        let writer = REMOTE_RUN_SH.lines().find(|l| l.ends_with("> \"$SCRATCH/.fab-launch\"")).unwrap();
        fs::write(root.join("argv"), "true\0").unwrap();
        for (f, some, full) in [("cpu", 41_000_000u64, 0u64), ("io", 12_000_000, 9_000_000), ("memory", 7, 3)] {
            fs::write(cg.join(format!("{f}.pressure")), format!("some avg10=0.00 avg60=0.00 avg300=0.00 total={some}\nfull avg10=0.00 avg60=0.00 avg300=0.00 total={full}\n")).unwrap();
        }
        // And what it moved on each block device; 7:0 is a loop device, 9:0 one whose name does not read.
        fs::write(cg.join("io.stat"), "259:0 rbytes=4096 wbytes=1048576 rios=1 wios=2 dbytes=0 dios=0\n7:0 rbytes=0 wbytes=512 rios=0 wios=1\n9:0 wbytes=8\n").unwrap();
        for (dev, name) in [("259:0", "nvme0n1"), ("7:0", "loop0")] {
            fs::create_dir_all(root.join("sys/dev/block").join(dev)).unwrap();
            fs::write(root.join("sys/dev/block").join(dev).join("uevent"), format!("MAJOR=1\nDEVNAME={name}\n")).unwrap();
        }
        let out = Command::new("bash").env("FABD_SYS_ROOT", root.join("sys")).args(["-c", &format!("{EXIT_COST_SH}_ULF=:\n{writer}\nbash \"$SCRATCH/.fab-launch\" \"$SCRATCH/argv\" \"$SCRATCH/unstarted\" '' \"$CG\" \"$CGSTAT\"")])
            .env("SCRATCH", &root).env("CG", &cg).env("CGSTAT", &cgstat).env("FAB_CGROUP_ROOT", &root).output().unwrap();
        assert!(out.status.success(), "the launcher ran: {out:?}");
        assert_eq!(fs::read_to_string(&cgstat).ok().as_deref(), Some("4242\n"), "the launcher writes its scope's reading");
        // The same day, once live: the writer wrote a bare number and the end cost looked for a `usage_usec` line, each
        // tested against a file written by hand. What the launcher wrote is read by the end cost, the scope gone.
        fs::remove_dir_all(&cg).unwrap();
        assert_eq!(exit_cost("fab-att", "[not set]").as_deref(), Some("4242\n"), "the end cost reads what the launcher wrote");

        let lookup = |key: &str| {
            let script = format!("cat() {{ printf 'boot\\n'; }}; {}", lookup_sh());
            let out = Command::new("bash").env("HOME", root.join("home")).env("R", &root).args(["-c", &script, "lookup", key]).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let line = String::from_utf8(out.stdout).unwrap().lines().nth(1).unwrap().to_owned();
            (parse_lookup_row(&line).unwrap(), line)
        };
        fs::write(&cost, "2500000\n").unwrap();
        let waited = |o: &LookupObservation| serde_json::to_value(o.terminal_resources.as_ref().unwrap()).unwrap()["waited"].clone();
        let (running, _) = lookup("att");
        assert_eq!(running.terminal_resources, None, "no exit, no terminal record");
        fs::write(logs.join("att.exit"), "0\n").unwrap();
        let (ended, line) = lookup("att");
        assert_eq!(ended.terminal_resources.as_ref().and_then(|r| r.cpu_usec), Some(2_500_000), "{line}");
        assert_eq!(ended.python, "-", "cost-v1 is consumed before the python field: {line}");
        assert_eq!(waited(&ended), serde_json::json!({"cpu_usec": 41_000_000, "io_usec": 12_000_000, "io_full_usec": 9_000_000, "memory_usec": 7, "memory_full_usec": 3}), "{line}");
        let drives = |o: &LookupObservation| serde_json::to_value(o.terminal_resources.as_ref().unwrap()).unwrap()["drives"].clone();
        assert_eq!(drives(&ended), serde_json::json!([
            {"dev": "259:0", "name": "nvme0n1", "read_bytes": 4096, "written_bytes": 1048576},
            {"dev": "7:0", "name": "loop0", "read_bytes": 0, "written_bytes": 512},
            {"dev": "9:0", "written_bytes": 8}]), "{line}");
        fs::write(logs.join("att.docker"), "0 0\n").unwrap();
        // Its own stand, and its containers, of which no record was kept, are named as not seen.
        assert_eq!(drives(&lookup("att").0), drives(&ended), "what its own scope wrote stands");
        let containers = serde_json::to_value(lookup("att").0.terminal_resources.unwrap()).unwrap()["containers"].clone();
        assert_eq!(containers, serde_json::json!({"read": 0, "not_seen": 1}));
        assert_eq!(waited(&lookup("att").0), serde_json::Value::Null, "a docker job's containers are not in the cgroup");
        fs::remove_file(logs.join("att.docker")).unwrap();
        // A cgroup made by hand has no launcher: the end cost reads it; one with no pressure files tells none.
        for (psi, want) in [(true, serde_json::json!(5)), (false, serde_json::Value::Null)] {
            fs::remove_file(logs.join("att.waits")).unwrap();
            fs::create_dir_all(&cg).unwrap();
            if psi { fs::write(cg.join("cpu.pressure"), "some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n").unwrap(); } else { let _ = fs::remove_file(cg.join("cpu.pressure")); let _ = fs::remove_file(cg.join("io.pressure")); let _ = fs::remove_file(cg.join("memory.pressure")); }
            exit_cost("", "");
            fs::write(&cost, "2500000\n").unwrap();
            assert_eq!(waited(&lookup("att").0).get("cpu_usec").cloned().unwrap_or_default(), want, "psi {psi}");
            fs::remove_dir_all(&cg).unwrap();
        }
        fs::write(logs.join("att.resources"), "- 4096\n").unwrap();
        for bad in ["", "12 34\n", "x\n", "123456789012345678901\n"] {
            fs::write(&cost, bad).unwrap();
            let (o, line) = lookup("att");
            assert_eq!(o.terminal_resources.as_ref().map(|r| (r.cpu_usec, r.scratch_bytes)), Some((None, Some(4096))), "{bad:?}: {line}");
        }
        let _ = fs::remove_dir_all(&root);
    }

}

#[cfg(test)]
mod door_ask_once_tests {
    use std::os::unix::fs::PermissionsExt;
    use super::*;

    /// A lost session's stop, on a node with no scope around the job, kills what is there when the grace ends: a
    /// process the job starts on its TERM, and all of it when the first look at the processes read none.
    // danger: stuck: a stopped job's processes live on and hold cores and memory no job is billed for.
    #[test]
    fn a_lost_sessions_stop_kills_what_the_job_holds_after_the_grace() {
        use std::os::unix::process::CommandExt;
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-stop-{}", std::process::id()));
        // The grace ends once the job's TERM handler has started its child; the second case's first look reads nothing.
        for (case, grace, look, handler) in [
            ("late", "until [ -s late ]; do command sleep 0.02; done", "", "sleep 300 & echo $! > l && mv l late"),
            ("blind", ":", "[ -e looked ] || { : > looked; return; };", ""),
        ] {
            let dir = root.join(case);
            fs::create_dir_all(&dir).unwrap();
            let payload = format!("trap '{handler}' TERM; echo up; while :; do sleep 0.02; done");
            let mut job = Command::new("bash").args(["-c", &payload]).current_dir(&dir).stdout(Stdio::piped()).process_group(0).spawn().unwrap();
            let mut out = std::io::BufReader::new(job.stdout.take().unwrap());
            let mut up = String::new();
            out.read_line(&mut up).unwrap();
            assert_eq!(up, "up\n", "{case}: the job never ran");
            fs::write(dir.join("att.pid"), format!("{}\n", job.id())).unwrap();
            let stop = format!("{LIFELINE_SH}\nsleep() {{ {grace}; }}\ncat() {{ {look} command cat \"$@\"; }}\n_LOG=. _fab_stop att 1");
            assert!(Command::new("bash").args(["-c", &stop]).current_dir(&dir).env_remove("XDG_RUNTIME_DIR").status().unwrap().success());
            // Everything the job started holds its stdout: that ends when the last of them has.
            let (ended, all_gone) = std::sync::mpsc::channel();
            thread::spawn(move || { let _ = ended.send(std::io::copy(&mut out, &mut std::io::sink()).is_ok()); });
            let gone = all_gone.recv_timeout(Duration::from_secs(20));
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", job.id())]).status();
            assert_eq!(gone, Ok(true), "{case}: what the job started lives on");
            let _ = job.wait();
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A run writes its exit and ends between a probe's look for the exit and its look at the process: the probe reads the
    /// exit, never "gone" (which fails the job as one its node lost).
    // danger: stuck: a job that ended well fails as one its node lost, and whoever waits on its answer has none
    #[test]
    fn a_probe_reads_the_exit_of_a_run_that_ends_while_it_looks() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-adopt-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (bin, logs) = (root.join("bin"), root.join("home/fab/logs"));
        for d in [&bin, &logs] { fs::create_dir_all(d).unwrap(); }
        // The process look reads the run's argv through tr: this one is the run ending under it.
        let ends = |write: &str| {
            fs::write(bin.join("tr"), format!("#!/bin/sh\n{write}\n")).unwrap();
            fs::set_permissions(bin.join("tr"), fs::Permissions::from_mode(0o755)).unwrap();
        };
        fs::write(logs.join("att.log"), "two\n").unwrap();
        fs::write(logs.join("att.mpid"), format!("{}\n", std::process::id())).unwrap();
        let probe = || {
            let out = Command::new("bash").args(["-c", &format!("{LIFELINE_SH}{REMOTE_ADOPT_SH}"), "adopt", "att", "probe", "0", "60", "100"])
                .env("HOME", root.join("home")).env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        ends("");
        assert_eq!(probe(), "ENDED gone", "no process and no exit");
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
        fs::write(logs.join("att.boot"), &boot).unwrap();
        assert_eq!(probe(), "ENDED gone", "absence on the same boot is not a reboot");
        fs::write(logs.join("att.boot"), "previous\n").unwrap();
        assert_eq!(probe(), format!("ENDED rebooted {}", boot.trim()));
        ends(&format!("echo 0 > '{}'", logs.join("att.exit").display()));
        assert_eq!(probe(), "EXIT 0 log");
        let _ = fs::remove_dir_all(&root);
    }

    /// The node marks an ask answered (`.resize-done`) only after its answer is written, so a probe in between still
    /// reports it: the engine never takes that same ask twice, while the job's next ask is taken.
    #[test]
    fn an_ask_the_engine_took_is_not_taken_again_before_the_node_marks_it_answered() {
        let cfg = FabConfig::for_dir(std::env::temp_dir().join("fleetd-fab-nr-door-once"));
        let nr = NodeRunnerConfig::from_fab_config(&cfg);
        let exec = NodeRunnerExecutor::from_fab_config(&cfg, nr, &StoreSnapshot::new("nrdoor", 1, String::new()));
        let ask = |seq| Some(DoorAsk { seq, cores: 2, release: false });
        exec.note_door_ask("att_door", ask(1));
        assert_eq!(exec.door_ask("att_door").map(|a| a.seq), Some(1), "a new ask is taken");
        exec.note_door_ask("att_door", ask(1));
        assert_eq!(exec.door_ask("att_door").map(|a| a.seq), None, "the ask it took, still reported, is taken again");
        exec.note_door_ask("att_door", ask(2));
        assert_eq!(exec.door_ask("att_door").map(|a| a.seq), Some(2), "the job's next ask is taken");
        exec.note_door_ask("att_door", None);
        assert_eq!(exec.door_ask("att_door").map(|a| a.seq), None);
        exec.settled("att_door");
        exec.note_door_ask("att_door", ask(1));
        assert_eq!(exec.door_ask("att_door").map(|a| a.seq), Some(1), "a settled attempt keeps nothing");
    }
}

#[cfg(test)]
mod er_disk_io_writes_tests {
    use std::os::unix::fs::PermissionsExt;
    use super::*;

    /// One shell function of REMOTE_RUN_SH, whole: the tests run the node's own text, not a copy of it.
    fn nr_fn(name: &str) -> &str {
        let rest = &REMOTE_RUN_SH[REMOTE_RUN_SH.find(&format!("{name}() {{")).unwrap()..];
        &rest[..rest.find("\n}\n").unwrap() + 3]
    }

    /// The run's sampler and the observe probe count what its own containers hold. danger: lost-data: a learned need
    /// too low kills a box.
    #[test]
    fn a_jobs_containers_memory_is_in_its_peak_and_its_need() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("fleetd-fab-box-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (logs, bin, proc_) = (root.join("home/fab/logs"), root.join("bin"), root.join("proc"));
        for d in [&logs, &bin, &proc_] { std::fs::create_dir_all(d).unwrap(); }
        let mib = 1u64 << 20;
        let cgroup = |name: &str, held: u64| {
            let d = root.join("cg").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("memory.current"), format!("{}\n", (held + 70) * mib)).unwrap();
            std::fs::write(d.join("memory.stat"), format!("file {}\nshmem 0\n", 70 * mib)).unwrap();
            std::fs::write(d.join("cpu.stat"), "usage_usec 7\n").unwrap();
            d
        };
        for (pid, name, held) in [("11", "c_a", 4096), ("12", "c_b", 1024), ("13", "c_other", 8192)] {
            cgroup(name, held);
            std::fs::create_dir_all(proc_.join(pid)).unwrap();
            std::fs::write(proc_.join(pid).join("cgroup"), format!("0::/{name}\n")).unwrap();
        }
        // The daemon lists by the label asked for; att_deaf's it does not answer, and att_other's container is nobody's here.
        // att_half has a container gone between list and look (pid 99), att_late's starts after the first list.
        std::fs::write(bin.join("docker"), "#!/bin/sh\ncase \"$*\" in\n*fab.attempt=att_a*) echo 11;;\n*fab.attempt=att_b*) echo 12;;\n*fab.attempt=att_deaf*) exit 1;;\n*fab.attempt=att_half*) printf '11\\n99\\n';;\n*fab.attempt=att_late*) [ -e \"$R/listed\" ] && echo 11; : >\"$R/listed\";;\nps*) echo 13;;\ninspect*) shift 3; printf '%s\\n' \"$@\";;\nesac\n").unwrap();
        std::fs::set_permissions(bin.join("docker"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let sh = |script: &str, args: &[&str]| {
            let out = Command::new("bash").args(["-c", script, "x"]).args(args).env("HOME", root.join("home")).env("R", &root)
                .env("PATH", &path).env("FABD_PROC_ROOT", &proc_).env("FABD_CGROUP_ROOT", root.join("cg")).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let resources = nr_fn("_fab_resources");
        for (att, docker, peak_mib, unread) in [("att_a", true, 30 + 4096, false), ("att_b", true, 30 + 1024, false), ("att_deaf", true, 30, true), ("att_plain", false, 30, false)] {
            let (own, room) = (cgroup(att, 30), root.join("hot/jobs").join(att));
            std::fs::create_dir_all(&room).unwrap();
            if docker { std::fs::write(room.join(DOCKER_WITNESS), "run\n").unwrap(); }
            std::fs::write(logs.join(format!("{att}.cgroup")), format!("{}\n", own.display())).unwrap();
            let said = sh(&format!("{JOB_MEM_SH}\n_fab_nap() {{ exit 0; }}\n{resources}\n_LOG='{l}'; ATT={att}; _MJ_MIN=1\n\
                (_fab_memjob '{c}' \"$_LOG/$ATT.memjob\" $$ 1000 \"$_LOG/$ATT.tmpuse\" 0 \"$_LOG/$ATT.pids\" '{w}' $ATT)\n_fab_resources 0\n",
                l = logs.display(), c = own.display(), w = room.join(DOCKER_WITNESS).display()), &[]);
            assert_eq!(said.contains("could not be read"), unread, "{att}: {said}");
            assert_eq!(std::fs::read_to_string(logs.join(format!("{att}.memjob"))).unwrap(), format!("{} 1\n", 30 * mib), "{att}: the scope's own record");
            std::fs::write(logs.join(format!("{att}.exit")), "0\n").unwrap();
            let rows = sh(&lookup_sh(), &[att]);
            let seen = rows.lines().nth(1).and_then(parse_lookup_row).and_then(|o| o.terminal_resources).unwrap();
            assert_eq!(seen.memory_bytes, Some(peak_mib * mib), "{att}: {rows}");
            // What is learned from that record is what the next run of the kind is placed by.
            let key = crate::compiler_use::KindKey { project: "p".into(), repo: "r".into(), kind: "k".into(), family: None, tests: None };
            let mut book = crate::compiler_use::ScratchBook::new(Default::default());
            book.learn(key.clone(), crate::compiler_use::Sample { job_id: att.into(), memory_bytes: seen.memory_bytes, memory_sampled: true,
                scratch_bytes: None, scratch_peak: false, compiler_use: None, scratch_target: None, unmetered: seen.unmetered,
                failed: false, slot_use: None, tmp: None, host: "h".into(), land: false, cargo: None });
            assert_eq!(book.admission_memory(&key, mib, false).need, Some(peak_mib * mib), "{att}");
            // The live reading its claim is netted by counts the same, while it runs.
            std::fs::remove_file(logs.join(format!("{att}.exit"))).unwrap();
            let live = sh(&remote_observe_sh(), &[att]);
            assert_eq!(observed_bytes(&live, "memused-v1 "), Some(peak_mib * mib), "{att}: {live}");
        }
        // A list read in part is no reading: never a number that looks whole.
        cgroup("att_half", 30);
        std::fs::create_dir_all(root.join("hot/jobs/att_half")).unwrap();
        std::fs::write(root.join("hot/jobs/att_half").join(DOCKER_WITNESS), "run\n").unwrap();
        std::fs::write(logs.join("att_half.cgroup"), format!("{}\n", root.join("cg/att_half").display())).unwrap();
        let live = sh(&remote_observe_sh(), &["att_half"]);
        assert_eq!((observed_bytes(&live, "boxcpu-v1 "), observed_bytes(&live, "memused-v1 ")), (None, Some(30 * mib)), "{live}");
        // The witness is written before docker starts the container: an empty first list is asked again at the next sample.
        let (late, witness) = (cgroup("att_late", 30), root.join("hot/jobs/att_late"));
        std::fs::create_dir_all(&witness).unwrap();
        std::fs::write(witness.join(DOCKER_WITNESS), "run\n").unwrap();
        sh(&format!("{JOB_MEM_SH}\nNAPS=0; _fab_nap() {{ NAPS=$((NAPS + 1)); [ $NAPS -lt 2 ] || exit 0; }}\n(_fab_memjob '{c}' '{l}/att_late.memjob' $$ 1000 '{l}/att_late.tmpuse' 0 '{l}/att_late.pids' '{w}' att_late)\n",
            l = logs.display(), c = late.display(), w = witness.join(DOCKER_WITNESS).display()), &[]);
        // (`_fab_memjob` has locals of its own: the stub counts in NAPS.)
        assert_eq!(std::fs::read_to_string(logs.join("att_late.boxpeak")).unwrap(), format!("{} 0\n", (30 + 4096) * mib));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_jobs_containers_written_bytes_are_in_its_drives_and_what_was_not_seen_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("fleetd-fab-observe-boxio-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (logs, proc_, bin, uevent) = (root.join("home/fab/logs"), root.join("proc"), root.join("bin"), root.join("sys/dev/block/259:0"));
        for d in [&logs, &bin, &uevent] { fs::create_dir_all(d).unwrap(); }
        fs::write(uevent.join("uevent"), "DEVNAME=nvme0n1\n").unwrap();
        let cgroup = |name: &str, written: u64| {
            let d = root.join("cg").join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("memory.current"), "4096\n").unwrap();
            fs::write(d.join("memory.stat"), "file 0\nshmem 0\n").unwrap();
            fs::write(d.join("cpu.stat"), "usage_usec 7\n").unwrap();
            fs::write(d.join("io.stat"), format!("259:0 rbytes=5 wbytes={written} rios=1 wios=2\n")).unwrap();
            d
        };
        for (pid, name, written) in [("11", "c_stays", 1000), ("12", "c_ends", 70)] {
            cgroup(name, written);
            fs::create_dir_all(proc_.join(pid)).unwrap();
            fs::write(proc_.join(pid).join("cgroup"), format!("0::/{name}\n")).unwrap();
        }
        fs::write(bin.join("docker"), "#!/bin/sh\ncase \"$*\" in\nps*) printf '11\\n12\\n';;\ninspect*) shift 3; printf '%s\\n' \"$@\";;\nesac\n").unwrap();
        fs::set_permissions(bin.join("docker"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let sh = |script: &str, args: &[&str]| {
            let out = Command::new("bash").args(["-c", script, "x"]).args(args).env("HOME", root.join("home")).env("R", &root)
                .env("PATH", &path).env("FABD_PROC_ROOT", &proc_).env("FABD_CGROUP_ROOT", root.join("cg")).env("FABD_SYS_ROOT", root.join("sys")).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let (own, room) = (cgroup("att_w", 0), root.join("hot/jobs/att_w"));
        fs::create_dir_all(&room).unwrap();
        // Three launches by `run`, two containers ever listed; one compose, whose containers carry no label.
        fs::write(room.join(DOCKER_WITNESS), "run\nrun\nrun\ncompose\n").unwrap();
        fs::write(logs.join("att_w.cgroup"), format!("{}\n", own.display())).unwrap();
        // Between the first look and the second one container writes on and the other ends.
        let (stays, ends) = (root.join("cg/c_stays"), root.join("cg/c_ends"));
        fs::write(root.join("cg/c_stays/cpu.stat"), "usage_usec 1000000\n").unwrap();
        fs::write(root.join("cg/c_ends/cpu.stat"), "usage_usec 500000\n").unwrap();
        sh(&format!("{EXIT_COST_SH}{JOB_MEM_SH}\nNAPS=0; _fab_nap() {{ NAPS=$((NAPS + 1)); [ $NAPS -lt 2 ] || exit 0; printf 'usage_usec 20000000\\n' >'{s}/cpu.stat'; printf '259:0 rbytes=6 wbytes=3000\\n' >'{s}/io.stat'; rm -r '{e}'; }}\n\
            (_fab_memjob '{c}' '{l}/att_w.memjob' $$ 1000 '{l}/att_w.tmpuse' 0 '{l}/att_w.pids' '{w}' att_w)\n",
            s = stays.display(), e = ends.display(), c = own.display(), l = logs.display(), w = room.join(DOCKER_WITNESS).display()), &[]);
        // While it runs, the observe probe's figure is its own scope's and its containers' together.
        let live = busiest_drive(&sh(&remote_observe_sh(), &["att_w"])).map(|d| (d.dev, d.name, d.written_bytes));
        assert_eq!(live, Some(("259:0".to_owned(), Some("nvme0n1".to_owned()), Some(3070))));
        // Its own scope's line, as its end left it.
        fs::write(logs.join("att_w.waits"), "0 0 0 0 0 259:0:nvme0n1:1:100\n").unwrap();
        fs::write(logs.join("att_w.exit"), "0\n").unwrap();
        fs::remove_file(room.join(DOCKER_WITNESS)).unwrap();  // its room goes with the run, before the hub looks
        let rows = sh(&lookup_sh(), &["att_w"]);
        let seen = rows.lines().nth(1).and_then(parse_lookup_row).and_then(|o| o.terminal_resources).unwrap();
        let seen = serde_json::to_value(seen).unwrap();
        assert_eq!(seen["drives"], serde_json::json!([{"dev": "259:0", "name": "nvme0n1", "read_bytes": 12, "written_bytes": 3170}]), "{rows}");
        assert_eq!(seen["containers"], serde_json::json!({"read": 2, "not_seen": 2, "cpu_usec": 20_500_000}), "{rows}");
        assert_eq!(seen["unmetered"], serde_json::json!(false), "every one seen was read to its last look: {rows}");
        // A container that stands and whose CPU does not read: the run's CPU misses it, and its record says so.
        let (own, room) = (cgroup("att_u", 0), root.join("hot/jobs/att_u"));
        fs::create_dir_all(&room).unwrap();
        fs::write(room.join(DOCKER_WITNESS), "run\n").unwrap();
        fs::write(logs.join("att_u.cgroup"), format!("{}\n", own.display())).unwrap();
        fs::remove_file(stays.join("cpu.stat")).unwrap();
        sh(&format!("{EXIT_COST_SH}{JOB_MEM_SH}\n_fab_nap() {{ exit 0; }}\n(_fab_memjob '{c}' '{l}/att_u.memjob' $$ 1000 '{l}/att_u.tmpuse' 0 '{l}/att_u.pids' '{w}' att_u)\n",
            c = own.display(), l = logs.display(), w = room.join(DOCKER_WITNESS).display()), &[]);
        fs::write(logs.join("att_u.exit"), "0\n").unwrap();
        fs::remove_file(room.join(DOCKER_WITNESS)).unwrap();
        let rows = sh(&lookup_sh(), &["att_u"]);
        let seen = rows.lines().nth(1).and_then(parse_lookup_row).and_then(|o| o.terminal_resources).unwrap();
        assert!(seen.unmetered, "{rows}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_target_selector_takes_the_file_written_since_the_job_began() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-art-two-places-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (slot, wt, out) = (root.join("hot/target"), root.join("hot/jobs/att_art/wt"), root.join("home/fab/out"));
        for d in [&slot, &wt, &out] { fs::create_dir_all(d).unwrap(); }
        fs::write(slot.join("kept"), "SLOT-OLD\n").unwrap();
        // The warm slot's file stands from before this job began: what it was written at is what tells the two apart.
        let slot_at = 1600000000;
        fs::File::open(slot.join("kept")).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(slot_at)).unwrap();
        let run = |job_start: &str, wrote: &str| {
            let _ = fs::remove_dir_all(out.join("att_art/tree"));
            let script = format!(
                "{rd}{f}\n_GH_LOCK=false; _OUT={o}; ATT=att_art; JID=job_art; RKEY=repo; _BOXED=\nCT={s}; WDIR={w}; ART=target/kept; CARGO_TARGET_DIR={s}; _JB={j}\n{wr}\n_collect_artifacts\n",
                f = nr_fn("_collect_artifacts"), rd = fab_read_sh!(), o = shell_quote(out.to_str().unwrap()), s = shell_quote(slot.to_str().unwrap()),
                w = shell_quote(wt.to_str().unwrap()), j = job_start, wr = wrote);
            let ran = Command::new("bash").args(["-c", &script]).output().unwrap();
            let said = String::from_utf8_lossy(&ran.stdout).into_owned();
            assert!(ran.status.success(), "{said}{}", String::from_utf8_lossy(&ran.stderr));
            let held_at = out.join("att_art/tree/target/kept");
            (said, fs::read_to_string(&held_at).unwrap_or_else(|e| format!("<{}: {e}>", held_at.display())))
        };
        // Both hold it, both written since this job began: the build folder's, as before.
        let (said, held) = run("0", "mkdir -p -- \"$WDIR/target\"; echo JOB-NEW > \"$WDIR/target/kept\"");
        assert_eq!(held, "SLOT-OLD\n", "{said}");
        assert!(said.contains("taken from the build folder"), "{said}");
        // The job wrote its own, after the build folder's: the new one comes back.
        let (said, held) = run(&(slot_at + 1).to_string(), "mkdir -p -- \"$WDIR/target\"; echo JOB-NEW > \"$WDIR/target/kept\"");
        assert_eq!(held, "JOB-NEW\n", "{said}");
        assert!(said.contains("written since this job began"), "{said}");
        // Neither was written since: the build folder's, as before.
        let (said, held) = run("4000000000", "mkdir -p -- \"$WDIR/target\"; echo JOB-OLD > \"$WDIR/target/kept\"");
        assert_eq!(held, "SLOT-OLD\n", "{said}");
        assert!(said.contains("taken from the build folder"), "{said}");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: release: a cancelled or failed build hands out an earlier commit's binary from the warm slot as its own.
    #[test]
    fn a_non_green_job_never_hands_out_an_older_file_from_the_kept_build_folder() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-art-end-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (slot, wt, out, log_dir) = (root.join("hot/target"), root.join("hot/jobs/att_art/wt"), root.join("home/fab/out"), root.join("home/fab/logs"));
        for d in [slot.join("release"), wt.clone(), out.clone(), log_dir.clone()] { fs::create_dir_all(d).unwrap(); }
        let slot_at = 1600000000u64;
        let reset = || {
            let _ = fs::remove_file(slot.join("crash.log"));
            fs::write(slot.join("release/cv"), "EARLIER-BUILD-60MB\n").unwrap();
            fs::File::open(slot.join("release/cv")).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(slot_at)).unwrap();
        };
        let run = |rc: i32, ki: Option<&str>, art: &str, wr: &str| {
            let _ = fs::remove_dir_all(out.join("att_art"));
            let k = log_dir.join("att_art.kill-intent");
            let _ = fs::remove_file(&k);
            if let Some(w) = ki { fs::write(&k, format!("{w}\n")).unwrap(); }
            let script = format!(
                "{rd}{f}\n_GH_LOCK=false; _OUT={o}; _LOG={l}; ATT=att_art; JID=job_art; RKEY=repo; _BOXED=; CUST=leased-slot\nWDIR={w}; CARGO_TARGET_DIR={s}; _JB={j}; RC={rc}\nART={a}\n{wr}\n_collect_artifacts\n",
                f = nr_fn("_collect_artifacts"), rd = fab_read_sh!(), o = shell_quote(out.to_str().unwrap()), l = shell_quote(log_dir.to_str().unwrap()),
                w = shell_quote(wt.to_str().unwrap()), s = shell_quote(slot.to_str().unwrap()), j = slot_at + 1, a = shell_quote(art));
            let ran = Command::new("bash").args(["-c", &script]).output().unwrap();
            let said = String::from_utf8_lossy(&ran.stdout).into_owned();
            let manifest: serde_json::Value = serde_json::from_slice(&fs::read(out.join("att_art/.fabd-artifacts.json")).unwrap()).unwrap();
            (ran.status.success(), said, manifest)
        };
        // Cancelled (rc=143 and rc=0) refuses older file with one clear line why.
        for rc in [143, 0] {
            reset();
            let (ok, said, m) = run(rc, Some("cancel"), "target/release/cv", "");
            let why = m["failed"]["target/release/cv"].as_str().unwrap_or("");
            assert!(!ok && !out.join("att_art/tree/target/release/cv").exists() && m["files"].as_object().unwrap().is_empty(), "{said} {m}");
            assert!(why.contains("earlier build") && why.contains("cancelled"), "{m}");
            assert_eq!(said.lines().filter(|l| l.contains("artifact target/release/cv failed:")).count(), 1, "{said}");
        }
        // Failed refuses older file (and directory containing one), while keeping a file this job wrote after it began.
        reset();
        let (ok, said, m) = run(1, None, "target/release/cv\ntarget/crash.log", "printf 'CRASH-DUMP\\n' > \"$CARGO_TARGET_DIR/crash.log\"");
        let why = m["failed"]["target/release/cv"].as_str().unwrap_or("");
        assert!(!ok && !out.join("att_art/tree/target/release/cv").exists() && why.contains("earlier build") && why.contains("failed"), "{said} {m}");
        assert_eq!(said.lines().filter(|l| l.contains("artifact target/release/cv failed:")).count(), 1, "{said}");
        assert_eq!(fs::read_to_string(out.join("att_art/tree/target/crash.log")).unwrap(), "CRASH-DUMP\n");
        reset();
        let (ok, _, m) = run(1, None, "target/release", "");
        assert!(!ok && !out.join("att_art/tree/target/release/cv").exists() && m["failed"].get("target/release").is_some(), "{m}");
        // Green writing new file gives the new file; incremental green (nothing to do) still gives the kept file.
        reset();
        let (ok, said, _) = run(0, None, "target/release/cv", "printf 'THIS-BUILD-59MB\\n' > \"$CARGO_TARGET_DIR/release/cv\"");
        assert!(ok && fs::read_to_string(out.join("att_art/tree/target/release/cv")).unwrap() == "THIS-BUILD-59MB\n", "{said}");
        reset();
        let (ok, said, _) = run(0, None, "target/release/cv", "");
        assert!(ok && fs::read_to_string(out.join("att_art/tree/target/release/cv")).unwrap() == "EARLIER-BUILD-60MB\n", "{said}");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: lost-data: a job that must see real saves gets none of the filter, and every other one gets it.
    #[test]
    fn the_assembled_sandbox_loads_the_sync_filter_only_where_syncs_may_be_skipped() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-no-sync-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (bin, volume) = (root.join("bin"), root.join("volume"));
        for d in [&bin, &volume] { fs::create_dir_all(d).unwrap(); }
        fs::write(bin.join("bwrap"), "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(bin.join("bwrap"), fs::Permissions::from_mode(0o755)).unwrap();
        let loads = |no_sync: Option<&str>, volumes: &str| {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", SANDBOX_SH, "fabd-sandbox", root.join("node").to_str().unwrap(), "", "", "repo", "shared", "", "true"])
                .current_dir(&root).env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
                .env("HOME", &root).env("FAB_JOB_SCRATCH", &root).env("FAB_VOLUME_BINDS", volumes).env_remove("FAB_NO_SYNC");
            if let Some(v) = no_sync { cmd.env("FAB_NO_SYNC", v); }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().lines().any(|w| w == "--seccomp")
        };
        assert!(loads(Some("1"), ""));
        assert!(!loads(None, ""));
        assert!(!loads(Some("1"), &format!("rw:{}", volume.display())));
        assert!(loads(Some("1"), &format!("ro:{}", volume.display())));
        let _ = fs::remove_dir_all(&root);
    }

    // danger: lost-data: a lease never hands out half-written files, and never reports bytes it has just removed.
    #[test]
    fn ct_lease_empties_a_torn_slot_and_never_counts_it_toward_the_bytes_asked() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-torn-lease-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (hot, logs) = (root.join("hot/target"), root.join("logs"));
        for d in [&hot.join("repo"), &hot.join(".lease"), &logs, &root.join("hot/jobs/att_g")] { fs::create_dir_all(d).unwrap(); }
        fs::write(logs.join("att_cut.boot"), "an-earlier-boot\n").unwrap();
        let funcs = ["_ct_bytes", "_ct_near", "_ct_order", "_ct_cap", "_ct_try", "_ct_lease"].map(nr_fn).concat();
        let lease = |min_held: &str| {
            fs::write(hot.join(".lease/repo.0"), "att_cut\n").unwrap();
            let script = format!(
                "{}{funcs}_fab_tl_drop() {{ :; }}\n_GH_LOCK={GATE_LOCK_CMD}; _NR={r}; _LOG={r}/logs; ATT=att_g; GATE=; AGRACE=9999\n\
                 CTK=repo; CTN=1; CTR=0; CTG=0; CTS=job.target_slot_max_gb; CTW=1; CTP=100; CTX=5; CTF=0; CTO=; CTI={min_held}; CTE=0; _CT_CLOSEST_S=0\n\
                 WTFD=; WTN=; WTS=; WTL=-; WTT=; WTH=; WTV=; CTT={r}/hot/target; SCRATCH={r}/hot/jobs/att_g; WDIR=$SCRATCH/wt\n\
                 exec 3</dev/null\nif _ct_try \"$CTT\" 1 {min_held}; then echo LEASED; else echo COLD; fi\n",
                crate::no_sync::slot_torn_sh!(), r = shell_quote(root.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let unit = hot.join("repo/unit.rlib");
        fs::write(&unit, vec![1u8; 2 << 20]).unwrap();
        let out = lease("1048576");
        assert!(out.ends_with("COLD\n") && unit.exists(), "{out}");
        fs::write(hot.join("repo/.fab-keep"), "").unwrap();
        assert!(lease("0").ends_with("COLD\n") && unit.exists());
        fs::remove_file(hot.join("repo/.fab-keep")).unwrap();
        let out = lease("0");
        assert!(out.contains("emptied") && out.ends_with("LEASED\n") && !unit.exists(), "{out}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sandbox_sh_routes_ephemeral_caches_to_ram_tmpfs_when_unoverridden() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-cache-tmpfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (bin, node_root, scratch, home, tmp) = (
            root.join("bin"), root.join("node"), root.join("node/hot/jobs/att1"),
            root.join("node/hot/jobs/att1/home"), root.join("node/hot/jobs/att1/tmp"),
        );
        for d in [&bin, &scratch, &home, &tmp] { fs::create_dir_all(d).unwrap(); }
        let fake_bwrap = bin.join("bwrap");
        fs::write(&fake_bwrap, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(&fake_bwrap, fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());

        let run = |extra_env: &[(&str, Option<&str>)], grants: &str| {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", SANDBOX_SH, "fabd-sandbox", node_root.to_str().unwrap(), "", "", "repo", "shared", grants, "true"])
                .current_dir(&scratch)
                .env("PATH", &path_env)
                .env("FAB_JOB_SCRATCH", &scratch)
                .env("HOME", &home)
                .env("TMPDIR", &tmp)
                .env("FAB_HOME_PROFILE", "isolated-v1")
                .env("XDG_CACHE_HOME", home.join(".cache"))
                .env("FAB_JOB_TMPFS_MB", "4096")
                .env_remove("GOCACHE");
            for (k, v) in extra_env {
                match v {
                    Some(val) => { cmd.env(k, val); }
                    None => { cmd.env_remove(k); }
                }
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
        };

        let argv = run(&[], "");
        let t_str = tmp.to_str().unwrap();
        let (go_cache, xdg_cache) = (format!("{t_str}/gocache"), format!("{t_str}/xdg-cache"));
        assert!(argv.windows(3).any(|w| w == ["--setenv", "GOCACHE", go_cache.as_str()]), "{argv:?}");
        assert!(argv.windows(3).any(|w| w == ["--setenv", "XDG_CACHE_HOME", xdg_cache.as_str()]), "{argv:?}");

        let kept = run(&[("GOCACHE", Some("/custom/go")), ("XDG_CACHE_HOME", Some("/custom/xdg"))], "");
        assert!(!kept.windows(2).any(|w| w == ["--setenv", "GOCACHE"]), "explicit GOCACHE preserved: {kept:?}");
        assert!(!kept.windows(2).any(|w| w == ["--setenv", "XDG_CACHE_HOME"]), "explicit XDG_CACHE_HOME preserved: {kept:?}");

        for open_profile in [None, Some(OPEN_HOME_MARKER)] {
            let open_home = run(&[("FAB_HOME_PROFILE", open_profile)], "");
            assert!(open_home.windows(2).any(|w| w == ["--tmpfs", t_str]), "open-home still mounts tmpfs: {open_home:?}");
            assert!(!open_home.windows(2).any(|w| w == ["--setenv", "GOCACHE"]), "open-home preserves ~/.cache/go-build: {open_home:?}");
            assert!(!open_home.windows(2).any(|w| w == ["--setenv", "XDG_CACHE_HOME"]), "open-home preserves XDG_CACHE_HOME: {open_home:?}");
        }

        let no_tmpfs = run(&[("FAB_JOB_TMPFS_MB", Some("0"))], "");
        assert!(!no_tmpfs.windows(2).any(|w| w == ["--setenv", "GOCACHE"]), "no tmpfs leaves GOCACHE alone: {no_tmpfs:?}");
        assert!(!no_tmpfs.windows(2).any(|w| w == ["--setenv", "XDG_CACHE_HOME"]), "no tmpfs leaves XDG_CACHE_HOME alone: {no_tmpfs:?}");

        // Only the disposable virtual store may move, never the kept content store.
        fs::write(scratch.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        let pnpm = |args: &[String]| args.windows(3).any(|w| w == ["--setenv", "npm_config_virtual_store_dir", &format!("{t_str}/pnpm")]);
        let ram = ("FAB_PNPM_TMP", Some("ram"));
        assert!(pnpm(&run(&[ram], "")));
        assert!(!pnpm(&run(&[], "")));
        assert!(!pnpm(&run(&[ram, ("NPM_CONFIG_VIRTUAL_STORE_DIR", Some("custom"))], "")));
        let disk = run(&[("FAB_PNPM_TMP", Some("disk"))], "");
        assert!(!pnpm(&disk) && disk.iter().filter(|s| s.contains("pnpm packages stay on disk")).count() == 1);
        // An .npmrc keeps the packages where they are only when it says where or how they lie.
        for (said, moves) in [("strict-peer-dependencies=true\n#virtual-store-dir=x\nnode-linker=isolated\n", true),
            ("\"virtual-store-dir\"=custom\n", false), ("node-linker='hoisted'\n", false), ("node-linker=${LAYOUT}\n", false),
            ("virtual-store-dir=custom\n", false), ("a=b\n  virtual-store-dir = custom\n", false), ("node-linker=hoisted\n", false), ("modules-dir=m\n", false)] {
            fs::write(scratch.join(".npmrc"), said).unwrap();
            assert_eq!(pnpm(&run(&[ram], "")), moves, "{said:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A warm slot keeps a build script's output. ort-sys writes there the cache it filled, and while that cache was
    /// the job's, the slot's next build linked from a folder that had gone.
    // danger: revert: a green commit goes red on a slot, by the luck of which slot it got.
    #[test]
    fn a_warm_slots_kept_build_output_never_names_an_ended_jobs_folder() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-slot-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (bin, node_root, slot) = (root.join("bin"), root.join("node"), root.join("node/hot/target/r.1"));
        for d in [&bin, &slot] { fs::create_dir_all(d).unwrap(); }
        let fake_bwrap = bin.join("bwrap");
        fs::write(&fake_bwrap, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(&fake_bwrap, fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        const AT: &str = "/tmp/fab-slot-cache-test/target";

        // One job on the slot: what its bwrap sets `name` to, the last word winning.
        let job = |att: &str, target: Option<&Path>, extra: &[(&str, &str)], grants: &str| {
            let scratch = node_root.join("hot/jobs").join(att);
            let (home, tmp) = (scratch.join("home"), scratch.join("tmp"));
            for d in [&home, &tmp] { fs::create_dir_all(d).unwrap(); }
            let mut cmd = Command::new("bash");
            cmd.args(["-c", SANDBOX_SH, "fabd-sandbox", node_root.to_str().unwrap(), "", "", "repo", "shared", grants, "true"])
                .current_dir(&scratch).env("PATH", &path_env)
                .env("FAB_JOB_SCRATCH", &scratch).env("HOME", &home).env("TMPDIR", &tmp)
                .env("FAB_HOME_PROFILE", "isolated-v1").env("XDG_CACHE_HOME", home.join(".cache"))
                .env("FAB_JOB_TMPFS_MB", "4096").env("FAB_TARGET_MOUNT", AT)
                .env("CARGO_TARGET_DIR", target.map_or_else(|| scratch.join("target"), Path::to_path_buf))
                .env_remove("GOCACHE").env_remove("HF_HOME").env_remove("FAB_CHECKOUT_MOUNT");
            for (k, v) in extra { cmd.env(k, v); }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let argv: Vec<String> = String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect();
            move |name: &str| argv.windows(3).rev().find(|w| w[0] == "--setenv" && w[1] == name).map(|w| w[2].clone())
        };
        let on_node = |p: &str| p.strip_prefix(AT).map_or_else(|| PathBuf::from(p), |r| slot.join(r.trim_start_matches('/')));

        for tmpfs in ["4096", "0"] {
            // The first job's build script downloads under its cache and keeps that path in the slot; its room goes with it.
            let first = job("att_1", Some(&slot), &[("FAB_JOB_TMPFS_MB", tmpfs)], "");
            let cache = first("XDG_CACHE_HOME").unwrap_or_else(|| node_root.join("hot/jobs/att_1/home/.cache").display().to_string());
            fs::create_dir_all(on_node(&cache).join("dfbin")).unwrap();
            fs::remove_dir_all(node_root.join("hot/jobs/att_1")).unwrap();
            let next = job("att_2", Some(&slot), &[("FAB_JOB_TMPFS_MB", tmpfs)], "");
            assert!(on_node(&format!("{cache}/dfbin")).is_dir(), "the next build links from a folder that has gone: {cache}");
            assert_eq!(next("XDG_CACHE_HOME"), Some(cache), "one path for every job");
            assert_eq!(next("GOCACHE"), Some(format!("{AT}/.fab-cache/go-build")), "the next job's Go build starts from this one's");
            let hf = next("HF_HOME").unwrap();
            assert!(hf.contains("/hot/jobs/att_2/"), "a login's folder stays the job's: {hf}");
        }
        assert_eq!(job("att_3", Some(&slot), &[("XDG_CACHE_HOME", "/custom/xdg")], "")("XDG_CACHE_HOME"), None);
        assert!(!job("att_6", Some(&slot), &[("GOCACHE", "/custom/go")], "")("GOCACHE").is_some_and(|v| v.starts_with(AT)));
        assert!(!job("att_4", None, &[], "")("XDG_CACHE_HOME").is_some_and(|v| v.starts_with(AT)), "no warm slot: as before");

        // A slot already wrong: at its next lease, once, such an output goes and cargo runs that script again.
        let _ = fs::remove_dir_all(slot.join(".fab-cache"));
        let kept = |unit: &str, said: &str, search: &str| {
            let d = slot.join("debug/build").join(unit);
            fs::create_dir_all(d.join(said).parent().unwrap()).unwrap();
            fs::write(d.join(said), format!("cargo:rustc-link-search=native={search}\n")).unwrap();
            d
        };
        let gone = [
            kept("ort-sys/aaaa", "run/stdout", "/tmp/fabd-1000/t-x/xdg-cache/dfbin/l"),
            kept("ort-sys-bbbb", "output", "/n/hot/jobs/att_x/home/.cache/dfbin/l"),
        ];
        let stays = kept("ring/cccc", "run/stdout", "/tmp/fab-sccache/target/debug/build/ring/cccc/out");
        let heal = || {
            let script = format!("{}_ct_cache_home \"$1\"", nr_fn("_ct_cache_home"));
            assert!(Command::new("bash").args(["-c", &script, "heal"]).arg(&slot).status().unwrap().success());
        };
        heal();
        assert!(gone.iter().all(|d| !d.exists()) && stays.exists());
        let later = kept("ort-sys/dddd", "run/stdout", "/n/hot/jobs/att_y/home/.cache/dfbin/l");
        heal();
        assert!(later.exists(), "the slot is read once");
        let _ = fs::remove_dir_all(&root);
    }

    /// What a RAM tmp has yet to write is held back from the next RAM tmp, and from no job's own memory.
    #[test]
    fn a_ram_tmp_holds_room_back_from_the_next_tmp_and_from_no_job() {
        let mut claims = NodeRunnerClaims::new(PlacementMemoryPolicy::default());
        claims.tmp.insert("job_a".into(), TmpClaim { host: "node-a".into(), hold_bytes: 4 * GIB, used_bytes: GIB, cache: None });
        assert_eq!(claims.memory_claimed("node-a", ""), MemoryClaimSummary { rest_bytes: 0, whole_bytes: 0, claimers: 0 });
        assert_eq!(claims.memory_room_bytes("node-a", 30 * GIB, Some(20 * GIB), Some(8 * GIB)), 20 * GIB, "admission reads no tmp");
        // 30 free less the job's 10, the floor's 8 and the 3 job_a's tmp has yet to write; 4 of the slice beside them whole.
        let room = |host, key, slice| claims.tmp_room_bytes(host, key, 10 * GIB, 30 * GIB, slice, Some(8 * GIB), &crate::job_tmp::Shown::default()).bytes / GIB;
        assert_eq!([room("node-a", "", None), room("node-b", "", None), room("node-a", "job_a", None)], [9, 12, 12]);
        assert_eq!([room("node-a", "", Some(18 * GIB)), room("node-a", "", Some(12 * GIB))], [4, 0]);
        claims.unplace("job_a");
        assert!(claims.tmp.is_empty());
        // 60 free less the job's 10, the floor's 8 and the 19 it may still take leave 23; once it has run long enough to
        // show what it takes, 60 - 10 - 8 - 3.
        claims.memory_needs.insert("job_b".into(), MemoryNeedEntry { host: "node-a".into(), need_bytes: 20 * GIB, ask_bytes: 0 });
        for held in [2, 1] { claims.note_memory_used("job_b", held * GIB); }
        let room = |kind_peak: Option<u64>, slice| {
            let shown = crate::job_tmp::Shown { pct: 200, peaks: kind_peak.map(|p| ("job_b".to_owned(), p * GIB)).into_iter().collect(), ..Default::default() };
            (claims.tmp_room_bytes("node-a", "", 10 * GIB, 60 * GIB, slice, None, &shown).bytes + GIB / 2) / GIB
        };
        assert_eq!([room(None, None), room(Some(0), None), room(Some(12), None), room(Some(40), None)], [23, 39, 31, 23], "twice its peak; its kind's when that is more; never over its claim");
        assert_eq!([room(None, Some(32 * GIB)), room(Some(0), Some(32 * GIB))], [2, 18], "and the same of the slice");
        assert_eq!(claims.memory_claimed("node-a", "").whole_bytes, 20 * GIB, "admission counts the whole claim");
        // Here 40 jobs that claim 6 GiB hold 2, each beside a tmp of 2 not written yet; `young` of them have not run long
        // enough to show what they take.
        let crowd = |young: usize, free: u64| {
            let mut claims = NodeRunnerClaims::new(PlacementMemoryPolicy::default());
            for i in 0..40 {
                claims.memory_needs.insert(format!("job_{i}"), MemoryNeedEntry { host: "node-a".into(), need_bytes: 6 * GIB, ask_bytes: 0 });
                claims.note_memory_used(&format!("job_{i}"), 2 * GIB);
                claims.tmp.insert(format!("job_{i}"), TmpClaim { host: "node-a".into(), hold_bytes: 2 * GIB, used_bytes: 0, cache: None });
            }
            let shown = crate::job_tmp::Shown { pct: 200, peaks: (young..40).map(|i| (format!("job_{i}"), 0)).collect(), ..Default::default() };
            claims.tmp_room_bytes("node-a", "", 6 * GIB, free * GIB, Some(219 * GIB), None, &shown).bytes / GIB
        };
        for (young, free, room) in [(0, 190, 113), (10, 190, 74), (30, 190, 0), (0, 6, 0)] {
            assert_eq!(crowd(young, free), room, "{young} still growing, {free} GiB available");
        }
        // A project's folder in memory is held back once, for all its jobs there.
        let mut claims = NodeRunnerClaims::new(PlacementMemoryPolicy::default());
        for job in ["job_a", "job_b"] {
            let cache = crate::cache_ram::CacheRam { project: "p".into(), name: "kept".into(), mb: 24 * 1024, room_mb: 0 };
            claims.tmp.insert(job.into(), TmpClaim { host: "node-a".into(), hold_bytes: 0, used_bytes: 0, cache: Some(cache) });
        }
        let none = crate::job_tmp::Shown::default();
        assert_eq!(claims.tmp_room_bytes("node-a", "", 0, 60 * GIB, None, None, &none).bytes / GIB, 60 - 8 - 24);
    }

    /// A RAM tmp that filled is told by the sampler's reading of that tmp, by the job's own failed write when the fill fell
    /// between two readings and the words name this job's tmp, and by neither when it had room, its disk was the full one,
    /// the job's shmem was its build output on a node whose hot store is a tmpfs, or the words name no tmp of this job;
    /// the lookup reads it back.
    #[test]
    fn a_full_ram_tmp_is_named_in_the_log_and_read_back_by_the_lookup() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-tmp-full-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (cg, logs) = (root.join("cg"), root.join("home/fab/logs"));
        for d in [&cg, &logs] { fs::create_dir_all(d).unwrap(); }
        let start = REMOTE_RUN_SH.find("_fab_tmp_end() {").unwrap();
        let end = start + REMOTE_RUN_SH[start..].find("\n}\n").unwrap() + 3;
        let func = &REMOTE_RUN_SH[start..end];
        let mib = 1u64 << 20;
        // The scope holds a process beside the sandbox (its /tmp is the box's own) and one that sees the tmp.
        let proc_ = root.join("proc");
        for p in ["6", "7/root/tmp/t-x"] { fs::create_dir_all(proc_.join(p)).unwrap(); }
        fs::write(cg.join("cgroup.procs"), "6\n7\n").unwrap();
        for (key, held_mb, shmem_mb, size_mb, rc, log, full) in [
            ("sampled", 62, 62, 64, 0, "ok", true),
            ("hotinram", 8, 69, 64, 101, "test result: FAILED", false),
            ("burst", 0, 0, 64, 1, "cp: error writing '/tmp/fabd-1000/t-14532/x': No space left on device", true),
            ("printed", 0, 0, 64, 1, "expected 0, got 1: No space left on device", false),
            ("roomy", 8, 8, 64, 1, "assertion failed", false),
            ("diskfull", 0, 0, 1u64 << 40, 1, "No space left on device", false),
        ] {
            let seen_by = |id: &str, tmp: &str| fs::write(proc_.join(id).join("mountinfo"), format!("1 0 0:1 / / rw - ext4 /dev/a rw\n\
                2 1 0:2 /jobs/a /tmp/fabd/t-a rw shared:9 - tmpfs tmpfs rw,size={k}k\n3 1 0:3 / /tmp rw - tmpfs tmpfs rw,size=9{k}k\n{tmp}", k = size_mb << 10)).unwrap();
            seen_by("6", "");
            seen_by("7", &format!("4 3 0:4 / /tmp/t-x rw,nosuid - tmpfs tmpfs rw,size={}k,mode=700\n", size_mb << 10));
            fs::write(cg.join("memory.current"), format!("{}\n", 100 * mib)).unwrap();
            fs::write(cg.join("memory.stat"), format!("anon 1\nfile {}\nkernel 2\nshmem {}\n", 70 * mib, shmem_mb * mib)).unwrap();
            fs::write(logs.join(format!("{key}.log")), format!("{log}\n")).unwrap();
            fs::write(logs.join(format!("{key}.exit")), format!("{rc}\n")).unwrap();
            let script = format!("{JOB_MEM_SH}\n_fab_nap() {{ exit 0; }}\n{func}\nFABD_PROC_ROOT='{p}'\n\
                stat() {{ [ \"${{!#}}\" = '{p}/7/root/tmp/t-x' ] && echo $(({size_mb} * 256)) $((({size_mb} - {held_mb}) * 256)) 4096; }}\n_LOG='{l}'; ATT={key}; SCRATCH='{r}'; TMPDIR='/tmp/fabd-1000/t-14532'; _TMP_MB={size_mb}\n\
                (_fab_memjob '{c}' \"$_LOG/$ATT.memjob\" $$ 1000 \"$_LOG/$ATT.tmpuse\" $_TMP_MB)\n_fab_tmp_end {rc}", l = logs.display(), r = root.display(), c = cg.display(), p = proc_.display());
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "{key}: {out:?}");
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(said.contains(&format!("RAM tmp (TMPDIR, {size_mb} MB) filled")), full, "{key}: {said}");
            assert_eq!(fs::read_to_string(logs.join(format!("{key}.memjob"))).unwrap(), format!("{} 1\n", 30 * mib), "{key}");
            let row = Command::new("bash").args(["-c", &lookup_sh(), "lookup", key]).env("HOME", root.join("home")).env("R", root.join("node")).output().unwrap();
            let rows = String::from_utf8_lossy(&row.stdout).into_owned();
            let seen = rows.lines().nth(1).and_then(parse_lookup_row).and_then(|o| o.terminal_resources).and_then(|t| t.tmp);
            assert_eq!(seen, Some(TmpReading { peak_bytes: held_mb * mib, size_bytes: size_mb * mib, full }), "{key}: {rows}{row:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A job is held to its own scratch: its files may each reach only the room left on the node's build disk above the
    /// placement floor (node.min_free_gb), in ulimit -f's 1024-byte blocks, so one job that fills it cannot fill the
    /// node's shared store. The room is empty when the disk cannot be read or is already at the floor. danger: refusal:
    /// a job that fills a node's shared store makes the landing read a dead sibling as a red and refuse an innocent
    /// change.
    #[test]
    fn a_job_is_held_to_its_own_scratch_and_not_to_the_shared_store() {
        let start = REMOTE_RUN_SH.find("_fab_scratch_cap() {").unwrap();
        let end = start + REMOTE_RUN_SH[start..].find("\n}\n").unwrap() + 3;
        let func = &REMOTE_RUN_SH[start..end];
        for (min_free_gb, avail_blocks, scratch_ask_gb, want) in [
            (40, 104_857_600, 0, "[62914560][the room left on this box]"),   // 100 GiB free (104857600 blocks) less the 40 GiB floor = 60 GiB
            (40, 41_943_041, 0, "[33554432][the 32 GB floor, not the room left on this box]"),    // one block above the floor: the least cap, not one block
            (40, 40_000_000, 0, "[33554432][the 32 GB floor, not the room left on this box]"),    // under the floor: the least cap
            (0, 50_000_000, 0, "[50000000][the room left on this box]"),     // no floor: the whole room
            (40, 40_894_464, 150, "[157286400][what this job asked for with --scratch-gb]"), // 39 GiB free (40894464 blocks) less the 40 GiB floor → least cap; ask 150 GiB raises it to 150 GiB (157286400 blocks)
            (40, 41_943_040, 64, "[67108864][what this job asked for with --scratch-gb]"), // 40 GiB free: no room left at all; the ask (64 GiB) wins
        ] {
            let script = format!(
                "df() {{ printf 'Filesystem 1024-blocks Used Available Mounted\\nstore 900000 1000 {avail} /\\n'; }}\n\
                 {func}\n_FAB_MIN_FREE_GB={min_free_gb}; _FAB_SCRATCH_ASK_GB={scratch_ask_gb}; SCRATCH=/nowhere\n_fab_scratch_cap; printf '[%s][%s]' \"$_FSCAP\" \"${{_FSCAPWHY:-none}}\"",
                avail = avail_blocks, min_free_gb = min_free_gb, scratch_ask_gb = scratch_ask_gb, func = func,
            );
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "min_free_gb={min_free_gb}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "min_free_gb={min_free_gb}: {out:?}");
        }
        // An unreadable disk sets no cap: the job is not held, but nothing breaks.
        let script = format!("df() {{ printf 'df: cannot read\\n'; return 1; }}\n{func}\n_FAB_MIN_FREE_GB=25; SCRATCH=/nowhere\n_fab_scratch_cap; printf '[%s]' \"$_FSCAP\"", func = func);
        let out = Command::new("bash").args(["-c", &script]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "[]", "{out:?}");
        // The cap reaches the job's own launch, beside the open-files limit, in the scoped and the unscoped run alike.
        assert!(REMOTE_RUN_SH.contains("trap '' XFSZ; ulimit -f $_FSCAP 2>/dev/null || true"), "the cap is wired into .fab-launch");
        assert!(REMOTE_RUN_SH.contains("trap '' XFSZ; [ -n \"$_FSCAP\" ] && ulimit -f \"$_FSCAP\""), "the cap is wired into the unscoped run");
    }

    #[test]
    fn hot_quota_shell_set_and_end_observe_and_enforce() {
        let start = REMOTE_RUN_SH.find("_HQ_SET=0;").expect("quota helpers defined");
        let end = REMOTE_RUN_SH[start..].find("\n_fab_quota_set ||").expect("quota set call") + start;
        let funcs = &REMOTE_RUN_SH[start..end];
        let setup = REMOTE_RUN_SH[end..].trim_start().lines().next().unwrap();

        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-quota-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let jobs = root.join("hot/jobs");
        let logs = root.join("logs");
        fs::create_dir_all(jobs.join("att_obs")).unwrap();
        fs::create_dir_all(jobs.join("att_enf")).unwrap();
        fs::create_dir_all(&logs).unwrap();

        let fake_bin = root.join("fake-fab-quota");
        fs::write(&fake_bin, r#"#!/bin/bash
verb="$1"; root="$2"; name="$3"; gid="$4"
case "$name:$verb" in
  partial:set|unresolved:set|unresolved:clear|stuck:clear) exit 2;;
  partial:clear) touch "$root/recovered";;
  malformed:clear) printf '{}\n'; exit 0;;
  att_obs:set) set -- "$1" "$2" "$3" "$4" "$5" observe;;
esac
if [ "$verb" = set ]; then
  printf '{"ok":true,"mode":"%s","limit_bytes":%s}\n' "$6" "$5"
elif [ "$verb" = clear ]; then
  if [ "$name" = att_obs ]; then
    printf '{"after_used_bytes":0,"hard_limit_bytes":0,"limit_bytes":18253611008,"mode":"observe","ok":true,"over_bytes":2147483648,"over_limit":true,"used_bytes":20401094656}\n'
  else
    printf '{"after_used_bytes":0,"hard_limit_bytes":18253611008,"limit_bytes":18253611008,"mode":"enforce","ok":true,"over_bytes":0,"over_limit":false,"used_bytes":18253611008}\n'
  fi
fi
"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Observe mode: over-limit is counted in .quota with over=1, edquot=0, and logged.
        fs::write(logs.join("att_obs.log"), "ok build finished\n").unwrap();
        let obs_script = format!(
            "sudo() {{ shift; \"$@\"; }}\nFAB_QUOTA_BIN='{bin}'; _NR='{nr}'; _LOG='{log}'; ATT=att_obs; SCRATCH='{nr}/hot/jobs/att_obs'\n_HQ='observe 610001 18253611008 1073741824'\n{funcs}\n_fab_quota_set\n_fab_quota_end 0",
            bin = fake_bin.display(), nr = root.display(), log = logs.display()
        );
        let out = Command::new("bash").args(["-c", &obs_script]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("hot-quota observe: over limit by 2048 MiB"), "stdout={stdout}");
        let qfile = fs::read_to_string(logs.join("att_obs.quota")).unwrap();
        assert_eq!(qfile.trim(), "observe 610001 1073741824 18253611008 20401094656 1 0");
        let qfile_for_observe = qfile.trim().replace("610001", "610002");

        // Enforce mode: EDQUOT in log sets edquot=1 and logs clear guidance.
        fs::write(logs.join("att_enf.log"), "OSError: [Errno 122] Disk quota exceeded\n").unwrap();
        let enf_script = format!(
            "sudo() {{ shift; \"$@\"; }}\nFAB_QUOTA_BIN='{bin}'; _NR='{nr}'; _LOG='{log}'; ATT=att_enf; SCRATCH='{nr}/hot/jobs/att_enf'\n_HQ='enforce 610002 18253611008 1073741824'\n{funcs}\n_fab_quota_set\n_fab_quota_end 1",
            bin = fake_bin.display(), nr = root.display(), log = logs.display()
        );
        let out = Command::new("bash").args(["-c", &enf_script]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("hot-quota exceeded (EDQUOT)"), "stdout={stdout}");
        assert!(stdout.contains("--scratch-gb G"), "stdout={stdout}");
        let qfile = fs::read_to_string(logs.join("att_enf.quota")).unwrap();
        assert_eq!(qfile.trim(), "enforce 610002 1073741824 18253611008 18253611008 0 1");

        // A helper may downgrade enforcement, or fail after saving an assigning lease.
        fs::remove_file(logs.join("att_obs.quota")).unwrap();
        let downgraded = enf_script.replace("att_enf", "att_obs");
        fs::write(logs.join("att_obs.log"), "Disk quota exceeded\n").unwrap();
        let out = Command::new("bash").args(["-c", &downgraded]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read_to_string(logs.join("att_obs.quota")).unwrap().trim(), qfile_for_observe);
        for name in ["partial", "unresolved", "stuck", "malformed"] {
            fs::create_dir_all(jobs.join(name)).unwrap();
            let prelude = format!("_fab_room_rm() {{ echo removed; }}\n_fab_tl_drop() {{ :; }}\nDURABLE='{}/durable'\n{setup}\necho ran", root.display());
            let script = enf_script.replace("att_enf", name).replace("\n_fab_quota_set\n", &format!("\n{prelude}\n"))
                + "\nprintf 'lease=%s\\n' \"$_HQ_SET\"";
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(!logs.join(format!("{name}.quota")).exists(), "{name}: fabricated usage");
            match name {
                "partial" | "unresolved" => {
                    assert_eq!(out.status.code(), Some(125), "{out:?}");
                    assert!(!stdout.lines().any(|line| line == "ran"), "{stdout}");
                    assert_eq!(stdout.contains("removed"), name == "partial", "{stdout}");
                    assert_eq!(stdout.contains("clear failed"), name == "unresolved", "{stdout}");
                }
                "stuck" => assert!(stdout.contains("lease=1") && stdout.contains("clear failed"), "{stdout}"),
                _ => assert!(stdout.contains("usage unknown"), "{stdout}"),
            }
        }
        for name in ["partial", "unresolved", "stuck", "malformed", "att_obs", "att_enf"] {
            assert_eq!(logs.join(format!("{name}.quota-pending")).exists(), matches!(name, "unresolved" | "stuck"), "{name}");
        }
        assert!(jobs.join("recovered").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_lookup_row_reads_quota_v1() {
        let obs_line = "att_obs 0 0 - 0 - 0 0 0 - - - lifecycle-v1 - - resources-v1 - - absence-v1 0 quota-v1 observe 610001 1073741824 18253611008 20401094656 1 0 -";
        let obs = parse_lookup_row(obs_line).expect("parses observe quota-v1");
        let q = obs.terminal_resources.expect("terminal").hot_quota.expect("hot_quota");
        assert_eq!(q.mode, "observe");
        assert_eq!(q.gid, 610_001);
        assert_eq!(q.claim_bytes, 1_073_741_824);
        assert_eq!(q.limit_bytes, 18_253_611_008);
        assert_eq!(q.used_bytes, 20_401_094_656);
        assert!(q.over_limit);
        assert!(!q.edquot);

        let enf_line = "att_enf 0 1 - 0 - 0 0 0 - - - lifecycle-v1 - - resources-v1 - - absence-v1 0 quota-v1 enforce 610002 1073741824 18253611008 18253611008 0 1 -";
        let enf = parse_lookup_row(enf_line).expect("parses enforce quota-v1");
        let q2 = enf.terminal_resources.expect("terminal").hot_quota.expect("hot_quota");
        assert_eq!(q2.mode, "enforce");
        assert!(q2.edquot);
    }

    #[test]
    fn parse_lookup_row_reads_checkoutwrote_v1() {
        let line = "att_cw 0 0 - 0 - 0 0 0 - - - lifecycle-v1 - - resources-v1 - - absence-v1 0 checkoutwrote-v1 314572800 -";
        let obs = parse_lookup_row(line).expect("parses checkoutwrote-v1");
        let t = obs.terminal_resources.expect("terminal");
        assert_eq!(t.checkout_wrote_bytes, Some(314_572_800));
        // A row with no tag: unknown, never 0.
        let bare = "att_none 0 0 - 0 - 0 0 0 - - - lifecycle-v1 - - resources-v1 - - absence-v1 0 -";
        let obs2 = parse_lookup_row(bare).expect("parses bare row");
        assert_eq!(obs2.terminal_resources.and_then(|t| t.checkout_wrote_bytes), None);
    }

    #[test]
    fn parse_lookup_row_reads_foldwrote_v1() {
        let line = "att_fw 0 0 - 0 - 0 0 0 - - - lifecycle-v1 - - resources-v1 - - absence-v1 0 checkoutwrote-v1 314572800 foldwrote-v1 6442450944 -";
        let obs = parse_lookup_row(line).expect("parses foldwrote-v1");
        let t = obs.terminal_resources.expect("terminal");
        assert_eq!(t.checkout_wrote_bytes, Some(314_572_800));
        assert_eq!(t.fold_wrote_bytes, Some(6_442_450_944));
        // A row with no tag: unknown, never 0.
        let bare = "att_none 0 0 - 0 - 0 0 0 - - - lifecycle-v1 - - resources-v1 - - absence-v1 0 -";
        let obs2 = parse_lookup_row(bare).expect("parses bare row");
        assert_eq!(obs2.terminal_resources.and_then(|t| t.fold_wrote_bytes), None);
    }

    #[test]
    fn pack_exit_packs_foldwrote_from_the_logs_dir() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-pack-fw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("logs");
        let run = root.join("run");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        // _cb_next wrote the number beside the run's own files.
        std::fs::write(logs.join("att_fw.foldwrote"), "6442450944\n").unwrap();
        let script = format!(
            "_LOG='{log}'; _RUN='{run}'; ATT=att_fw; {funcs}\n_fab_pack_exit 0",
            log = logs.display(), run = run.display(), funcs = nr_fn("_fab_pack_exit"),
        );
        let out = std::process::Command::new("bash").args(["-c", &script]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let meta = std::fs::read_to_string(logs.join("att_fw.meta")).unwrap();
        assert!(meta.contains("foldwrote 6442450944"), "meta carries no foldwrote: {meta}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lookup_sh_reads_foldwrote_into_the_row() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-lookup-fw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("fab/logs");
        std::fs::create_dir_all(&logs).unwrap();
        // The sidecars are read for a job that ended (its .exit stands), as the node's own look does; the look reads
        // $HOME/fab/logs, so HOME stands at the root.
        std::fs::write(logs.join("att_fw.exit"), "0\n").unwrap();
        std::fs::write(logs.join("att_fw.foldwrote"), "6442450944\n").unwrap();
        let script = format!("R='{root}'; {body}", root = root.display(), body = LOOKUP_SH_BODY);
        let look = |att: &str| {
            let out = std::process::Command::new("bash").args(["-c", &script, "bash", att]).env("HOME", root.display().to_string()).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().lines().last().expect("a row").to_owned()
        };
        let row = look("att_fw");
        let obs = parse_lookup_row(&row).expect("parses the row");
        let t = obs.terminal_resources.expect("terminal");
        assert_eq!(t.fold_wrote_bytes, Some(6_442_450_944), "the number of the last line is not the number in the record: {row}");
        // A folder in memory gives 0.
        std::fs::write(logs.join("att_mem.foldwrote"), "0\n").unwrap();
        std::fs::write(logs.join("att_mem.exit"), "0\n").unwrap();
        let row = look("att_mem");
        let obs = parse_lookup_row(&row).expect("parses the row");
        assert_eq!(obs.terminal_resources.and_then(|t| t.fold_wrote_bytes), Some(0), "a folder in memory gives 0: {row}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cb_next_writes_the_folds_number_beside_the_runs_own_files() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-cb-fw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("fab/logs");
        let nr = root.join("nr");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&nr.join("hot/target/.lease")).unwrap();
        std::fs::write(nr.join("hot/target/.lease/.fold.filler"), "x").unwrap();
        // _cb_next reads the commit from $WDIR/.git/HEAD; without the file the read fails and, under -u, $commit is unbound.
        std::fs::create_dir_all(nr.join("hot/jobs/att_cb/wt/.git")).unwrap();
        std::fs::write(nr.join("hot/jobs/att_cb/wt/.git/HEAD"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        // _cb_next runs before _fab_pack_exit packs the record (both in the run's tail, the call first).
        let call = REMOTE_RUN_SH.find("[ \"$_CBFILL\" != 1 ] || _cb_next").expect("the call is wired");
        let pack = REMOTE_RUN_SH.find("_fab_pack_exit \"$RC\"").expect("and the pack");
        let fold = REMOTE_RUN_SH.find("got=$(_lay_fold ").expect("_lay_fold is called");
        let write = REMOTE_RUN_SH.find("printf '%s\\n' \"$free\" > \"$_LOG/$ATT.foldwrote\"").expect("the number is written beside the run's own files");
        assert!(call < pack && fold < write && write < pack, "the fold runs, then the number is written, then the call, then the pack");
        // _CB_PLAN, _cb_no and _cb_next, whole: the tests run the node's own text, not a copy of it.
        let start = REMOTE_RUN_SH.find("_CB_PLAN='").unwrap();
        let func = &REMOTE_RUN_SH[start..REMOTE_RUN_SH.find("_CBFILL=0; _CBM=").unwrap()];
        // One run of _cb_next with what its guards need: the file system of the hot folder, _lay_fold's exit, and
        // what it printed (n files linked, x copied, the bytes it wrote). Returns (exit, the number written).
        let run_cb = |file_system: &str, fold_rc: &str, fold_out: &str| -> (bool, Option<String>) {
            std::fs::write(logs.join("att_cb.stamps.record"), "fab-stamps 2 att_cb 0 settled\n").unwrap();
            let script = format!(
                "ATT=att_cb; RC=0; _CBFILL=1; _CBN=filler; _CBD=0; _CBB=1073741824; CTG=0; CTF=0; WTN=1; WTM='{wtm}'; CTK=filler; WDIR='{wdir}'; _CBM='{cbm}'\n\
                 _NR='{nr}'; _LOG='{log}'; _GH_LOCK=true; UNIT=; WTCR=1; _MG='{gone}'\n\
                 stat() {{\n case \"${{1:-}}\" in\n -f) echo '{fs}';;\n *) command stat \"$@\";;\n esac\n }}\n\
                 df() {{ echo 10737418240; }}\nsystemctl() {{ echo inactive; }}\n_cb_settled() {{ return 0; }}\n\
                 _ct_cap() {{ _CAP=3; }}\n_cb_mark() {{ return 0; }}\n_ct_bytes() {{ echo 6442450944; }}\n\
                 _lay_fold() {{ [ '{rc}' = 0 ] && printf '%s\\n' '{out}'; return {rc}; }}\n\
                 {func}\n_cb_next",
                wtm = logs.join("att_cb.stamps.record").display(), nr = nr.display(), log = logs.display(),
                gone = root.join("gone-scope").display(), wdir = nr.join("hot/jobs/att_cb/wt").display(),
                cbm = logs.join("att_cb.stamps").display(),
                fs = file_system, rc = fold_rc, out = fold_out, func = func,
            );
            let out = std::process::Command::new("bash").args(["-uc", &script]).output().unwrap();
            let wrote = std::fs::read_to_string(logs.join("att_cb.foldwrote")).ok().map(|s| s.trim().to_owned());
            (out.status.success(), wrote)
        };
        // The hot folder on the drive: the number of the last line of _lay_fold is the number in the record.
        assert_eq!(run_cb("ext4", "0", "5 3 6442450944"), (true, Some("6442450944".to_owned())), "the fold's number is written beside the run's own files");
        // A folder in memory gives 0.
        assert_eq!(run_cb("tmpfs", "0", "5 3 6442450944"), (true, Some("0".to_owned())), "a folder in memory gives 0");
        // Nothing where no folder was made: _lay_fold ends not 0.
        std::fs::remove_file(logs.join("att_cb.foldwrote")).ok();
        assert_eq!(run_cb("ext4", "1", ""), (false, None), "nothing where no folder was made");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pack_exit_packs_checkwrote_from_the_logs_dir() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-pack-cw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("logs");
        let run = root.join("run");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        // CHECKOUT_WT_SH wrote the number beside the run's own files, before the run began.
        std::fs::write(logs.join("att_cw.checkwrote"), "314572800\n").unwrap();
        let script = format!(
            "_LOG='{log}'; _RUN='{run}'; ATT=att_cw; {funcs}\n_fab_pack_exit 0",
            log = logs.display(), run = run.display(), funcs = nr_fn("_fab_pack_exit"),
        );
        let out = std::process::Command::new("bash").args(["-c", &script]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let meta = std::fs::read_to_string(logs.join("att_cw.meta")).unwrap();
        assert!(meta.contains("checkwrote 314572800"), "meta carries no checkwrote: {meta}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_too_large_end_names_the_limit_and_the_word_that_raises_it() {
        // The line is in the script, and the call is wired into the run's tail beside the other end-notes.
        assert!(REMOTE_RUN_SH.contains("_fab_file_too_large_end() {"), "the file-too-large note is defined");
        assert!(REMOTE_RUN_SH.contains("Ask for more with --scratch-gb G"), "the line names the word that raises it");
        assert!(REMOTE_RUN_SH.contains("_FSCAP / 1048576"), "the line reads the limit from _FSCAP");
        // The call sits beside _fab_tmp_end, inside _fab_run where _FSCAP is still in scope.
        let call = REMOTE_RUN_SH.find("_fab_file_too_large_end \"$RC\"").expect("the call is wired");
        let tmp_end = REMOTE_RUN_SH.find("_fab_tmp_end \"$RC\"").expect("_fab_tmp_end is there");
        assert!(call > tmp_end, "the file-too-large note runs after the tmp note, in the run's tail");

        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-filetoolarge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let logs = root.join("home/fab/logs");
        fs::create_dir_all(&logs).unwrap();
        let start = REMOTE_RUN_SH.find("_fab_file_too_large_end() {").unwrap();
        let end = start + REMOTE_RUN_SH[start..].find("\n}\n").unwrap() + 3;
        let func = &REMOTE_RUN_SH[start..end];
        for (key, cap, why, rc, log, want) in [
            ("errno27", 62914560u64, "the room left on this box", 1, "OSError: [Errno 27] File too large\n", true),   // the reported job: 60 GiB cap
            ("plainwords", 62914560, "the room left on this box", 1, "cp: cannot create: File too large\n", true),
            ("beyondtail", 62914560, "the room left on this box", 1, &format!("{}\nOSError: [Errno 27] File too large\n", "x".repeat(1024)), true), // within last 200 lines
            ("askwins", 67108864, "what this job asked for with --scratch-gb", 1, "OSError: [Errno 27] File too large\n", true),
            ("floorwins", 33554432, "the 32 GB floor, not the room left on this box", 1, "OSError: [Errno 27] File too large\n", true),
            ("nowhy", 62914560, "", 1, "OSError: [Errno 27] File too large\n", true),  // the cap's source unknown: say nothing of the room
            ("greenrc", 62914560, "", 0, "OSError: [Errno 27] File too large\n", false),      // ended green: no line
            ("nowords", 62914560, "", 1, "assertion failed\n", false),                         // failed for another reason: no line
            ("nocap", 0, "", 1, "OSError: [Errno 27] File too large\n", false),                // no cap set: nothing of fab's to name
        ] {
            fs::write(logs.join(format!("{key}.log")), log).unwrap();
            let script = format!("{func}\n_LOG='{l}'; ATT={key}; _FSCAP={cap}; _FSCAPWHY='{why}'\n_fab_file_too_large_end {rc}",
                l = logs.display(), key = key, cap = cap, why = why, rc = rc);
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "{key}: {out:?}");
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            assert_eq!(said.contains("Ask for more with --scratch-gb G"), want, "{key}: {said}");
            if want && !why.is_empty() {
                assert!(said.contains(why), "{key}: {said}");
            }
            if want && why.is_empty() {
                // The source is unknown: the words must not name the room, which is only one of the three.
                assert!(!said.contains("the room left on this box"), "{key}: {said}");
            }
            if want && cap == 62_914_560 {
                // 62914560 blocks is 60 GiB (1048576 blocks per GiB): the line names it.
                assert!(said.contains("60 GB"), "{key}: {said}");
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// A box with RAM to spare can hold a slice at its limit, and compile temps are shmem charged there: the wrapper
    /// reads the slices above its job, not the job and the box alone.
    #[test]
    fn a_compiles_ram_temps_stay_out_of_a_slice_with_no_room_for_them() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-rustc-ram-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let slice = root.join("cg/user.slice/fab.slice");
        for d in [slice.join("job.scope"), root.join("shm")] { fs::create_dir_all(d).unwrap(); }
        let (_, rest) = SANDBOX_SH.split_once("<<'_FAB_RUSTC_EOF'\n").expect("the wrapper opens");
        let (body, _) = rest.split_once("\n_FAB_RUSTC_EOF").expect("the wrapper ends");
        let at = |p: &str| root.join(p).display().to_string();
        let body = body.replace("/proc/meminfo", &at("meminfo")).replace("/sys/fs/cgroup", &at("cg"));
        fs::write(root.join("wrap"), format!("MIN_GB=8\nCG={}\nAT={}\nstat() {{ echo 4 4 {GIB}; }}\n{body}\n", slice.join("job.scope").display(), at("shm"))).unwrap();
        // (the box's free GiB, the slice's limit, its anonymous memory, its shmem, whether the temps go to RAM); 30 GiB of files
        // are the slice's to give back, and an eighth of 110 is 13.75.
        for (free, max, anon, shmem, ram) in [
            (100, Some(110), 90, 0, true), (100, Some(110), 100, 0, false), (100, Some(110), 50, 10, true),
            (100, Some(110), 45, 55, false), (100, None, 500, 0, true), (4, Some(110), 0, 0, false),
        ] {
            fs::write(root.join("meminfo"), format!("MemTotal: 1 kB\nMemAvailable: {} kB\n", free * MIB)).unwrap();
            fs::write(slice.join("memory.max"), max.map_or("max\n".to_owned(), |g: u64| format!("{}\n", g * GIB))).unwrap();
            fs::write(slice.join("memory.stat"), format!("anon {}\nfile {}\nkernel 0\nshmem {}\nfile_mapped 0\n", anon * GIB, (30 + shmem) * GIB, shmem * GIB)).unwrap();
            let out = Command::new("bash").arg(root.join("wrap")).args(["echo", "--crate-name", "x", "--crate-type", "lib",
                "--emit=dep-info,metadata,link", "-C", "extra-filename=-1", "--out-dir", "/t/debug/deps"]).env("CARGO_CRATE_NAME", "x").output().unwrap();
            assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
            let call = String::from_utf8_lossy(&out.stdout).into_owned();
            let named = format!("--emit=dep-info=/t/debug/deps/x-1.d,metadata=/t/debug/deps/libx-1.rmeta,link=/t/debug/deps/libx-1.rlib -C extra-filename=-1 --out-dir {}/fab-rustc.", at("shm"));
            let plain = "--emit=dep-info,metadata,link -C extra-filename=-1 --out-dir /t/debug/deps\n";
            assert!(if ram { call.contains(&named) } else { call.ends_with(plain) }, "free {free}, max {max:?}, anon {anon}, shmem {shmem}: {call}");
        }
    }

    /// The run asks systemd whether its own scope lost a process to the kernel's out-of-memory kill, once the scope has ended:
    /// it names the cgroup above it whose limit was met since the start and the biggest user then, and the lookup reads it.
    #[test]
    fn an_out_of_memory_kill_is_named_with_the_limit_and_the_biggest_user_and_read_back_by_the_lookup() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-oom-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let logs = root.join("home/fab/logs");
        let ud = "user.slice/user-1.slice/user@1.service";
        let put = |rel: &str, file: &str, text: String| { let d = root.join("cg").join(rel); fs::create_dir_all(&d).unwrap(); fs::write(d.join(file), text).unwrap(); };
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(root.join("proc")).unwrap();
        fs::write(root.join("proc/meminfo"), "MemTotal:       4194304 kB\n").unwrap();
        for (d, max) in [("user.slice", 3 * GIB), (&format!("{ud}/fab.slice"), 2 * GIB)] { put(d, "memory.max", format!("{max}\n")); }
        let slice = format!("{ud}/fab.slice");
        for (d, mb) in [(format!("{slice}/fab-att_x.scope"), 700), (format!("{ud}/app.slice/model.service"), 900), ("system.slice/docker-1.scope".to_owned(), 100)] {
            put(&d, "memory.current", format!("{}\n", mb * MIB));
        }
        let from = REMOTE_RUN_SH.find("_fab_oom_count() {").unwrap();
        let end = REMOTE_RUN_SH.find("_fab_resources() {").unwrap();
        let func = &REMOTE_RUN_SH[from..end];
        let user = |limit: &str, bytes: u64, biggest: &str, mb: u64, held: u64| Some(OomKill { limit: limit.into(), limit_bytes: bytes, biggest: biggest.into(), biggest_bytes: mb * MIB, held_bytes: held * MIB });
        let own = |held: u64| format!("oom-kill\nMemoryPeak={}", held * MIB);
        let (near, far) = (own(500), own(300));
        for (key, result, rc, rises, held, props, want) in [
            ("slice", "oom-kill", 101, slice.as_str(), 500, "", user("fab.slice", 2 * GIB, "model.service", 900, 500)),
            ("above", "oom-kill", 143, "user.slice", 1000, "", user("user.slice", 3 * GIB, "this-job", 1000, 1000)),
            ("whole", "oom-kill", 143, "", 500, "", user("box", 4 * GIB, "model.service", 900, 500)),
            ("own", near.as_str(), 137, "below", 500, "MemoryHigh=1,MemoryMax=536870912", user("job", 512 * MIB, "this-job", 500, 500)),
            ("own-unread-peak", "oom-kill\nMemoryPeak=[not set]", 137, "below", 500, "MemoryMax=536870912", user("job", 512 * MIB, "this-job", 500, 500)),
            // The whole box ran out: the job's own limit was not met, though its page cache may have filled it. Nor by a neighbour's.
            ("box-beside-a-limit", near.as_str(), 137, "", 500, "MemoryMax=536870912", user("box", 4 * GIB, "model.service", 900, 500)),
            ("neighbours-limit", far.as_str(), 137, "below", 300, "MemoryMax=536870912", user("box", 4 * GIB, "model.service", 900, 300)),
            ("beside", "success", 101, slice.as_str(), 500, "", None),
            ("stopped", "timeout", 143, "user.slice", 500, "", None),
            ("green", "oom-kill", 0, slice.as_str(), 500, "", None),
        ] {
            for d in ["user.slice", &slice] { for f in ["memory.events.local", "memory.events"] { put(d, f, "low 0\noom 3\noom_kill 0\n".to_owned()); } }
            fs::write(logs.join(format!("{key}.cgroup")), format!("{}\n", root.join("cg").join(&slice).join(format!("fab-{key}.scope")).display())).unwrap();
            fs::write(logs.join(format!("{key}.memjob")), format!("{} 9\n", held * MIB)).unwrap();
            fs::write(logs.join(format!("{key}.exit")), format!("{rc}\n")).unwrap();
            let (at, file) = if rises == "below" { (slice.as_str(), "memory.events") } else { (rises, "memory.events.local") };
            let rise = if rises.is_empty() { String::new() } else { format!("printf 'low 0\\noom 4\\n' > '{}'", root.join("cg").join(at).join(file).display()) };
            // The first answer comes while systemd is still ending the scope.
            let script = format!("systemctl() {{ [ -e '{r}/{key}.asked' ] && printf 'ActiveState=failed\nResult={result}\n' || {{ : > '{r}/{key}.asked'; printf 'ActiveState=active\nResult=success\n'; }}; }}\n\
                _fab_nap() {{ :; }}\n{func}\nset -u; _LOG='{l}'; ATT={key}; UNIT=fab-{key}; PROPS='{props}'\n_fab_oom_base\n{rise}\n_fab_oom_end {rc}\n", r = root.display(), l = logs.display());
            let out = Command::new("bash").args(["-c", &script]).env("FAB_CGROUP_ROOT", root.join("cg")).env("FABD_PROC_ROOT", root.join("proc")).output().unwrap();
            assert!(out.status.success() && out.stderr.is_empty(), "{key}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout).contains("the kernel killed a process of this job for want of memory"), want.is_some(), "{key}: {out:?}");
            let row = Command::new("bash").args(["-c", &lookup_sh(), "lookup", key]).env("HOME", root.join("home")).env("R", root.join("node")).output().unwrap();
            let rows = String::from_utf8_lossy(&row.stdout).into_owned();
            let seen = rows.lines().nth(1).and_then(parse_lookup_row).expect("row");
            assert_eq!((seen.python.as_str(), seen.terminal_resources.and_then(|t| t.oom)), ("-", want), "{key}: {rows}");
        }
        // One row carries the kill beside the run's steps and its RAM tmp, each read back as its own and none as the interpreter.
        fs::write(logs.join("slice.kinds"), "compile:2:1000:0:300\n").unwrap();
        fs::write(logs.join("slice.tmpuse"), "4096 8192 0\n").unwrap();
        fs::write(logs.join("slice.view"), "2 40 1 /srv,/opt/sdk\n").unwrap();
        fs::write(logs.join("slice.python"), "python3.13\n").unwrap();
        let row = Command::new("bash").args(["-c", &lookup_sh(), "lookup", "slice"]).env("HOME", root.join("home")).env("R", root.join("node")).output().unwrap();
        let seen = String::from_utf8_lossy(&row.stdout).lines().nth(1).and_then(parse_lookup_row).expect("row");
        let t = seen.terminal_resources.expect("resources");
        assert_eq!((t.steps.len(), t.tmp.map(|t| t.size_bytes), t.oom.map(|o| o.limit), seen.python.as_str()), (1, Some(8192), Some("fab.slice".to_owned()), "python3.13"));
        let seen = |logs: &Path, word: &str| {
            fs::write(logs.join("slice.view"), word).unwrap();
            let row = Command::new("bash").args(["-c", &lookup_sh(), "lookup", "slice"]).env("HOME", root.join("home")).env("R", root.join("node")).output().unwrap();
            String::from_utf8_lossy(&row.stdout).lines().nth(1).and_then(parse_lookup_row).expect("row").terminal_resources.expect("resources").view
        };
        let view = |used, watched, blind, paths: &[&str]| Some(crate::job_view::Outside { used, watched, blind, paths: paths.iter().map(|p| (*p).to_owned()).collect() });
        assert_eq!(seen(&logs, "2 40 1 /srv,/opt/sdk\n"), view(2, 40, 1, &["/srv", "/opt/sdk"]));
        assert_eq!(seen(&logs, "0 40 0 -\n"), view(0, 40, 0, &[]), "a job that used nothing outside was watched all the same");
        for torn in ["", "2 40\n", "2 40 1 $(x)\n", "2 40 1 /srv more\n", "x 40 1 /srv\n"] { assert_eq!(seen(&logs, torn), None, "{torn:?}"); }
        let _ = fs::remove_dir_all(&root);
    }

    /// A spilled land gate's warm target arms in REMOTE_RUN_SH _ct_lease (engine SpillTarget, placement.spill_warm_wait_s):
    /// in place on the hot store when a slot of its repo there holds bytes and the hub said in place; else a slot beside
    /// its room on the overflow volume, which the hot store's readings never name; with none free it waits the setting,
    /// then builds cold, saying so. A job that did not spill leases on the hot store as before.
    #[test]
    fn ct_lease_keeps_a_spilled_land_gate_warm_in_place_on_the_overflow_volume_or_after_its_wait() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-spill-lease-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (hot, logs, vol) = (root.join("hot/target"), root.join("logs"), root.join("vol"));
        for d in [&hot, &logs, &vol.join("fab-spill/att_g"), &root.join("hot/jobs")] { fs::create_dir_all(d).unwrap(); }
        std::os::unix::fs::symlink(vol.join("fab-spill/att_g"), root.join("hot/jobs/att_g")).unwrap();
        let funcs = ["_ct_bytes", "_ct_near", "_ct_order", "_ct_cap", "_ct_try", "_ct_lease"].map(nr_fn).concat();
        // One lease: prints the slot, its volume and the root it was leased under, or cold, then what _ct_lease said.
        let lease = |spill_wait: &str, min_held: &str, slots: u32| {
            let script = format!(
                "{funcs}_fab_tl_drop() {{ :; }}\n_GH_LOCK={GATE_LOCK_CMD}; _NR={r}; _LOG={r}/logs; ATT=att_g; GATE=; AGRACE=9999\n\
                 CTK=repo; CTN={slots}; CTR=0; CTG=0; CTS=job.target_slot_max_gb; CTW=30; CTP=100; CTX=5; CTF=0; CTO={spill_wait}; CTI={min_held}; CTE=0; _CT_CLOSEST_S=5; _CT_CLOSEST_PCT=50\n\
                 WTFD=; WTN=; WTS=; WTL=-; WTT=; WTH=; WTV=; CTT={r}/hot/target; SCRATCH={r}/hot/jobs/$ATT; WDIR=$SCRATCH/wt\n\
                 exec 3</dev/null\nif _ct_lease; then echo \"LEASED $WTS|$WTV|$CTT\"; else echo COLD; fi\n",
                r = shell_quote(root.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let free = || { let _ = fs::remove_dir_all(hot.join(".lease")); let _ = fs::remove_dir_all(vol.join("fab-spill/.target/.lease")); };
        let (hot_s, ovf) = (hot.display().to_string(), vol.join("fab-spill/.target").display().to_string());

        // No slot of its repo holds bytes on the hot store: a slot is made beside its room on the overflow volume.
        let out = lease("5", "1", 2);
        assert!(out.contains(&format!("LEASED {ovf}/repo|overflow|{ovf}")), "{out}");
        assert!(out.contains("on the overflow volume"), "{out}");
        free();
        // Its repo's slot holds bytes on the hot store and the hub said in place: that slot, in place.
        fs::create_dir_all(hot.join("repo")).unwrap();
        fs::write(hot.join("repo/unit.rlib"), "built\n").unwrap();
        let out = lease("5", "1", 2);
        assert!(out.contains(&format!("LEASED {hot_s}/repo||{hot_s}")), "{out}");
        assert!(out.contains("in place on the hot store"), "{out}");
        free();
        // A smaller slot than placement budgeted, even with a stale large cached reading, cannot be taken in place.
        fs::create_dir_all(hot.join(".lease")).unwrap();
        fs::write(hot.join(".lease/repo.0.bytes"), "2097152\n").unwrap();
        let out = lease("5", "1048576", 2);
        assert!(out.contains(&format!("LEASED {ovf}/repo|overflow|{ovf}")), "{out}");
        assert!(!hot.join("repo.1").exists());
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0.bytes")).unwrap(), "2097152\n");
        // A qualifying alternate is usable; after a trim even a stale cached reading cannot revive it.
        fs::create_dir_all(hot.join("repo.1")).unwrap();
        fs::write(hot.join("repo.1/unit.rlib"), vec![42u8; 2 << 20]).unwrap();
        let out = lease("5", "1048576", 2);
        assert!(out.contains(&format!("LEASED {hot_s}/repo.1||{hot_s}")), "{out}");
        fs::remove_file(hot.join("repo.1/unit.rlib")).unwrap();
        fs::write(hot.join(".lease/repo.1.bytes"), "2097152\n").unwrap();
        let out = lease("5", "1048576", 2);
        assert!(out.contains(&format!("LEASED {ovf}/repo|overflow|{ovf}")), "{out}");
        // At a one-byte minimum even the directory metadata could pass du. Keep slot zero busy.
        fs::write(logs.join("att_other.spec"), "").unwrap();
        fs::write(hot.join(".lease/repo.0"), "att_other\n").unwrap();
        let out = lease("5", "1", 2);
        assert!(out.contains(&format!("LEASED {ovf}/repo|overflow|{ovf}")), "{out}");
        fs::remove_dir(hot.join("repo.1")).unwrap();
        free();
        // The hub said the hot store cannot hold its growth: never in place, the overflow volume's slot.
        let out = lease("5", "0", 2);
        assert!(out.contains(&format!("LEASED {ovf}/repo|overflow|{ovf}")), "{out}");
        free();
        // Every slot taken, in place and on the overflow volume: it waits the setting, then builds cold, saying so.
        fs::write(logs.join("att_other.spec"), "").unwrap();
        for lock in [hot.join(".lease"), vol.join("fab-spill/.target/.lease")] {
            fs::create_dir_all(&lock).unwrap();
            fs::write(lock.join("repo.0"), "att_other\n").unwrap();
        }
        let start = std::time::Instant::now();
        let out = lease("2", "1", 1);
        assert!(out.trim_end().ends_with("COLD"), "{out}");
        assert!(out.contains("waits up to 2 s for one (placement.spill_warm_wait_s)"), "{out}");
        assert!(out.contains("(placement.spill_warm_wait_s 2); this spilled land gate builds cold in its own target"), "{out}");
        // Bash's SECONDS ticks whole seconds, so two of them are over one real second.
        assert!(start.elapsed() > Duration::from_secs(1), "it waited the setting: {:?}", start.elapsed());
        free();
        // A job that did not spill leases on the hot store as before, a new slot beside the one held.
        fs::create_dir_all(hot.join(".lease")).unwrap();
        fs::write(hot.join(".lease/repo.0"), "att_other\n").unwrap();
        let out = lease("", "0", 2);
        assert!(out.contains(&format!("LEASED {hot_s}/repo.1||{hot_s}")), "{out}");
        free();

        // Each root's slots go closest last checkout first (_ct_order), in place, beside the room and with no spill alike.
        let wt = vol.join("fab-spill/att_g/wt");
        fs::create_dir_all(&wt).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).current_dir(&wt).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        let commit = |files: &[&str], text: &str| {
            for f in files { fs::write(wt.join(f), text).unwrap(); }
            git(&["add", "."]);
            git(&["commit", "-q", "-m", text]);
            git(&["rev-parse", "HEAD"])
        };
        let far = commit(&["a", "b", "c"], "1");
        let near = commit(&["a", "b"], "2");
        let tip = commit(&["a"], "3");
        git(&["checkout", "-q", "--detach", &tip]);
        for (wait, min_held, slots) in [("5", "1", &hot), ("5", "0", &vol.join("fab-spill/.target")), ("", "0", &hot)] {
            fs::create_dir_all(slots.join(".lease")).unwrap();
            let id = |slot: &str| { let m = fs::metadata(slots.join(slot)).unwrap(); format!("{}:{}", m.dev(), m.ino()) };
            for (n, slot, last) in [(0, "repo", &far), (1, "repo.1", &near)] {
                fs::create_dir_all(slots.join(slot)).unwrap();
                fs::write(slots.join(slot).join("unit.rlib"), "built\n").unwrap();
                fs::write(slots.join(format!(".lease/repo.{n}")), format!("att_done\n{last} {}\n", id(slot))).unwrap();
                fs::write(slots.join(format!(".lease/repo.{n}.bytes")), "4096\n").unwrap();
            }
            let out = lease(wait, min_held, 2);
            assert!(out.contains(&format!("LEASED {}/repo.1|", slots.display())), "wait {wait:?} minimum {min_held}: {out}");
            assert!(out.contains("its last checkout is 1 files from it"), "{out}");
            assert_eq!(fs::read_to_string(slots.join(".lease/repo.1")).unwrap(), format!("att_g\n{near} {}\n", id("repo.1")));
            free();
        }
        // Many changed files in a crate nothing is built on are nearer than one in a crate the others are built on.
        for (dir, manifest) in [("low", "[package]\nname = \"low\"\n"), ("mid", "[package]\nname = \"mid\"\n[dependencies]\nlow = { path = \"../low\" }\n"),
            ("top", "[package]\nname = \"top\"\n[dependencies]\nmid.workspace = true\n")] {
            fs::create_dir_all(wt.join(dir).join("src")).unwrap();
            fs::write(wt.join(dir).join("Cargo.toml"), manifest).unwrap();
        }
        let low = commit(&["low/src/lib.rs", "top/src/a.rs", "top/src/b.rs"], "4");
        let tip = commit(&["low/src/lib.rs"], "5");
        let top = commit(&["top/src/a.rs", "top/src/b.rs"], "6");
        git(&["checkout", "-q", "--detach", &tip]);
        let lease_pair = |a: &str, b: &str| {
            for (n, slot, last) in [(0, "repo", a), (1, "repo.1", b)] {
                let m = fs::metadata(hot.join(slot)).unwrap();
                fs::create_dir_all(hot.join(".lease")).unwrap();
                fs::write(hot.join(format!(".lease/repo.{n}")), format!("att_done\n{last} {}:{}\n", m.dev(), m.ino())).unwrap();
                fs::write(hot.join(format!(".lease/repo.{n}.bytes")), "4096\n").unwrap();
            }
        };
        lease_pair(&low, &top);
        let out = lease("", "0", 2);
        assert!(out.contains(&format!("LEASED {}/repo.1|", hot.display())), "{out}");
        assert!(out.contains("2 files from it, 1 of the project's crates to rebuild"), "{out}");
        let locked = commit(&["Cargo.lock"], "7");
        git(&["checkout", "-q", "--detach", &tip]);
        let both = commit(&["Cargo.lock", "mid/Cargo.toml"], "8");
        git(&["checkout", "-q", "--detach", &tip]);
        for (a, b, want, says) in [(low.as_str(), locked.as_str(), "repo", "1 files from it, 3 of the project's crates to rebuild"),
            (low.as_str(), both.as_str(), "repo.1", "2 files from it, 2 of the project's crates to rebuild")] {
            lease_pair(a, b);
            let out = lease("", "0", 2);
            assert!(out.contains(&format!("LEASED {}/{want}|", hot.display())), "{out}");
            assert!(out.contains(says), "{out}");
        }
        lease_pair(&tip, &low);
        let units = ["debug/.fingerprint/low-1111111111111111", "debug/build/mid/2222222222222222"];
        fs::write(hot.join(".lease/.units.repo.k1"), units.join("\n") + "\n").unwrap();
        for u in units { fs::create_dir_all(hot.join("repo.1").join(u)).unwrap(); }
        let out = lease("", "0; CTB=k1", 2);
        assert!(out.contains(&format!("LEASED {}/repo.1|", hot.display())) && out.contains("slot 1 leased: it holds 2 of the 2 units"), "{out}");
        lease_pair(&tip, &low);
        let out = lease("", "0; CTB=k2", 2);
        assert!(out.contains(&format!("LEASED {}/repo|", hot.display())) && out.contains("no record yet") && out.contains("0 files from it"), "no list of this kind: {out}");
        lease_pair(&tip, &low);
        let out = lease("", "0; CTB=k2; CTY=k1", 2);
        assert!(out.contains(&format!("LEASED {}/repo.1|", hot.display())) && out.contains("2 of the 2 units a build like this one"), "a new kind takes the list of a build like it: {out}");
        // Same checkout and units: prefer the slot this exact part used, not the lowest number.
        let last_part = |kind: &str| {
            lease_pair(&tip, &tip);
            let l = hot.join(".lease/repo.1");
            fs::write(&l, format!("{}{kind} 123\n", fs::read_to_string(&l).unwrap())).unwrap();
        };
        for u in units { fs::create_dir_all(hot.join("repo").join(u)).unwrap(); }
        last_part("k1");
        let out = lease("", "0; CTB=k1", 2);
        assert!(out.contains("slot 1 leased") && out.contains("same build kind"), "{out}");
        last_part("k1");
        let out = lease("", "0; CTB=k2; CTY=k1", 2);
        assert!(out.contains("slot 0 leased"), "a family match is not the same part: {out}");
        last_part("k1");
        fs::remove_dir_all(hot.join("repo.1").join(units[0])).unwrap();
        let out = lease("", "0; CTB=k1", 2);
        assert!(out.contains("slot 0 leased"), "better coverage wins: {out}");
        fs::remove_dir_all(hot.join("repo")).unwrap();
        fs::remove_dir_all(hot.join("repo.1")).unwrap();
        free();
        let out = lease("", "0; CTB=k1", 1);
        assert!(out.contains("slot 0 leased, empty") && !out.contains("warm target slot"), "{out}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ct_lease_zero_wait_and_impossible_overflow_fallback_immediately_and_records_wait_file() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-spill-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (hot, logs, vol) = (root.join("hot/target"), root.join("logs"), root.join("vol"));
        for d in [&hot, &logs, &vol.join("fab-spill/att_g"), &root.join("hot/jobs")] { fs::create_dir_all(d).unwrap(); }
        std::os::unix::fs::symlink(vol.join("fab-spill/att_g"), root.join("hot/jobs/att_g")).unwrap();
        let funcs = ["_ct_bytes", "_ct_near", "_ct_order", "_ct_cap", "_ct_try", "_ct_lease"].map(nr_fn).concat();
        let run = |spill_wait: &str, min_held: &str, scratch_expr: &str, extra: &str| {
            let script = format!(
                "{funcs}_fab_tl_drop() {{ :; }}\n_GH_LOCK={GATE_LOCK_CMD}; _NR={r}; _LOG={r}/logs; ATT=att_g; GATE=; AGRACE=9999\n\
                 CTK=repo; CTN=1; CTR=0; CTG=0; CTS=job.target_slot_max_gb; CTW=30; CTP=100; CTX=5; CTF=0; CTO={spill_wait}; CTI={min_held}; CTE=0\n\
                 WTFD=; WTN=; WTS=; WTL=-; WTT=; WTH=; WTV=; CTT={r}/hot/target; SCRATCH={scratch_expr}\n\
                 exec 3</dev/null\n{extra}\nif _ct_lease; then echo \"LEASED $WTS|$WTV|$CTT\"; else echo COLD; fi\n\
                 if [ -e \"$_LOG/$ATT.wait\" ]; then echo WAIT_STALE; else echo WAIT_CLEAN; fi\n",
                r = shell_quote(root.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        fs::write(logs.join("att_other.spec"), "").unwrap();
        for lock in [hot.join(".lease"), vol.join("fab-spill/.target/.lease")] {
            fs::create_dir_all(&lock).unwrap();
            fs::write(lock.join("repo.0"), "att_other\n").unwrap();
        }
        // (a) CTO=0 must fall back to cold immediately without announcing a wait or sleeping a poll cycle.
        let out = run("0", "1", &format!("{}/hot/jobs/$ATT", shell_quote(root.to_str().unwrap())), "");
        assert!(out.contains("COLD") && out.contains("WAIT_CLEAN"), "{out}");
        assert!(!out.contains("waits up to 0 s"), "CTO=0 must not enter wait loop: {out}");

        // (b) CTI=0 with no overflow target root (plain dir, not a fab-spill symlink) can never lease any slot;
        // must fall back immediately instead of burning placement.spill_warm_wait_s.
        fs::create_dir_all(root.join("hot/jobs/plain")).unwrap();
        let out = run("3", "0", &format!("{}/hot/jobs/plain", shell_quote(root.to_str().unwrap())), "");
        assert!(out.contains("COLD") && out.contains("WAIT_CLEAN"), "{out}");
        assert!(!out.contains("waits up to 3 s"), "impossible overflow-only wait must fall back immediately: {out}");

        // (c) While actually waiting (CTO=1), $_LOG/$ATT.wait must record the warm-target wait and be cleaned up on exit.
        let watch = "( for _ in $(seq 200); do [ -r \"$_LOG/$ATT.wait\" ] && { echo \"SAW_WAIT=$(cat \"$_LOG/$ATT.wait\")\"; break; }; sleep 0.05; done ) &";
        let out = run("1", "1", &format!("{}/hot/jobs/$ATT", shell_quote(root.to_str().unwrap())), watch);
        assert!(out.contains("SAW_WAIT=spill-warm-target"), "seat/observer wait marker must be written during wait: {out}");
        assert!(out.contains("WAIT_CLEAN"), "wait marker must be removed when _ct_lease returns: {out}");

        // A spilled ordinary job (CTE=1, engine SpillTarget::Idle) takes such a slot on either volume; it makes none,
        // waits for none, and leaves the last one to a gate (CTR=1, job.target_slots_reserve).
        let ovf = vol.join("fab-spill/.target");
        let slot = |dir: PathBuf| { fs::create_dir_all(&dir).unwrap(); fs::write(dir.join("unit.rlib"), vec![7u8; 2 << 20]).unwrap(); dir };
        let idle = |set: &str| run("0", "1048576", &format!("{}/hot/jobs/$ATT", shell_quote(root.to_str().unwrap())), &format!("CTN=3; CTR=1; CTE=1; {set}"));
        let out = idle("");
        assert!(out.contains("COLD") && !out.contains("land gate") && !hot.join("repo.1").exists() && !ovf.join("repo.1").exists(), "{out}");
        for want in [slot(hot.join("repo.1")), slot(ovf.join("repo.1"))] {
            let out = idle("");
            assert!(out.contains(&format!("LEASED {}|", want.display())) && !out.contains("land gate"), "{out}");
            fs::write(want.parent().unwrap().join(".lease/repo.1"), "att_other\n").unwrap();
        }
        let last = slot(hot.join("repo.2"));
        assert!(idle("").contains("COLD"));
        assert!(idle("CTE=0; GATE=1").contains(&format!("LEASED {}|", last.display())));
        let _ = fs::remove_dir_all(&root);
    }

    /// danger: stuck: every job on a node fails at once when _ct_order falls back to unmade slot 0 on empty _CTC, missing commit, or diff-tree timeout despite surely_warm charging a warm slot.
    #[test]
    fn ct_order_keeps_warm_slots_ahead_of_unmade_slot_zero_without_diff_ranking() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-ct-order-warm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let hot = root.join("hot/target");
        fs::create_dir_all(hot.join(".lease")).unwrap();
        for (n, dir, bytes) in [(1, "repo.1", 2000), (2, "repo.2", 300), (3, "repo.3", 1000)] {
            fs::create_dir_all(hot.join(dir)).unwrap();
            fs::write(hot.join(format!(".lease/repo.{n}.bytes")), format!("{bytes}\n")).unwrap();
        }
        let funcs = ["_ct_near", "_ct_order"].map(nr_fn).concat();
        let order = |setup: &str| {
            let script = format!(
                "{funcs}CTK=repo; _CT_CLOSEST_S=2; _CT_CLOSEST_PCT=50; _CTC=; WDIR={r}/no-git; declare -A _CTD=()\n\
                 {setup}\n_ct_order {h} 4\necho \"ORD=${{_ORD[*]}}\"\n",
                r = shell_quote(root.to_str().unwrap()), h = shell_quote(hot.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        // (a) Empty _CTC (custom workdir / no git checkout): warm slots 1 and 3 stay ahead of unmade 0 and cold 2.
        assert_eq!(order(""), "ORD=1 3 0 2");
        // (b) _CTC set, but .lease files have no line-2 commit/inode: warm slots 1 and 3 still stay ahead of 0 and 2.
        for n in [1, 2, 3] { fs::write(hot.join(format!(".lease/repo.{n}")), "att_done\n").unwrap(); }
        assert_eq!(order("_CTC=0123456789abcdef0123456789abcdef01234567"), "ORD=1 3 0 2");
        // (c) _CTC set and .lease has commit+inode, but git diff-tree fails/times out (missing git dir): warm slots 1 and 3 still stay ahead of 0 and 2.
        for (n, dir) in [(1, "repo.1"), (3, "repo.3")] {
            let m = fs::metadata(hot.join(dir)).unwrap();
            fs::write(hot.join(format!(".lease/repo.{n}")), format!("att_done\nfedcba9876543210fedcba9876543210fedcba98 {}:{}\n", m.dev(), m.ino())).unwrap();
        }
        assert_eq!(order("_CTC=0123456789abcdef0123456789abcdef01234567"), "ORD=1 3 0 2");
        // (d) _CT_CLOSEST_S=0 (closest-first disabled): lowest-first 0 1 2 3 stands.
        assert_eq!(order("_CT_CLOSEST_S=0"), "ORD=0 1 2 3");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ct_lease_keeps_prior_commit_when_run_builds_no_units_and_advances_when_it_does() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-lease-poison-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (hot, logs, wt) = (root.join("hot/target"), root.join("logs"), root.join("hot/jobs/att_run/wt"));
        for d in [&hot.join(".lease"), &logs, &wt] { fs::create_dir_all(d).unwrap(); }
        let git = |args: &[&str]| {
            let out = Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(args).current_dir(&wt).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        for (dir, m) in [("low", "[package]\nname = \"low\"\n"), ("mid", "[package]\nname = \"mid\"\n[dependencies]\nlow = { path = \"../low\" }\n")] {
            fs::create_dir_all(wt.join(dir).join("src")).unwrap();
            fs::write(wt.join(dir).join("Cargo.toml"), m).unwrap();
            fs::write(wt.join(dir).join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        }
        fs::write(wt.join("script.py"), "print(0)\n").unwrap();
        git(&["add", "."]); git(&["commit", "-q", "-m", "base"]);
        let commit = |f: &str, body: &str| { fs::write(wt.join(f), body).unwrap(); git(&["add", "."]); git(&["commit", "-q", "-m", f]); git(&["rev-parse", "HEAD"]) };
        let (c_far, c_near, c_tip) = (commit("low/src/lib.rs", "pub fn f() -> u32 { 1 }\n"), commit("low/src/lib.rs", "pub fn f() -> u32 { 2 }\n"), commit("script.py", "print(1)\n"));
        git(&["checkout", "-q", "--detach", &c_tip]);
        let id = |slot: &str| { let m = fs::metadata(hot.join(slot)).unwrap(); format!("{}:{}", m.dev(), m.ino()) };
        for (n, slot, last, h) in [(0, "repo", &c_far, "1111111111111111"), (1, "repo.1", &c_near, "2222222222222222")] {
            let fp = hot.join(slot).join(format!("debug/build/low/{h}/fingerprint"));
            fs::create_dir_all(&fp).unwrap();
            fs::write(fp.join("lib-low.json"), r#"{"rustc":1,"profile":1,"target":1,"deps":[]}"#).unwrap();
            fs::write(fp.join("lib-low"), format!("{h}\n")).unwrap();
            assert!(Command::new("touch").args(["-d", "@1700000000", fp.join("lib-low.json").to_str().unwrap(), fp.join("lib-low").to_str().unwrap(), fp.to_str().unwrap()]).status().unwrap().success());
            fs::write(hot.join(format!(".lease/repo.{n}")), format!("att_seed{n}\n{last} {}\n", id(slot))).unwrap();
            fs::write(hot.join(format!(".lease/repo.{n}.bytes")), "4096\n").unwrap();
        }
        let (id0, id1) = (id("repo"), id("repo.1"));
        let funcs = format!("{SLOT_SWEEP_SH}{}", ["_ct_bytes", "_ct_near", "_ct_order", "_ct_cap", "_ct_try", "_ct_lease", "_ct_cargo_locks", "_ct_cargo_ran", "_ct_used", "_ct_sweep", "_ct_trim", "_fab_resources", "_ct_finish"].map(nr_fn).concat());
        let run_job = |att: &str, ctu: u32, extra: &str, payload: &str| {
            let script = format!(
                "{funcs}_ct_settle() {{ :; }}; _fab_tl_drop() {{ :; }}\n_GH_LOCK={GATE_LOCK_CMD}; _NR={r}; _LOG={r}/logs; ATT={att}; GATE=; AGRACE=9999; _MJ_MIN=3; _BOXED=\n\
                 CTK=repo; CTN=2; CTR=0; CTG=0; CTS=job.target_slot_max_gb; CTW=5; CTP=100; CTX=5; CTF=0; CTU={ctu}; CTV=2; CTO=; CTI=0; CTE=0; _CT_CLOSEST_S=5; _CT_CLOSEST_PCT=50\n\
                 WTFD=; WTN=; WTS=; WTL=-; WTT=; WTH=; WTM=; WTV=; WTC=; WTCR=0; _SW_BUILT=; _SW_OLD=; CUST=leased-slot; CG=; CTT={r}/hot/target; SCRATCH={r}/hot/jobs/att_run; WDIR=$SCRATCH/wt\n\
                 exec 3</dev/null\n_ct_lease || exit 11\nCARGO_TARGET_DIR=\"$WTS\"\n_ct_cargo_locks \"$WTS\" -exec rm -f -- {{}} +\n{payload}\n{extra}\n_ct_finish\n[ -n \"$WTFD\" ] && exec {{WTFD}}>&-\n",
                r = shell_quote(root.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "{att} stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        // Any size ranks: a run writes what its slot holds as the file system counts it, and one that charges for folders (a
        // job's tmp on disk, not in memory) reads slot 0 past twice the 4096 the other was given.
        let order_now = || {
            let s = format!("{funcs}CTK=repo; _CT_CLOSEST_S=5; _CT_CLOSEST_PCT=1; _CTC={c_tip}; WDIR={w}; declare -A _CTD=()\n_ct_order {h} 2\necho \"ORD=${{_ORD[*]}}\"\n",
                w = shell_quote(wt.to_str().unwrap()), h = shell_quote(hot.to_str().unwrap()));
            String::from_utf8_lossy(&Command::new("bash").args(["-c", &s]).output().unwrap().stdout).trim().to_owned()
        };
        let hold1 = |busy: bool| {
            if busy { fs::write(logs.join("att_busy.spec"), "").unwrap(); fs::write(hot.join(".lease/repo.1"), format!("att_busy\n{c_near} {id1}\n")).unwrap(); }
            else { let _ = fs::remove_file(logs.join("att_busy.spec")); fs::write(hot.join(".lease/repo.1"), format!("att_seed1\n{c_near} {id1}\n")).unwrap(); }
        };

        // (a) Non-Cargo job leaves no unit: slot 0 stays at c_far and _ct_order still prefers slot 1 (c_near).
        hold1(true);
        assert!(run_job("att_py", 2, "", "true").contains("this run left no unit in the slot"));
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0")).unwrap(), format!("att_py\n{c_far} {id0}\n"));
        hold1(false);
        assert_eq!(order_now(), "ORD=1 0");

        // (b) Cargo locks target but fails before completing any unit (only invoked.timestamp): slot 0 stays at c_far.
        hold1(true);
        run_job("att_fail", 2, "", r#"mkdir -p "$WTS/debug/build/low/aaaaaaaaaaaaaaaa/fingerprint" && : > "$WTS/debug/.cargo-lock" && : > "$WTS/debug/build/low/aaaaaaaaaaaaaaaa/fingerprint/invoked.timestamp""#);
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0")).unwrap(), format!("att_fail\n{c_far} {id0}\n"));

        // (c) Cargo compiles a completed unit: slot 0 advances to c_tip and beats slot 1 in _ct_order.
        run_job("att_build", 2, "", r#"mkdir -p "$WTS/debug/build/low/bbbbbbbbbbbbbbbb/fingerprint" && : > "$WTS/debug/.cargo-lock" && printf '{"rustc":1,"profile":1,"target":1,"deps":[]}' > "$WTS/debug/build/low/bbbbbbbbbbbbbbbb/fingerprint/lib-low.json" && printf 'bbbbbbbbbbbbbbbb\n' > "$WTS/debug/build/low/bbbbbbbbbbbbbbbb/fingerprint/lib-low""#);
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0")).unwrap(), format!("att_build\n{c_tip} {id0}\n"));
        hold1(false);
        assert_eq!(order_now(), "ORD=0 1");

        // (d) Sweep disabled (CTU=0): lock-only run keeps c_tip; writing build output advances to c_far.
        git(&["checkout", "-q", "--detach", &c_far]);
        hold1(true);
        run_job("att_nosweep_nobuild", 0, "", r#"mkdir -p "$WTS/debug" && : > "$WTS/debug/.cargo-lock""#);
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0")).unwrap(), format!("att_nosweep_nobuild\n{c_tip} {id0}\n"));
        run_job("att_nosweep_build", 0, "CTB=abc", r#"mkdir -p "$WTS/debug/deps" && : > "$WTS/debug/.cargo-lock" && sleep 0.02 && echo rlib > "$WTS/debug/deps/liblow.rlib""#);
        let built = fs::read_to_string(hot.join(".lease/repo.0")).unwrap();
        assert!(built.strip_prefix(&format!("att_nosweep_build\n{c_far} {id0}\nabc ")).unwrap().trim().parse::<u64>().unwrap() > 0);
        run_job("att_script", 0, "CTB=def", "true");
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0")).unwrap(), built.replacen("att_nosweep_build", "att_script", 1));

        // (e) Emptying a slot at exit clears line 2.
        run_job("att_empty", 0, "CTG=1; _ct_bytes() { echo 2147483648; }; _ct_trim() { return 1; }", "true");
        assert_eq!(fs::read_to_string(hot.join(".lease/repo.0")).unwrap(), "att_empty\n");
        let _ = fs::remove_dir_all(&root);
    }

    /// Another job's room, or any other link, is still not read.
    #[test]
    fn the_end_reading_of_a_room_on_the_overflow_volume_is_the_rooms_not_its_links() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-spill-end-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (jobs, vol) = (root.join("hot/jobs"), root.join("vol/fab-spill"));
        for d in [&jobs, &vol.join("att_s"), &root.join("logs")] { fs::create_dir_all(d).unwrap(); }
        fs::write(vol.join("att_s/written"), vec![7u8; 3 << 20]).unwrap();
        let funcs = ["_ct_bytes", "_fab_resources", "_ct_finish"].map(nr_fn).concat();
        for (att, read) in [("att_s", true), ("att_other", false)] {
            std::os::unix::fs::symlink(vol.join("att_s"), jobs.join(att)).unwrap();
            let script = format!("{funcs}_ct_settle() {{ :; }}\nATT={att}; _LOG={r}/logs; SCRATCH={r}/hot/jobs/{att}; CUST=cold-room; CTX=5; _MJ_MIN=3; WTM=; WTS=; WTN=; _BOXED=\n_ct_finish\n",
                r = shell_quote(root.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            let says = fs::read_to_string(root.join(format!("logs/{att}.resources"))).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
            let bytes = says.split_whitespace().nth(1).and_then(|b| b.parse::<u64>().ok());
            assert_eq!(bytes.is_some_and(|b| b >= 3 << 20), read, "{att}: {says}");
            assert!(read || bytes.is_none(), "{att}: a link that is not its own room is unread, never 0: {says}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    // danger: lost-data: a job that takes no shared folder leases one for itself and builds in it while others read it.
    #[test]
    fn a_lease_never_takes_a_shared_folder_whoever_asks_and_whenever_it_was_made() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-lease-base-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (hot, logs) = (root.join("hot/target"), root.join("logs"));
        for d in [&hot.join("repo"), &hot.join(".lease"), &logs, &root.join("hot/jobs/att_g")] { fs::create_dir_all(d).unwrap(); }
        let (base, unit, lock) = (hot.join(".lease/repo.0.base"), hot.join("repo/unit.rlib"), root.join("lock.sh"));
        fs::write(&unit, "u").unwrap();
        // The filler names its folder between this lease's look and its lock.
        fs::write(&lock, format!("#!/bin/bash\n: >> {}\nexec {GATE_LOCK_CMD} \"$@\"\n", shell_quote(base.to_str().unwrap()))).unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o755)).unwrap();
        let funcs = ["_ct_bytes", "_ct_near", "_ct_order", "_ct_cap", "_ct_try"].map(nr_fn).concat();
        let lease = |shared: &str, lock: &str| {
            let script = format!(
                "{}{funcs}_GH_LOCK={lock}; _NR={r}; _LOG={r}/logs; ATT=att_g; GATE=; AGRACE=9999; _CBW='{shared}'\n\
                 CTK=repo; CTN=1; CTR=0; CTG=0; CTS=job.target_slot_max_gb; CTW=1; CTP=100; CTX=5; CTF=0; CTO=; CTI=0; CTE=0; _CT_CLOSEST_S=0\n\
                 WTFD=; WTN=; WTS=; WTL=-; WTT=; WTH=; WTV=; CTT={r}/hot/target; SCRATCH={r}/hot/jobs/att_g; WDIR=$SCRATCH/wt\n\
                 exec 3</dev/null\nif _ct_try \"$CTT\" 1 0; then echo LEASED; else echo COLD; fi\n",
                crate::no_sync::slot_torn_sh!(), r = shell_quote(root.to_str().unwrap()));
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let mut wrong = Vec::new();
        for (what, shared, lock, before) in [("a job with flags of its own", "", GATE_LOCK_CMD, true), ("a job with the setting on", "0 1", GATE_LOCK_CMD, true), ("a folder named meanwhile", "0 1", lock.to_str().unwrap(), false)] {
            let _ = fs::remove_file(&base);
            if before { fs::write(&base, "fab-base 1 n 1 c\n").unwrap(); }
            let out = lease(shared, lock);
            if !out.ends_with("COLD\n") || !base.exists() || !unit.exists() { wrong.push((what, out)); }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
        fs::remove_file(&base).unwrap();
        assert!(lease("", GATE_LOCK_CMD).ends_with("LEASED\n"), "an ordinary slot is leased as before");
        let _ = fs::remove_dir_all(&root);
    }

    /// A node's shared folder and jobs over it, by the run script's own functions in its order. Where a test may not mount
    /// (a job's sandbox), a stand-in for bwrap lays the layer by copies, at the same words and with the same times.
    struct SharedBed { root: PathBuf }

    impl SharedBed {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!("fleetd-fab-nr-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for d in ["bin", "src", "node/hot/target/.lease", "node/hot/jobs", "logs", "shm", "cg"] { fs::create_dir_all(root.join(d)).unwrap(); }
            let bed = Self { root };
            let real = Command::new("bwrap").args(["--dev-bind", "/", "/", "--tmpfs", "/run", "--overlay-src", "/usr", "--tmp-overlay", "/run/layer", "--", "true"]).output().is_ok_and(|o| o.status.success());
            if !real {
                bed.bwrap(r#"#!/bin/bash
while [ "$1" != -- ]; do case "$1" in --overlay-src) b=$2;; --overlay) u=$2;; esac; shift; done; shift
m=${VIEW:-$(mktemp -d)}; mkdir -p "$m"; cp -a "$b/." "$u/." "$m/"; a=(); for x; do a+=("${x//\/run\/layer/$m}"); done
"${a[@]}"; rc=$?
cd "$m" && find . -type f | while read -r f; do [ "${f##*/}" != .cargo-lock ] && cmp -s "$f" "$b/$f" && [ ! "$f" -nt "$b/$f" ] || { mkdir -p "$u/${f%/*}"; cp -a "$f" "$u/$f"; }; done
rm -rf "$m"; exit $rc
"#);
            }
            bed
        }
        fn bwrap(&self, text: &str) {
            let p = self.root.join("bin/bwrap");
            fs::write(&p, text).unwrap(); fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fn write(&self, path: &str, text: &str) { let p = self.root.join("src").join(path); fs::create_dir_all(p.parent().unwrap()).unwrap(); fs::write(p, text).unwrap(); }
        fn commit(&self, tag: &str) {
            for args in [&["init", "-q"][..], &["add", "-A"], &["commit", "-qm", tag], &["tag", tag]] {
                let o = Command::new("git").arg("-C").arg(self.root.join("src")).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap(); assert!(o.status.success(), "{o:?}");
            }
        }
        /// `fill`: fabd's own filler. `does` runs in the checkout with T the folder it builds in; its exit is the job's.
        fn start(&self, att: &str, fill: bool, rev: &str, does: &str) -> std::process::Child {
            let from = REMOTE_RUN_SH.find("_cb_name() {").unwrap();
            let shared = &REMOTE_RUN_SH[from..from + REMOTE_RUN_SH[from..].find("case \"$CTM\" in\n  warm)").unwrap()];
            let funcs = format!("{}{}{shared}", crate::layers::run_sh(), ["_ct_bytes", "_ct_cap", "_ct_fixed", "_ct_scan", "_ct_stamp", "_ct_settle", "_ct_cargo_locks", "_ct_cargo_ran", "_fab_resources", "_ct_finish"].map(nr_fn).concat());
            let script = format!(r#"{funcs}
_fab_ours() {{ :; }}; _ct_sweep() {{ :; }}; _ct_used() {{ :; }}
R={r}; _GH_LOCK={GATE_LOCK_CMD}; _NR=$R/node; _LOG=$R/logs; ATT={att}; SCRATCH=$_NR/hot/jobs/$ATT; WDIR=$SCRATCH/wt; FAB_INCREMENTAL=1; CTK=repo; CTN=5; CTR=0; CTG=0; CTS=x; CTX=9; CTF=0; CTU=0; CTV=0; CTH=1; CTO=
GATE=1; _BOXED=1; _L=$R; PROPS=; FAB_TARGET_MOUNT=/run/layer; _CT_CLOSEST_PCT=50; CT_STAMP_TIMES=16; _MJ_MIN=3; CG=; _MG=$R/cg/$ATT; _JC=; WTM=; WTFD=; WTN=; WTS=; WTL=-; WTV=; WTC=; WTH=; WTCR=0; CTT=$_NR/hot/target; CUST=leased-slot
_CBW="{fill} 1"; : > "$_LOG/$ATT.spec"; mkdir -p "$SCRATCH"; git clone -q "$R/src" "$WDIR" && cd "$WDIR" && git checkout -q --detach {rev} || exit 9
unit() {{ mkdir -p "$T/debug/build/$1/$2/fingerprint" "$T/debug/build/$1/$2/out" "$T/debug/build/$1/$2/run"; echo x > "$T/debug/build/$1/$2/fingerprint/$3"; rm -f "$T/debug/build/$1/$2/out/f"; echo "$4" > "$T/debug/build/$1/$2/out/f"; : >> "$T/debug/.cargo-lock"; }}
export -f unit; export ATT
if _cb_open; then CARGO_TARGET_DIR=$LAU; bwrap --dev-bind / / --tmpfs /run --overlay-src "$LAB" --overlay "$LAU" "$LAW" /run/layer -- env T=/run/layer bash -c {does}; RC=$?
elif [ "$_CBFILL" = 1 ]; then echo refused; exit 97
else WTN=0; WTS=$CTT/repo; L=$CTT/.lease/repo.0; exec {{WTFD}}>>"$L"; "$_GH_LOCK" -x "$WTFD"; read -r WTH < "$L"; echo "$ATT" > "$L"; mkdir -p "$WTS"; CARGO_TARGET_DIR=$WTS; _ct_stamp || exit 8; T=$WTS bash -c {does}; RC=$?; fi
_ct_finish; [ "$_CBFILL" != 1 ] || _cb_next || {{ [ "$RC" != 0 ] || RC=95; }}
echo "$RC" > "$_LOG/$ATT.exit"; [ -z "$LAB" ] || {{ _lay_drop; _cb_old; }}; exit "$RC"
"#, r = shell_quote(self.root.to_str().unwrap()), fill = u8::from(fill), does = shell_quote(does));
            Command::new("bash").args(["-c", &script]).env("FABD_SHM_ROOT", "/dev/shm").env("FAB_CGROUP_ROOT", self.root.join("cg")).env("VIEW", self.root.join(format!("view-{att}")))
                .env("PATH", format!("{}:{}", self.root.join("bin").display(), std::env::var("PATH").unwrap())).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
        }
        fn end(&self, job: std::process::Child) -> (i32, String) {
            let out = job.wait_with_output().unwrap();
            (out.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        }
        fn job(&self, att: &str, fill: bool, rev: &str, does: &str) -> (i32, String) { self.end(self.start(att, fill, rev, does)) }
        fn held(&self, slot: &str, unit: &str) -> String { fs::read_to_string(self.root.join("node/hot/target").join(slot).join("debug/build").join(unit).join("out/f")).unwrap_or_default() }
        fn bases(&self) -> Vec<String> {
            let mut b: Vec<String> = fs::read_dir(self.root.join("node/hot/target/.lease")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).filter(|n| n.ends_with(".base")).collect();
            b.sort(); b
        }
        fn age(&self) {
            for b in self.bases() {
                let p = self.root.join("node/hot/target/.lease").join(b); let line = fs::read_to_string(&p).unwrap(); let mut w: Vec<&str> = line.split_whitespace().collect();
                let old = (w[3].parse::<u64>().unwrap() - 4000).to_string(); w[3] = &old; fs::write(&p, w.join(" ") + "\n").unwrap();
            }
        }
    }

    impl Drop for SharedBed { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }

    // danger: lost-data: a job reads a shared folder that is half made, that another job writes in or that no filler made, and its tests prove another tree.
    #[test]
    fn a_shared_folder_is_made_by_a_filler_alone_and_no_job_writes_in_it() {
        const FRESH: &str = r#"for f in own/lib.rs keep.txt; do [ "$T/debug/build/own/aaaaaaaaaaaaaaaa/out/f" -nt "$f" ] && echo "$f fresh" || echo "$f changed"; done; "#;
        let bed = SharedBed::new("shared");
        bed.write("vendor/dep/.cargo-checksum.json", "{}"); bed.write("keep.txt", "same\n");
        for v in ["v1", "v2", "v3"] { bed.write("own/lib.rs", v); bed.commit(v); }
        let one = "unit own aaaaaaaaaaaaaaaa lib-own v1; unit own cccccccccccccccc test-lib-own t; unit dep bbbbbbbbbbbbbbbb lib-dep d; mkdir -p \"$T/.fab-cache\"; unit room eeeeeeeeeeeeeeee run-build-script-build r; echo \"/x/$ATT/wt\" > \"$T/debug/build/room/eeeeeeeeeeeeeeee/run/stdout\"; O=\"$T/cli/debug\"; mkdir -p \"$O/incremental/i\" \"$O/deps\"; for u in own-1111111111111111/lib-own own-2222222222222222/test-lib-own room-3333333333333333/run-build-script-build; do mkdir -p \"$O/.fingerprint/${u%/*}\" \"$O/build/${u%/*}\"; echo x > \"$O/.fingerprint/$u\"; echo \"${u#*/} $ATT\" > \"$O/deps/${u%/*}.d\"; done; echo \"$ATT\" > \"$O/build/room-3333333333333333/output\"";

        // A filler that failed, and one that left something running: no folder.
        let (rc, said) = bed.job("att_f1", true, "v1", &format!("{one}; exit 101"));
        assert!(rc == 101 && said.contains("did not end clean (exit 101)"), "{said}");
        fs::create_dir_all(bed.root.join("cg/att_f2")).unwrap(); fs::write(bed.root.join("cg/att_f2/cgroup.events"), "populated 1\n").unwrap();
        let (rc, said) = bed.job("att_f2", true, "v1", one);
        assert!(rc == 95 && said.contains("left something running"), "{said}");
        assert_eq!((bed.bases().len(), bed.root.join("node/hot/target/repo").exists()), (0, false), "{said}");
        // A job that is no filler makes none, on whatever commit, and has a warm slot as before.
        let (rc, said) = bed.job("att_0", false, "v1", one);
        assert!(rc == 0 && bed.bases().is_empty() && !bed.held("repo", "own/aaaaaaaaaaaaaaaa").is_empty(), "{said}");

        let (rc, said) = bed.job("att_1", true, "v1", one);
        assert!(rc == 0 && said.contains("makes the first shared folder") && said.contains("shared folder here is now repo.1"), "{said}");
        assert_eq!((bed.bases(), bed.held("repo.1", "own/aaaaaaaaaaaaaaaa"), bed.held("repo.1", "own/cccccccccccccccc"), bed.held("repo.1", "room/eeeeeeeeeeeeeeee")), (vec!["repo.1.base".to_owned()], "v1\n".into(), String::new(), String::new()), "{said}");
        assert!(!bed.root.join("node/hot/target/repo.1/.fab-cache").exists());
        // The older layout of cargo, in a folder of its own: the same units stay out, with all their files.
        let old = |p: &str| bed.root.join("node/hot/target/repo.1/cli/debug").join(p).exists();
        assert_eq!([".fingerprint/own-1111111111111111/lib-own", "deps/own-1111111111111111.d", ".fingerprint/own-2222222222222222", "deps/own-2222222222222222.d", "build/room-3333333333333333", "deps/room-3333333333333333.d", "incremental"].map(old),
            [true, true, false, false, false, false, false]);
        // Another commit: it reads the folder, knows what of it is stale, and writes beside it.
        let lane = format!("{FRESH}unit own aaaaaaaaaaaaaaaa lib-own v2; unit out dddddddddddddddd lib-out o; echo more >> \"$T/debug/build/dep/bbbbbbbbbbbbbbbb/out/f\"");
        bed.age();
        let (rc, said) = bed.job("att_2", false, "v2", &lane);
        assert!(rc == 0 && said.contains("in its own layer over shared folder 1") && said.contains("own/lib.rs changed") && said.contains("keep.txt fresh"), "{said}");
        assert_eq!((bed.held("repo.1", "own/aaaaaaaaaaaaaaaa"), bed.held("repo.1", "dep/bbbbbbbbbbbbbbbb"), bed.held("repo.1", "out/dddddddddddddddd"), bed.bases().len()), ("v1\n".into(), "d\n".into(), String::new(), 1), "{said}");
        assert!(!bed.root.join("node/hot/jobs/att_2/layer").exists());

        // Two fillers at once: one makes the next folder, the other says why it made none. A reader keeps the older folder.
        let reader = fleetd_infra::fs::open_shared_locked(&bed.root.join("node/hot/target/.lease/repo.1")).unwrap();
        let next = format!("{FRESH}unit own aaaaaaaaaaaaaaaa lib-own v3; echo more >> \"$T/debug/build/dep/bbbbbbbbbbbbbbbb/out/f\"; sleep 1");
        let two = [bed.start("att_3", true, "v3", &next), bed.start("att_4", true, "v3", &next)].map(|j| bed.end(j));
        let made = two.iter().filter(|(rc, said)| *rc == 0 && said.contains("shared folder here is now")).count();
        let not = two.iter().filter(|(rc, said)| *rc == 95 && (said.contains("another one is being made") || said.contains("a newer one stands"))).count();
        assert_eq!((made, not, bed.bases().len()), (1, 1, 2), "{two:?}");
        assert_eq!((bed.held("repo.1", "own/aaaaaaaaaaaaaaaa"), bed.held("repo.1", "dep/bbbbbbbbbbbbbbbb")), ("v1\n".into(), "d\n".into()), "a file both hold is never written in: {two:?}");
        drop(reader);
        let (rc, said) = bed.job("att_5", false, "v3", &format!("{FRESH}cat \"$T/debug/build/own/aaaaaaaaaaaaaaaa/out/f\""));
        assert!(rc == 0 && !said.contains("over shared folder 1 ") && said.contains("own/lib.rs fresh") && said.contains("v3"), "{said}");
        // The next one takes both older ones away.
        bed.age();
        let (rc, said) = bed.job("att_6", true, "v3", &next);
        assert!(rc == 0, "{said}");
        assert_eq!(bed.bases().len(), 1, "{said}");
        // A node that refuses the mount: a warm slot, as before; a filler is refused.
        bed.bwrap("#!/bin/sh\necho refused >&2\nexit 1\n");
        let (rc, said) = bed.job("att_7", false, "v3", "echo in $T");
        assert!(rc == 0 && said.contains("lays no folder of a job over a shared one: refused") && said.contains("hot/target/repo\n"), "{said}");
        let (rc, said) = bed.job("att_8", true, "v3", one);
        assert!(rc == 97 && bed.bases().len() == 1, "{said}");
    }

    // danger: lost-data: a build script read a file that changed since the shared folder was made, and the job's program holds the old one.
    #[test]
    fn a_job_over_an_old_shared_folder_builds_what_a_cold_build_does() {
        let bed = SharedBed::new("stale");
        bed.write("app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n");
        bed.write("app/Cargo.lock", "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n");
        bed.write("app/build.rs", "fn main() { println!(\"cargo:rerun-if-changed=../data.txt\"); println!(\"cargo:rustc-env=DATA={}\", std::fs::read_to_string(\"../data.txt\").unwrap().trim()); }\n");
        bed.write("app/src/main.rs", "fn main() { println!(\"built of {} and {}\", env!(\"DATA\"), include_str!(\"../../note.txt\").trim()); }\n");
        for (tag, data, note) in [("v1", "data1", "note1"), ("v2", "data2", "note1"), ("v3", "data2", "note3")] { bed.write("data.txt", data); bed.write("note.txt", note); bed.commit(tag); }
        let build = r#"cd app && CARGO_TARGET_DIR=$T cargo build -q --offline --locked && "$T/debug/app"; rc=$?; exit $rc"#;
        let (rc, said) = bed.job("att_1", true, "v1", build);
        assert!(rc == 0 && said.contains("built of data1 and note1") && bed.bases().len() == 1, "{said}");
        for (rev, want) in [("v2", "built of data2 and note1"), ("v3", "built of data2 and note3"), ("v1", "built of data1 and note1")] {
            let (rc, over) = bed.job(&format!("att_{rev}"), false, rev, build);
            let (_, cold) = bed.job(&format!("att_c{rev}"), false, rev, &format!("T=$PWD/cold; {build}"));
            assert!(rc == 0 && over.contains("over shared folder") && over.contains(want) && cold.contains(want), "{rev}: {over}\ncold: {cold}");
        }
    }

    #[test]
    fn ct_stamp_touches_unchanged_files_only_once() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-stamp-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (bin, wt, ctt, wts, log_path) = (
            root.join("bin"), root.join("wt"), root.join("target"), root.join("target/repo"), root.join("touches.log"),
        );
        for d in [&bin, &wt, &ctt.join(".lease"), &wts] { fs::create_dir_all(d).unwrap(); }
        fs::write(wt.join("keep.txt"), "same\n").unwrap();
        fs::write(wt.join("edit.txt"), "v1\n").unwrap();
        let real_touch = if Path::new("/usr/bin/touch").exists() { "/usr/bin/touch" } else { "/bin/touch" };
        let spy_touch = bin.join("touch");
        fs::write(&spy_touch, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexec {real_touch} \"$@\"\n", log_path.display())).unwrap();
        fs::set_permissions(&spy_touch, fs::Permissions::from_mode(0o755)).unwrap();

        let funcs = format!("{}\n{}\n{}\n", nr_fn("_ct_scan"), nr_fn("_ct_stamp"), nr_fn("_ct_settle"));
        let path_env = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());

        let run_stamp = |att: &str, prev_holder: &str| {
            let script = format!(
                "{funcs}CTT={}; CTK=repo; WTN=0; WTS={}; WDIR={}; ATT={}; WTH={}; CT_STAMP_TIMES=16; WTM=; CG=\ncd \"$WDIR\" && _ct_stamp && _ct_settle\n",
                shell_quote(ctt.to_str().unwrap()),
                shell_quote(wts.to_str().unwrap()),
                shell_quote(wt.to_str().unwrap()),
                shell_quote(att),
                shell_quote(prev_holder),
            );
            let out = Command::new("bash").args(["-c", &script]).env("PATH", &path_env).output().unwrap();
            assert!(out.status.success(), "stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        };

        run_stamp("att1", "");
        let _ = fs::remove_file(&log_path);
        fs::write(wt.join("edit.txt"), "v2\n").unwrap();
        run_stamp("att2", "att1");

        let calls = fs::read_to_string(&log_path).unwrap();
        let keep_hits = calls.lines().filter(|l| l.contains("keep.txt")).count();
        let edit_hits = calls.lines().filter(|l| l.contains("edit.txt")).count();
        assert_eq!(keep_hits, 1, "unchanged file must be touched once (kept mtime only), not twice:\n{calls}");
        assert_eq!(edit_hits, 1, "changed file must be touched once (@now only):\n{calls}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The oldest kept time of a large checkout, read by the shell _ct_stamp itself uses: a stage that reads one line and
    /// leaves must not close the pipe under the stage still writing it, which leaves `sort: write failed: 'standard output':
    /// Broken pipe` in the job log (job_3e7065ee51cb8ca1c9d41cf0). pipefail is the tooth: it turns a stage killed by that
    /// early close into a non-zero code here, on any coreutils.
    #[test]
    fn the_oldest_kept_time_is_found_without_closing_a_pipe() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-oldest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let (back, stem) = (root.join("stamps.back"), root.join("stamps")); // the shell reads "$M.back": M is the stem
        let mut oldest = u64::MAX;
        let mut rows = String::new();
        for i in 0..200_000u64 {
            let t = 1_700_000_000 + (i * 7919) % 400_000_000; // whole seconds, as a kept time reads
            oldest = oldest.min(t);
            rows.push_str(&format!("{t}\tsome/deep/path/file_number_{i}.txt\n"));
        }
        fs::write(&back, rows).unwrap();
        let line = REMOTE_RUN_SH.lines().find(|l| l.trim_start().starts_with("lo=$(")).unwrap();
        // M is the record's stem: the shell reads "$M.back", so M names the file without its suffix.
        let script = format!("set -o pipefail\nM={}\n{line}\nrc=$?\nprintf '%s|%s' \"$lo\" \"$rc\"\n", shell_quote(stem.to_str().unwrap()));
        let out = Command::new("bash").args(["-c", &script]).output().unwrap();
        let all = String::from_utf8_lossy(&out.stdout).into_owned();
        let (got, rc) = all.rsplit_once('|').unwrap_or(("", ""));
        assert_eq!(rc, "0", "a stage of the oldest-time shell died (code {rc}): lo={got} stderr={}",
            String::from_utf8_lossy(&out.stderr));
        assert_eq!(got, oldest.to_string(), "the oldest kept time is not the oldest one");
        let _ = fs::remove_dir_all(&root);
    }

    /// A process the command left behind has SLOT_SETTLE_S to end before the slot's record is judged: one that
    /// ends within it leaves the record settled, one that does not is waited for that long and no longer, and 0 waits none.
    #[test]
    fn a_job_end_waits_a_bounded_time_for_its_last_processes_before_it_settles() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-settle-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let funcs = [nr_fn("_ct_scan"), nr_fn("_ct_stamp"), nr_fn("_ct_settle")].join("\n");
        // `ends`: when the last process leaves the job's cgroup, a folder outside /sys/fs/cgroup here.
        let settle = |name: &str, wait: u64, ends: &str| {
            let dir = root.join(name);
            let (wt, ctt, cg) = (dir.join("wt"), dir.join("target"), dir.join("cg"));
            for d in [&wt, &ctt.join(".lease"), &ctt.join("repo.0"), &cg] { fs::create_dir_all(d).unwrap(); }
            fs::write(wt.join("keep.txt"), "same\n").unwrap();
            fs::write(cg.join("cgroup.procs"), "4242\n").unwrap();
            let script = format!(
                "{funcs}CTT={ctt}; CTK=repo; WTN=0; WTS=\"$CTT/repo.0\"; WDIR={wt}; ATT=att1; WTH=; CT_STAMP_TIMES=16; WTM=; CG=/../../..{cg}; _CT_SETTLE_S={wait}\n\
                 cd \"$WDIR\" && _ct_stamp || exit 9\n{{ sleep {ends}; : > {cg}/cgroup.procs; }} >/dev/null 2>&1 & P=$!\nS=${{EPOCHREALTIME/./}}; _ct_settle; echo \"held $(( (${{EPOCHREALTIME/./}} - S) / 1000 ))\"; kill $P 2>/dev/null; :\n",
                ctt = ctt.display(), wt = wt.display(), cg = cg.display(),
            );
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
            let held: u64 = text.lines().find_map(|l| l.strip_prefix("held ")).unwrap().parse().unwrap();
            let record = fs::read_to_string(ctt.join(".lease/repo.0.stamps")).unwrap();
            (record.lines().next().unwrap().ends_with(" settled"), text.contains("the job's processes still run"), held)
        };
        let (settled, refused, held) = settle("ends", 20, "0.7");
        assert!(settled && !refused && (300..20_000).contains(&held), "its last process ended within the wait: settled {settled}, {held} ms");
        let (settled, refused, held) = settle("stays", 1, "30");
        assert!(!settled && refused && (1000..15_000).contains(&held), "it is waited for one second, then judged: {held} ms");
        let (settled, refused, held) = settle("none", 0, "30");
        assert!(!settled && refused && held < 900, "0 judges at once: {held} ms");
        let _ = fs::remove_dir_all(&root);
    }

}

#[cfg(test)]
mod work_volume_probe_tests {
    use super::*;
    use crate::probe::{remote_outcome, ProbeOutcome};

    /// The probe reads that role at the node login's home, and tells the two volumes apart by the device it reaches
    /// through the link; a work role on the hot store's own filesystem is no second volume.
    #[test]
    fn the_probe_reads_a_tilde_work_role_beside_a_hot_store_reached_through_a_link() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-work-volume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (login, ram) = (dir.join("login"), dir.join("ram"));
        let root = login.join("fabd-rb");
        fs::create_dir_all(ram.join("hot")).unwrap();
        fs::create_dir_all(ram.join("work")).unwrap();
        fs::create_dir_all(root.join("state")).unwrap();
        std::os::unix::fs::symlink(ram.join("hot"), root.join("hot")).unwrap();
        // A device per filesystem: the RAM disk's 37 (reached only by following the link), every other path 2066.
        let stub = format!(r#"stat() {{
  local follow= a last; for a; do case $a in -L|-Lc) follow=1;; esac; last=$a; done
  case $* in *%d*) ;; *) command stat "$@"; return;; esac
  local p=$last; [ -n "$follow" ] && p=$(readlink -f -- "$last")
  case $p in {ram}|{ram}/*) echo 37;; *) echo 2066;; esac
}}
"#, ram = ram.display());
        let probe = |work: &str| {
            fs::write(root.join("state/disk.json"), json!({ "schema": "fab-disk-policy/2", "disks": { "work": { "path": work, "keep_gb": 100 } } }).to_string()).unwrap();
            let out = Command::new("bash").args(["-c", &format!("{stub}{}{PROBE_SH}", env_sh(root.to_str().unwrap()))])
                .env("HOME", &login).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let line = text.lines().find(|l| l.starts_with("work_disk_kb")).map(str::to_owned);
            (line, text)
        };
        // A spilled land gate's idle warm slot on the overflow volume (_ct_lease), its exit's reading beside its lease, and one
        // still leased (its holder's .lease with no .exit): the probe reports the idle one's bytes, apart from the hot store's.
        let ovt = root.join("fab-spill/.target");
        for d in ["prj-rep", "prj-rep.1", ".lease"] { fs::create_dir_all(ovt.join(d)).unwrap(); }
        // The probe's logs are the node login's job HOME's (env_sh: $R/home), as REMOTE_RUN_SH writes them.
        fs::create_dir_all(root.join("home/fab/logs")).unwrap();
        fs::write(root.join("home/fab/logs/att_live.lease"), "").unwrap();
        fs::write(ovt.join(".lease/prj-rep.1"), "att_live\n").unwrap();
        for k in ["prj-rep.0", "prj-rep.1"] { fs::write(ovt.join(format!(".lease/{k}.bytes")), "7000\n").unwrap(); }
        fs::create_dir_all(root.join("home/fab/logs/own")).unwrap();
        fs::write(root.join("home/fab/logs/own/book-b1-x:0"), "8-9,32-33 1 2 3\n").unwrap();
        let (line, text) = probe("~/fabd-rb");
        let line = line.unwrap_or_else(|| panic!("no work_disk_kb line: {text}"));
        assert!(line.contains(" 2066 /"), "the work role read as a volume of its own, then its mount point: {line}");
        let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(SshOutput { rc: 0, stdout: text.clone(), stderr: String::new(), via_watch: false })), 1, 1000, 0.0) else { panic!() };
        let (size, avail, dev) = a.work_disk_bytes.expect("the answer carries the work volume");
        assert!(size >= avail && avail > 0 && dev == 2066, "{size} {avail} {dev}");
        assert!(a.work_disk_mount.as_deref().is_some_and(|m| m.starts_with('/')), "{:?}", a.work_disk_mount);
        assert_eq!(a.work_slot_idle_bytes, Some(std::collections::BTreeMap::from([("prj-rep.0".to_owned(), 7000)])), "only the idle overflow slot: {text}");
        assert_eq!(a.slot_idle_bytes, Some(std::collections::BTreeMap::new()), "never counted as the hot store's: {text}");
        assert_eq!(a.book_holds, std::collections::BTreeMap::from([("b1-x".to_owned(), "8-9,32-33".to_owned())]), "the cores held for a booking: {text}");        let (line, _) = probe(&format!("{}/work", ram.display()));
        assert_eq!(line.as_deref(), Some("work_disk_kb -"), "a work role on the hot store's own filesystem is no second volume");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The shell function `name` as `script` holds it.
    fn shell_fn<'a>(script: &'a str, name: &str) -> &'a str {
        let body = &script[script.find(&format!("\n{name}() {{")).expect("the function") + 1..];
        &body[..body.find("\n}\n").unwrap() + 3]
    }

    /// Runs `script` with an empty HOME of its own (`$H`, with `fab/logs`); its stdout.
    fn shell_in_home(tag: &str, script: &str) -> String {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let home = std::env::temp_dir().join(format!("fnr-end-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("fab/logs")).unwrap();
        let out = std::process::Command::new("bash").env("HOME", &home).env("H", &home).env("XDG_RUNTIME_DIR", &home)
            .args(["-c", script]).stdin(Stdio::null()).output().unwrap();
        let _ = fs::remove_dir_all(&home);
        assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// The probe names what programs outside fab hold (engine::booked_memory), never fab's own slices, file cache or a small one.
    #[test]
    fn a_probe_names_the_memory_held_outside_fab() {
        let cfg = NodeRunnerConfig::from_fab_config(&crate::FabConfig::for_dir(std::env::temp_dir().join("fnr-outside-mem")));
        let fab = &cfg.compute_slice;
        let script = placement_probe_script(&cfg, 0.0, Duration::from_secs(20), "", false).0;
        let text = shell_in_home("outside", &format!(r#"export FABD_CGROUP_ROOT=$H/cg R=$H/n FABD_PROBE_CPU_WINDOW_S=0
            cg() {{ mkdir -p "$H/cg$1"; echo $(($2 + $3 + $4)) > "$H/cg$1/memory.current"; printf 'anon %s
file %s
shmem %s
' $2 $(($3 + $4)) $3 > "$H/cg$1/memory.stat"; }}
            G=1073741824; U=/user.slice/user-$UID.slice; M=$U/user@$UID.service
            cg /user.slice $((34 * G)) 0 0; cg /nano.slice $((17 * G)) $((53 * G)) 0; cg /nano.slice/model.service $((17 * G)) $((53 * G)) 0
            cg /system.slice $((2 * G)) 0 $((9 * G)); cg /system.slice/cache.service 7 0 $((9 * G)); cg /system.slice/small.service 9000 0 0
            cg $U $((30 * G)) 0 0; cg $M $((30 * G)) 0 0; cg $M/{fab} $((26 * G)) 0 0; cg /{fab} $((8 * G)) 0 0
            cg $M/app.slice $((4 * G)) 0 0; cg $M/app.slice/seat.service $((4 * G)) 0 0
            bash -c {} _ 9"#, shell_quote(&script)));
        let ProbeOutcome::Answered(a) = remote_outcome(Some(&Ok(SshOutput { rc: 0, stdout: text.clone(), stderr: String::new(), via_watch: false })), 1, 1000, 0.0) else { panic!("{text}") };
        let uid = text.split("/user@").nth(1).and_then(|t| t.split('.').next()).unwrap_or_else(|| panic!("no unit of the login's: {text}"));
        let app = format!("/user.slice/user-{uid}.slice/user@{uid}.service/app.slice");
        let want = [("/nano.slice", 70), ("/nano.slice/model.service", 70), ("/system.slice", 2), (&app, 4), (&format!("{app}/seat.service"), 4)];
        assert_eq!(a.outside_mem, want.into_iter().map(|(path, gib)| (path.to_owned(), gib * crate::BYTES_PER_GIB)).collect(), "{text}");
    }

    /// A server that loads or ends while the probe reads is never said to hold memory the same answer calls free.
    // danger: reached-people: a job starts on memory a loading server just took, and the kernel kills one of them.
    #[test]
    fn a_probe_never_calls_the_memory_a_server_just_took_free() {
        let cfg = NodeRunnerConfig::from_fab_config(&crate::FabConfig::for_dir(std::env::temp_dir().join("fnr-outside-race")));
        let script = placement_probe_script(&cfg, 0.0, Duration::from_secs(20), "", false).0;
        let walk = "_fab_outside_mem ''; FB=";
        assert_eq!(script.matches(walk).count(), 1);
        for (first, then) in [(91u64, 26u64), (26, 91)] {
            for changes in ["$TURN; _fab_outside_mem ''; FB=", "_fab_outside_mem ''; $TURN; FB="] {
                let text = shell_in_home("race", &format!("export FABD_PROC_ROOT=$H/p FABD_SYS_ROOT=$H/s FABD_CGROUP_ROOT=$H/cg R=$H/n FABD_PROBE_CPU_WINDOW_S=0; mkdir -p $H/p $H/cg
                    echo 'MemAvailable: {} kB' > $H/p/meminfo; echo 'MemAvailable: {} kB' > $H/then; export TURN=\"cp $H/then $H/p/meminfo\"; bash -c {} _ 9",
                    first << 20, then << 20, shell_quote(&script.replace(walk, changes))));
                assert!(text.lines().any(|l| l == format!("mem_avail_kb {}", 26 << 20)), "{first} then {then}, {changes}: {text}");
            }
        }
    }

    /// A lifeline lost past its grace stops a payload that runs, and leaves alone a run whose payload already ended.
    // danger: lost-data: the exit a finishing run writes is thrown away as a stop.
    #[test]
    fn a_lost_lifeline_never_marks_a_run_whose_payload_ended() {
        let watch = |payload: &str| shell_in_home("watch", &format!(
            "{LIFELINE_SH}\n_LOG=$H/fab/logs; {payload}\nprintf '%s\\n' $P > $_LOG/att_w.pid\n_fab_watch att_w '' 0 0\ncat $_LOG/att_w.kill-intent 2>/dev/null || echo unmarked\nkill $P 2>/dev/null\n:"));
        assert_eq!(watch("true & P=$!; wait $P"), "unmarked");
        assert_eq!(watch("sleep 30 >/dev/null 2>&1 & P=$!; disown"), "lost", "a payload that runs is still stopped");
    }

    /// A loaded box that answers ssh and ping must not read down: every program the probe can hang on (du of a leased
    /// slot, rustup, the toolchain files' reader) is either beside the reading in its own pipe or not run at all, so a
    /// hung one still leaves what placement needs read in time.
    // danger: stuck: a box with one slow du reads as not there, and gets no work.
    #[test]
    fn a_probe_whose_slow_step_hangs_still_reads_the_box() {
        let cfg = NodeRunnerConfig::from_fab_config(&crate::FabConfig::for_dir(std::env::temp_dir().join("fnr-slow-step")));
        let (script, limit) = placement_probe_script(&cfg, 0.0, Duration::from_secs(5), "", false);
        let probe = |slow: &str| shell_in_home("slow", &format!(
            "export R=$H/n FABD_LOGIN_HOME=$H RUSTUP_HOME=$H/r FABD_PROBE_CPU_WINDOW_S=0; T=$R/hot/target; mkdir -p $T/.lease $T/k $H/bin $H/.cargo/bin $H/r/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib\n\
             echo att_d > $T/.lease/k; echo k > $H/fab/logs/att_d.lease; echo $T/k > $H/fab/logs/att_d.target\n\
             printf 'rust-std-x86_64-unknown-linux-gnu\\nrustc-x86_64-unknown-linux-gnu\\n' > $H/r/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/components\n\
             printf 'default_toolchain = \"stable-x86_64-unknown-linux-gnu\"\\n' > $H/r/settings.toml\n\
             printf '#!/bin/bash\\necho 7 x\\n' > $H/bin/du; printf '#!/bin/bash\\necho Default host: x86_64\\n' > $H/.cargo/bin/rustup\n\
             printf '#!/bin/bash\\ntrap \"\" TERM\\nsleep 20\\n' > $H/{slow}; chmod +x $H/bin/du $H/.cargo/bin/rustup\n\
             S=$SECONDS; PATH=$H/bin:$PATH bash -c {} _ {limit}; echo \"rc $?\"; [ $((SECONDS - S)) -lt 12 ] && echo in-time", shell_quote(&script)));
        for (slow, other) in [
            // A hung du holds back only its own slot line (its own pipe), never the reading.
            ("bin/du", "rust_target end"),
            // A hung rustup holds back nothing: the inventory reads no rustup at all, so the toolchain's
            // targets still come from its components file even with rustup itself asleep.
            (".cargo/bin/rustup", "slot_now_kb att_d 7"),
        ] {
            let out = probe(slow);
            for want in ["mem_avail_kb ", "hot_disk_kb ", "io_psi_full_avg60 ", other, "rc 0", "in-time"] {
                assert!(out.lines().any(|l| l.starts_with(want)), "{slow} hangs: no {want:?} in\n{out}");
            }
        }
        // The inventory itself is read from the components file with rustup asleep: the toolchain's
        // target is named, and a node whose rustup hangs is still read as having it.
        let out = probe(".cargo/bin/rustup");
        assert!(out.contains("stable-x86_64-unknown-linux-gnu+x86_64-unknown-linux-gnu"), "rust_target did not read the components file:\n{out}");
    }

    // danger: lost-data: a hung run is stopped on its node and nothing kept of it says which test stood still.
    #[test]
    fn the_nodes_snapshot_names_each_thread_and_says_a_refused_gdb() {
        let snapshot = REMOTE_SNAPSHOT_SH.replace("/proc/$PID/task/", "$HOME/task/");
        let script = format!(r#"H=$(mktemp -d) || exit 1
mkdir -p "$H"/fab/logs "$H"/bin "$H"/task/{{11,12,13}}
printf '#!/bin/sh\necho Could not attach to process.\n' > "$H/bin/gdb"; chmod +x "$H/bin/gdb"
printf '%s\n' "$H" > "$H/fab/logs/att.cgroup"; printf '%s\n' "$$" > "$H/cgroup.procs"
printf ' hung a:b\nx \n\n' > "$H/task/11/comm"; printf 'wait' > "$H/task/11/wchan"
printf '\n' > "$H/task/12/comm"; : > "$H/task/12/wchan"
HOME=$H PATH=$H/bin:$PATH bash -c {snap} _ att ' test'
printf '#!/bin/sh\nexec sleep 30\n' > "$H/bin/gdb"
echo SLOW; HOME=$H PATH=$H/bin:$PATH bash -c {snap} _ att ' test' 1; rm -rf "$H""#, snap = shell_quote(&snapshot));
        let out = std::process::Command::new("bash").arg("-c").arg(script).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("11:_hung_a:b_x__:wait 12:-:- 13:-:-"), "{text}");
        assert!(text.contains(": gdb may not attach here") && !text.contains("no gdb"), "{text}");
        // A gdb that does not answer in the caller's wait costs its own stacks, never the snapshot.
        let slow = text.split_once("SLOW\n").unwrap_or_else(|| panic!("{text}")).1;
        assert!(slow.contains("11:_hung_a:b_x__:wait 12:-:- 13:-:-") && slow.contains(": gdb did not answer in the time this call had"), "{slow}");
    }

    /// The cancel of a run no unit or cgroup names ends the process its pid file names only when that process carries the
    /// run's mark, and its children with it. It never writes the run's exit, and its word that it stopped a run only for one.
    /// A program its owner may only run leaves an environ nobody but root reads, as another login's does.
    // danger: lost-data: a pid used again ends another job's work, or a person's.
    #[test]
    fn a_cancel_by_pid_file_ends_only_the_run_that_carries_its_mark() {
        let out = shell_in_home("cancel", &format!(
            "export R=$H/n; mkdir -p $H/bin; L=$H/fab/logs; C={}; printf '%s\n' '#!/bin/sh' 'exit 1' > $H/bin/docker; chmod +x $H/bin/docker; alive() {{ kill -0 $1 2>/dev/null && [ \"$(cut -d' ' -f3 /proc/$1/stat 2>/dev/null)\" != Z ] && echo $2 alive || echo $2 ended; }}\n\
             cancel() {{ PATH=$H/bin:/usr/bin:/bin bash -c \"$C\" _ $1 0 2>&1; }}\n\
             sleep 60 >/dev/null 2>&1 & O=$!; echo $O > $L/att_o.pid; cancel att_o; alive $O other\n\
             cp $(command -v sleep) $H/bin/sleep; chmod 111 $H/bin/sleep; $H/bin/sleep 60 >/dev/null 2>&1 & U=$!; echo $U > $L/att_u.pid; sleep 0.2\n\
             [ -r /proc/$U/environ ] && echo readable; cancel att_u; alive $U unread\n\
             FAB_ATTEMPT_ID=att_m bash -c 'sleep 60 & echo $! > $H/child; wait' >/dev/null 2>&1 & M=$!; echo $M > $L/att_m.pid\n\
             for _ in {{1..100}}; do [ -s $H/child ] && break; sleep 0.05; done; cancel att_m; wait $M 2>/dev/null; sleep 0.2; alive $M run; alive $(cat $H/child) child\n\
             cancel att_none; cd $L; echo *.exit *.kill-intent; kill $O $U 2>/dev/null; :", shell_quote(REMOTE_CANCEL_SH)));
        assert_eq!(out, "fabd-node: cancel could not read the containers of att_o (docker ps exit 1); gc names what stays\nABSENT\nother alive\nfabd-node: cancel could not read the containers of att_u (docker ps exit 1); gc names what stays\nABSENT\nunread alive\nfabd-node: cancel could not read the containers of att_m (docker ps exit 1); gc names what stays\nSTOPPED\nrun ended\nchild ended\nfabd-node: cancel could not read the containers of att_none (docker ps exit 1); gc names what stays\nABSENT\n*.exit att_m.kill-intent att_o.kill-intent att_u.kill-intent");
    }

    /// A cancel stops the containers the job's own docker producer labelled with its attempt (fab.attempt and fab.root)
    /// before the word STOPPED; a container of another attempt, of another root, or without the labels is never touched.
    /// One that stays running after the stop is named, on the cancel's own output and in the attempt's log. A docker ps
    /// that fails or hangs is named too, never read as an empty list.
    // danger: lost-data: a cancelled job's docker container runs on with its cores while the job reads as stopped, and the cancel names nothing that stays.
    #[test]
    fn a_cancel_of_a_docker_job_stops_its_labelled_containers_and_leaves_none() {
        let out = shell_in_home("cancel-docker", &format!(
            r#"export R=$H/n STORE=$H/store PATH=$H/bin:$PATH; mkdir -p $H/bin $R/claims $STORE/container
printf '%s\n' '#!/bin/sh' 'echo "$*" >> "$STORE/calls"' 'k=$1; shift' 'case "$k" in' '  ps) A=; RO=' \
 '    for f in "$@"; do case "$f" in label=fab.attempt=*) A=${{f#label=fab.attempt=}};; label=fab.root=*) RO=${{f#label=fab.root=}};; esac; done' \
 '    [ -e "$STORE/down" ] && {{ echo daemon-gone >&2; exit 1; }}' \
 '    [ -e "$STORE/psfail-$A" ] && [ "$(grep -c "ps .*fab.attempt=$A" "$STORE/calls")" -gt 1 ] && {{ echo daemon-gone >&2; exit 1; }}' \
 '    for d in "$STORE/container"/*/; do [ -d "$d" ] || continue' \
 '      [ "$(cat "$d/state" 2>/dev/null)" = running ] || continue' \
 '      a=$(cat "$d/attempt" 2>/dev/null); r=$(cat "$d/root" 2>/dev/null)' \
 '      {{ {{ [ -z "$A" ] || [ "$a" = "$A" ]; }} && {{ [ -z "$RO" ] || [ "$r" = "$RO" ]; }} && basename "$d"; }}; done; exit 0;;' \
 '  stop|kill) for a in "$@"; do :; done' \
 '    case "$a" in stuck*) echo driver-failed >&2; exit 1;; esac' \
 '    printf stopped > "$STORE/container/$a/state"; exit 0;;' \
 'esac' > $H/bin/docker
chmod +x $H/bin/docker
put() {{ mkdir -p "$STORE/container/$1"; printf '%s' "$2" > "$STORE/container/$1/attempt"; printf '%s' "$3" > "$STORE/container/$1/root"; printf running > "$STORE/container/$1/state"; }}
mkdir -p "$R/hot/jobs/att_m" "$R/hot/jobs/att_re" "$R/hot/jobs/att_s"
put c_mine att_d "$R"; put c_other att_e "$R"; put c_root att_d "$H/n2"; put stuck att_s "$R"
mkdir -p "$STORE/container/c_plain"; printf running > "$STORE/container/c_plain/state"
state() {{ cat "$STORE/container/$1/state" 2>/dev/null || echo gone; }}
C={}; word=$(bash -c "$C" _ att_d 0); echo "att_d says: $word"
echo "c_mine=$(state c_mine) c_other=$(state c_other) c_root=$(state c_root) c_plain=$(state c_plain)"
echo "stops: $(grep -c '^stop ' "$STORE/calls")"
word=$(bash -c "$C" _ att_s 0); echo "att_s says: $word"
echo "stuck=$(state stuck)"
grep -F "cancel left container(s) of att_s running: stuck" "$H/fab/logs/att_s.log" >/dev/null && echo "log named it"
touch "$STORE/down"; word=$(bash -c "$C" _ att_m 0); echo "att_m says: $word"
grep -F "cancel could not read the containers of att_m" "$H/fab/logs/att_m.log" >/dev/null && echo "down named in log"
rm "$STORE/down"
put c_re att_re "$R"; touch "$STORE/psfail-att_re"
word=$(bash -c "$C" _ att_re 0); echo "att_re says: $word"
grep -F "cancel could not re-read the containers of att_re after stopping" "$H/fab/logs/att_re.log" >/dev/null && echo "relist named in log"
echo "c_re=$(state c_re)"
for a in att_m att_re att_s; do [ -d "$R/hot/jobs/$a" ] || echo "lost room $a"; done
"#, shell_quote(REMOTE_CANCEL_SH)));
        assert_eq!(out, "att_d says: STOPPED\nc_mine=stopped c_other=running c_root=running c_plain=running\nstops: 1\natt_s says: fabd-node: cancel left container(s) of att_s running: stuck\nSTOPPED\nstuck=running\nlog named it\natt_m says: fabd-node: cancel could not read the containers of att_m (docker ps exit 1); gc names what stays\nABSENT\ndown named in log\natt_re says: fabd-node: cancel could not re-read the containers of att_re after stopping (docker ps exit 1); gc names what stays\nSTOPPED\nrelist named in log\nc_re=stopped");
    }

    // danger: lost-data: a stopped build leaves a truncated archive; cleaning the wrong writer loses good output.
    #[test]
    fn a_cancelled_warm_writer_leaves_only_finished_files_for_the_next_job() {
        let start = REMOTE_RUN_SH.split_once("_own_not FAB_INCREMENTAL\n").unwrap().1.split_once("if [ -n \"$DFD\" ]").unwrap().0;
        let cancel = format!("bash -c {} _ $ATT 0", shell_quote(REMOTE_CANCEL_SH));
        for stop in [cancel.as_str(), "_fab_watch $ATT '' 0 0 </dev/null 2>/dev/null"] {
            let out = shell_in_home("writer", &format!(r#"{LIFELINE_SH}
{}
_ct_settle() {{ :; }}; _ct_cargo_ran() {{ :; }}; _ct_bytes() {{ echo 0; }}; _ct_sweep() {{ :; }}; _ct_used() {{ :; }}; _fab_resources() {{ :; }}
ATT=att_write; _LOG=$H/fab/logs; CTT=$H/target; CTK=k; WTN=0; WTL=0; CTG=0; CUST=leased-slot; WTS=$CTT/k; CARGO_TARGET_DIR=$WTS
mkdir -p "$CTT/.lease" "$WTS/obj"; exec {{WTFD}}>"$CTT/.lease/k.0"; {GATE_LOCK_CMD} -x "$WTFD"; echo $ATT >&$WTFD
{start}
mkdir "$WTS/swapped"; exec 8>"$WTS/other"
FAB_ATTEMPT_ID=$ATT bash -c 'cd "$H/target/k"; echo done > closed; exec 4<closed 5>obj/cut.a 6>"$H/outside" 7>replace 9>swapped/file; echo half >&5; touch "$H/ready"; exec sleep 20' 8>&- >/dev/null 2>&1 &
P=$!; echo $P > "$_LOG/$ATT.pid"; for i in {{1..200}}; do [ -e "$H/ready" ] && break; sleep .01; done
{stop}; wait $P 2>/dev/null; echo fresh > "$H/new"; mv "$H/new" "$WTS/replace"
mv "$WTS/swapped" "$H/away"; ln -s "$H/away" "$WTS/swapped"
_ct_finish; exec {{WTFD}}>&-; cd "$WTS"; echo obj/*; cat closed replace
[ -f other ] && [ -f "$H/outside" ] && [ -f "$H/away/file" ] && echo preserved
"#, shell_fn(REMOTE_RUN_SH, "_ct_finish")));
            assert!(out.contains("removed 1 interrupted writes: obj/cut.a") && out.ends_with("obj/*\ndone\nfresh\npreserved"), "{out}");
        }
    }

    /// A job stopped while it waits for a warm target leaves nothing of its room on the node.
    // danger: stuck: its room stays on the node until the disk is full.
    #[test]
    fn a_job_stopped_while_it_waits_for_a_warm_target_leaves_no_room() {
        let (lease, rm) = (shell_fn(REMOTE_RUN_SH, "_ct_lease"), ROOM_RM_SH);
        let clear = shell_fn(REMOTE_RUN_SH, "_fab_quota_clear");
        let out = shell_in_home("lease", &format!(
            "_ct_cap() {{ _CAP=1; }}; _ct_try() {{ return 1; }}; _fab_tl_drop() {{ :; }}\n{rm}{clear}{lease}\
             _LOG=$H/fab/logs; _NR=$H/n; ATT=att_l; SCRATCH=$_NR/hot/jobs/$ATT; DURABLE=$_NR/cold/jobs/$ATT; CTT=$H/t; CTW=60; CTP=50; CTO=; CTI=0; CTE=0; CTK=k; AGRACE=0; WDIR=\n\
             mkdir -p $SCRATCH/wt/src $DURABLE $_NR/claims/$ATT; echo cancel > $_LOG/$ATT.kill-intent; exec 3</dev/null\n\
             ( _ct_lease ) >/dev/null; echo \"rc $? exit $(cat $_LOG/$ATT.exit)\"; cd $_NR && find . -name att_l"));
        assert_eq!(out, "rc 125 exit 125");
    }

    /// A launch that ended before its run removes its room, on the hot store or the overflow volume, and never a started run's.
    // danger: lost-data: rooms of failed launches fill the disk, or a running job's room is removed under it.
    #[test]
    fn an_unstarted_room_goes_and_a_started_runs_room_stays() {
        let out = shell_in_home("room", &format!(
            "export R=$H/n; J=$R/hot/jobs; mkdir -p $J/att_h/wt $J/att_h/input/ro $H/v/fab-spill/att_s/wt $J/att_r/wt; chmod 555 $J/att_h/input/ro\n\
             ln -s $H/v/fab-spill/att_s $J/att_s; echo 1 > $H/fab/logs/att_r.mpid\n\
             for a in att_h att_s att_r; do bash -c {} _ $a; done; (cd $J && ls; cd $H/v/fab-spill && ls)", shell_quote(&format!("{ROOM_RM_SH}{DROP_UNSTARTED_ROOM_SH}"))));
        assert_eq!(out, "att_r");
    }

    // danger: lost-data: cancel deleting a kept/monitored/quota-held room loses debug data or orphans a quota lease.
    #[test]
    fn a_cancelled_attempt_removes_its_room_unless_kept_or_monitor_live_or_quota_unresolved() {
        let out = shell_in_home("cancel-room", &format!(
            r#"export R=$H/n; L=$H/fab/logs; J=$R/hot/jobs; mkdir -p $H/bin $J $H/v/fab-spill $R/claims
printf '%s\n' '#!/bin/sh' 'exit 0' > $H/bin/docker; chmod +x $H/bin/docker
# 1. Plain cancelled room with read-only subdir -> removed
mkdir -p $J/att_plain/ro $R/claims/att_plain; chmod 555 $J/att_plain/ro
# 2. Spilled cancelled room -> symlink and target removed
mkdir -p $H/v/fab-spill/att_spill/wt; ln -s $H/v/fab-spill/att_spill $J/att_spill
# 3. Room with .fab-keep inside -> kept
mkdir -p $J/att_keep_dir/wt; touch $J/att_keep_dir/.fab-keep
# 4. Room with logs/$ATT.keep -> kept
mkdir -p $J/att_keep_log/wt; touch $L/att_keep_log.keep
# 5. Spilled room with .fab-keep inside -> both symlink and target kept
mkdir -p $H/v/fab-spill/att_keep_spill/wt; touch $H/v/fab-spill/att_keep_spill/.fab-keep
ln -s $H/v/fab-spill/att_keep_spill $J/att_keep_spill
# 6. Room with a live monitor (.mpid whose cmdline names the attempt) -> kept (monitor owns teardown)
mkdir -p $J/att_mon_live/wt
bash -c 'trap "kill \$C 2>/dev/null; exit 0" TERM; sleep 30 & C=$!; wait' _ att_mon_live >/dev/null 2>&1 & MP=$!; echo $MP > $L/att_mon_live.mpid
# 7. Room with unresolved quota lease (fake stat reports gid 610001 and fake fab-quota fails) -> kept
mkdir -p $J/att_qfail/wt $J/att_nostat/wt $J/att_pending/wt
touch $L/att_pending.quota-pending
# 8. Room with resolved quota lease (fake stat reports gid 610002 and fake fab-quota succeeds) -> removed
mkdir -p $J/att_qok/wt
REAL_STAT=$(command -v stat)
printf '%s\n' '#!/bin/sh' 'case "$*" in *att_nostat*) exit 1;; *att_qfail*) echo 610001; exit 0;; *att_qok*) echo 610002; exit 0;; esac' "exec '$REAL_STAT' \"\$@\"" > $H/bin/stat
chmod +x $H/bin/stat
printf '%s\n' '#!/bin/sh' 'shift; exec "$@"' > $H/bin/sudo; chmod +x $H/bin/sudo
printf '%s\n' '#!/bin/sh' 'case "$*" in *att_qok*) exit 0;; *) exit 1;; esac' > $H/bin/fake-quota; chmod +x $H/bin/fake-quota
C={}
for a in att_plain att_spill att_keep_dir att_keep_log att_keep_spill att_mon_live att_qfail att_qok att_nostat att_pending; do
  FAB_QUOTA_BIN=$H/bin/fake-quota PATH=$H/bin:/usr/bin:/bin bash -c "$C" _ "$a" 0 >/dev/null 2>&1
done
kill $MP 2>/dev/null; wait $MP 2>/dev/null || true
echo "hot: $(cd $J && ls | tr '\n' ' ')"
echo "spill: $(cd $H/v/fab-spill && ls | tr '\n' ' ')"
[ -L $J/att_keep_spill ] && echo "keep_spill_link=yes"
"#, shell_quote(REMOTE_CANCEL_SH)));
        assert_eq!(
            out,
            "hot: att_keep_dir att_keep_log att_keep_spill att_mon_live att_nostat att_pending att_qfail \nspill: att_keep_spill \nkeep_spill_link=yes"
        );
    }

    /// A room on the overflow volume is a link at its usual path (SPILL_ROOM_SH): the written reading follows that link
    /// (and no other), and the run's end removes the link and the room it names (and nothing another link names).
    #[test]
    fn a_spilled_rooms_link_is_read_and_removed_with_its_room_and_no_other_link_is() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-spilled-room-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (root, vol, logs) = (dir.join("node"), dir.join("vol"), dir.join("logs"));
        fs::create_dir_all(root.join("hot/jobs")).unwrap();
        fs::create_dir_all(&logs).unwrap();
        for (key, under) in [("att_s", "fab-spill"), ("att_x", "elsewhere")] {
            let room = vol.join(under).join(key);
            fs::create_dir_all(room.join("target")).unwrap();
            fs::write(room.join("target/blob"), vec![7u8; 256 * 1024]).unwrap();
            std::os::unix::fs::symlink(&room, root.join("hot/jobs").join(key)).unwrap();
        }
        let written = |key: &str| {
            let script = format!("{WRITTEN_SH}\nWRITTEN_EVERY_S=0; WRITTEN_TIMEOUT_S=10; _written {key}; printf '%s %s\\n' \"${{WK:--}}\" \"${{WR:--}}\"");
            let out = Command::new("bash").args(["-c", &script]).env("R", &root).env("L", &logs).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let read = written("att_s");
        let kb: u64 = read.split(' ').next().unwrap().parse().unwrap_or_else(|_| panic!("the spilled room reads: {read}"));
        assert!(kb >= 256, "its bytes on the overflow volume are counted: {read}");
        assert_eq!(written("att_x"), "- -", "a link to anywhere else is never read");

        let rm = |key: &str| {
            let script = format!("{ROOM_RM_SH}SCRATCH={}; ATT={key}; _fab_room_rm", root.join("hot/jobs").join(key).display());
            assert!(Command::new("bash").args(["-c", &script]).status().unwrap().success());
        };
        rm("att_s");
        assert!(fs::symlink_metadata(root.join("hot/jobs/att_s")).is_err(), "the link goes");
        assert!(!vol.join("fab-spill/att_s").exists(), "and the room it names on the overflow volume");
        rm("att_x");
        assert!(fs::symlink_metadata(root.join("hot/jobs/att_x")).is_err(), "a stray link goes");
        assert!(vol.join("elsewhere/att_x/target/blob").exists(), "but what it names is not the run's to remove");
        fs::create_dir_all(root.join("hot/jobs/att_h/target")).unwrap();
        rm("att_h");
        assert!(!root.join("hot/jobs/att_h").exists(), "a room on the hot store goes as before");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_job_that_names_a_mounted_memory_folder_has_its_limit_raised_by_its_size() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-mem-folder-{}", std::process::id()));
        fs::create_dir_all(dir.join("hot/cache/repo/kept")).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        let r = root.display();
        let props = |mount: &str, name: &str, max: u64| {
            fs::write(root.join("mounts"), format!("tmpfs {r}/hot/cache/{mount} 0 0\n")).unwrap();
            let script = format!("{MEM_HOLD_SH}\ndeclare -A _JV=({name}); _NR={r}; RKEY=repo; _FOLDER_MAX={max}; PROPS=CPUWeight=7,MemoryHigh=100,MemoryMax=5000\n_mem_folder; echo \"$PROPS\"");
            let out = std::process::Command::new("bash").arg("-c").arg(script).env("FABD_PROC_ROOT", &root).output().unwrap();
            String::from_utf8(out.stdout).unwrap()
        };
        let (named, folder) = ("[FAB_MEMORY_FOLDER]=kept", "repo/kept tmpfs rw,size=4k,mode=700");
        let as_before = "CPUWeight=7,MemoryHigh=100,MemoryMax=5000\n";
        assert!(props(folder, named, 99_000).ends_with("CPUWeight=7,MemoryHigh=4196,MemoryMax=9096\n"));
        assert!(props(folder, named, 6000).ends_with(",MemoryMax=6000\n"), "never past what it may become");
        assert_eq!(props(folder, "", 99_000), as_before, "a job that names none");
        // A limit of its own; another project's mount; a folder that is no mount; no size to read.
        assert!(props(folder, named, 4_100).ends_with("CPUWeight=7,MemoryHigh=4100,MemoryMax=5000\n"));
        for (mount, max) in [(folder, 0), ("other/kept tmpfs rw,size=4k", 99_000), ("repo/else tmpfs rw,size=4k", 99_000), ("repo/kept tmpfs rw", 99_000)] {
            let said = props(mount, named, max);
            assert!(said.contains("raises no memory limit") && said.ends_with(as_before), "{mount}: {said}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A dead overflow-cache symlink for `sccache` or `corepack` must be dropped before `REMOTE_RUN_SH` runs `mkdir -p` for
    /// them, otherwise the job silently loses its compile cache and fails to create `COREPACK_HOME`.
    // danger: lost-data: dead overflow cache link disables sccache and breaks corepack dir setup on the next run.
    #[test]
    fn dead_overflow_cache_links_drop_before_sccache_and_corepack_mkdir() {
        use std::os::unix::fs::PermissionsExt;
        let start = REMOTE_RUN_SH.find(": \"${COREPACK_HOME:=$FAB_CACHE_HOME/corepack}\"").unwrap();
        let end = REMOTE_RUN_SH.find("# What this script opens for a sandboxed job").unwrap();
        let slice = &REMOTE_RUN_SH[start..end];
        let dir = std::env::temp_dir().join(format!("fleetd-fab-dead-cache-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (bin, cache, scratch) = (dir.join("bin"), dir.join("cache"), dir.join("scratch"));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(bin.join("sccache"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(bin.join("sccache"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("/missing-vol/fab-spill/.cache/12345/repo/sccache", cache.join("sccache")).unwrap();
        std::os::unix::fs::symlink("/missing-vol/fab-spill/.cache/12345/repo/corepack", cache.join("corepack")).unwrap();
        let script = format!(
            "unset COREPACK_HOME RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER\n\
             declare -A _JV=(); _own(){{ local w; for w; do export -- \"$w\"; done; }}; _fab_links(){{ :; }}\n\
             _JPATH={bin}:$PATH; RKEY=repo; FAB_COMPILE_CACHE='outside 8G'; FAB_CACHE_HOME={cache}; SCRATCH={scratch}\n\
             CARGO_HOME={dir}/cargo; npm_config_store_dir={dir}/pnpm; pnpm_config_store_dir={dir}/pnpm; HOME={dir}/home; TMPDIR={dir}/tmp\n\
             {slice}\nprintf 'SCCACHE_DIR=%s\\n' \"${{SCCACHE_DIR:-}}\"\n",
            bin = shell_quote(bin.to_str().unwrap()),
            cache = shell_quote(cache.to_str().unwrap()),
            scratch = shell_quote(scratch.to_str().unwrap()),
            dir = shell_quote(dir.to_str().unwrap()),
        );
        let out = Command::new("bash").args(["-c", &script]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let scc_meta = fs::symlink_metadata(cache.join("sccache")).expect("sccache dir should exist");
        let cp_meta = fs::symlink_metadata(cache.join("corepack")).expect("corepack dir should exist");
        assert!(scc_meta.is_dir() && !scc_meta.file_type().is_symlink(), "sccache must be a fresh dir:\n{stdout}");
        assert!(cp_meta.is_dir() && !cp_meta.file_type().is_symlink(), "corepack must be a fresh dir:\n{stdout}");
        assert!(stdout.contains(&format!("SCCACHE_DIR={}/sccache", cache.display())), "sccache must stay enabled:\n{stdout}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The default asks nothing of a node: without sccache only a project that named the cache is told.
    #[test]
    fn a_node_without_sccache_says_nothing_about_a_cache_nobody_asked_for() {
        let start = REMOTE_RUN_SH.find("if [ -n \"${FAB_COMPILE_CACHE:-}\" ]").unwrap();
        let end = REMOTE_RUN_SH.find("# What this script opens for a sandboxed job").unwrap();
        for (word, told) in [("all 20G", true), ("all 20G huge", true), ("all 20G default", false), ("outside 20G huge default", false)] {
            let script = format!("declare -A _JV=(); _JPATH=/nonexistent; RKEY=repo; FAB_COMPILE_CACHE='{word}'; FAB_CACHE_HOME=/nonexistent\n\
                 unset RUSTC_WRAPPER CARGO_BUILD_RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER\n\
                 mkdir() {{ :; }}\n{}", &REMOTE_RUN_SH[start..end]);
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert_eq!(said.contains("compiling without"), told, "{word}: {said}");
        }
    }

    /// A part of a line never moves a grant: 16 cut after its 1 by a read's timeout would leave the job on one core. The
    /// door's first read times out one byte into the line here, and what "rest" holds comes after a silent interval.
    // danger: stuck: a job that asked for 16 cores goes on with one, and nothing says so.
    #[test]
    fn a_resize_ask_that_is_not_a_whole_line_moves_no_grant() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-door-part-line-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (key, max, line, rest, ask, refused) in [
            ("cut", "4096", "16\\n", "", "1 16 0", false),
            ("long", "7", "resize 16\\n", "", "", true),
            ("open", "4096", "16", "8\\n4\\n", "1 4 0", true),
        ] {
            let room = dir.join(key);
            fs::create_dir_all(&room).unwrap();
            let script = format!("{DOOR_SH}{}", r#"
                _LOG=$1; ATT=att; rest=$4; cut=; _fab_nap() { :; }
                read() {
                  [ "$1 $2" = "-r -t" ] || { builtin read "$@"; return; }
                  [ -n "$cut" ] || { cut=1; builtin read -r -n 1 "${@:6}"; return 142; }
                  builtin read -r -t 0.2 "${@:4}" && return 0
                  local v=${!#}; [ -z "${!v}" ] || return 142
                  [ -n "$rest" ] || exit 0
                  printf "$rest" >&"$DFD"; rest=; return 142
                }
                mkfifo "$1/resize" && exec {DFD}<>"$1/resize" || exit 9
                printf "$3" >&"$DFD"; _fab_door "$1" "$1/resize" "$DFD" 5 "$2""#);
            let out = Command::new("bash").args(["-c", &script, "door"]).arg(&room).args([max, line, rest]).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{key}: {out:?}");
            assert_eq!(fs::read_to_string(room.join("att.resize-ask")).unwrap_or_default().trim(), ask, "{key}: {said}");
            assert_eq!(said.matches("INVALID").count(), usize::from(refused), "{key}: {said}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The resize door of a room on the overflow volume (SPILL_ROOM_SH): its usual path is fabd's own link to
    /// <work volume>/fab-spill/<attempt>, and the door reads asks and writes answers there. A link to anywhere else, or a
    /// link to a link, is not the room fabd made: the door stays closed and no answer is written through it.
    #[test]
    fn a_spilled_rooms_resize_door_opens_and_no_other_link_opens_one() {
        let dir = std::env::temp_dir().join(format!("fleetd-fab-spilled-door-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (root, vol, home) = (dir.join("node"), dir.join("vol"), dir.join("home"));
        let logs = home.join("fab/logs");
        fs::create_dir_all(root.join("hot/jobs")).unwrap();
        fs::create_dir_all(&logs).unwrap();
        for (key, under) in [("att_s", "fab-spill"), ("att_x", "elsewhere"), ("att_c", "fab-spill")] {
            let room = vol.join(under).join(key);
            if key == "att_c" {
                fs::create_dir_all(vol.join("real/att_c")).unwrap();
                fs::create_dir_all(vol.join("fab-spill")).unwrap();
                std::os::unix::fs::symlink(vol.join("real/att_c"), &room).unwrap();
            } else {
                fs::create_dir_all(&room).unwrap();
            }
            std::os::unix::fs::symlink(&room, root.join("hot/jobs").join(key)).unwrap();
        }
        fs::create_dir_all(root.join("hot/jobs/att_h")).unwrap();
        // The run's own steps: the FIFO in the room, held read-write on one fd, one ask in it, the door read for a while.
        let door = |key: &str| {
            let script = format!(
                "{DOOR_SH}_fab_nap() {{ sleep \"$1\"; }}\nATT={key}; SCRATCH=\"$R/hot/jobs/$ATT\"; _DOOR=\"$SCRATCH/resize\"\n\
                 mkfifo -m 600 -- \"$_DOOR\" && exec {{DFD}}<>\"$_DOOR\" || exit 9\nprintf '3\\n' >&$DFD\n\
                 _fab_door \"$SCRATCH\" \"$_DOOR\" \"$DFD\" 0.2 4096 & P=$!\nsleep 1.5; kill $P 2>/dev/null; wait $P 2>/dev/null; exit 0\n");
            let out = Command::new("bash").args(["-c", &script]).env("R", &root).env("_LOG", &logs).output().unwrap();
            assert!(out.status.success(), "{key}: {}", String::from_utf8_lossy(&out.stderr));
            let ask = fs::read_to_string(logs.join(format!("{key}.resize-ask"))).unwrap_or_default();
            (String::from_utf8_lossy(&out.stdout).into_owned(), ask.trim().to_owned())
        };
        let answer = |key: &str| {
            let script = format!("{DOOR_SH}{REMOTE_DOOR_ANSWER_SH}");
            let st = Command::new("bash").args(["-c", &script, "answer", key, "1", "3", "GRANTED 3"])
                .env("R", &root).env("HOME", &home).status().unwrap();
            assert!(st.success(), "{key}: the answer script ran");
        };
        let closed = "the job's resize door is closed";

        let (said, ask) = door("att_s");
        assert!(!said.contains(closed), "fabd's own spill link is the room fabd made: {said}");
        assert_eq!(ask, "1 3 0", "the ask in the spilled room's FIFO is recorded: {said}");
        answer("att_s");
        assert_eq!(fs::read_to_string(vol.join("fab-spill/att_s/resize.said")).unwrap_or_default(), "GRANTED 3\n",
            "the engine's answer lands in the spilled room");

        let (said, ask) = door("att_h");
        assert!(!said.contains(closed) && ask == "1 3 0", "a room on the hot store opens as before: {said}");

        for (key, what) in [("att_x", "a link to anywhere else"), ("att_c", "a link to a link")] {
            let (said, ask) = door(key);
            assert!(said.contains(&format!("directory is not the room fabd made; {closed}")), "{what} stays closed: {said}");
            assert!(ask.is_empty(), "{what}: no ask is read through it ({ask})");
            answer(key);
            let room = fs::canonicalize(root.join("hot/jobs").join(key)).unwrap();
            assert!(!room.join("resize.said").exists(), "{what}: no answer is written through it");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: secret: kept input blobs on nodes with hot outside $HOME stay readable by other OS accounts for 7 days if store/files carry group/other bits.
    #[test]
    fn input_store_and_materialized_files_are_owner_only_and_tighten_existing() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-fab-input-rights-{nonce}"));
        let _ = fs::remove_dir_all(&dir);
        let (node_root, hot_real, inputs_dir) = (dir.join("node"), dir.join("external-hot"), dir.join("hub-inputs"));
        for d in [&node_root, &hot_real] { fs::create_dir_all(d).unwrap(); }
        fs::set_permissions(&hot_real, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&hot_real, node_root.join("hot")).unwrap();

        let (old_bytes, data_bytes, exec_bytes) = (b"legacy\n".as_slice(), b"job secret\n".as_slice(), b"#!/bin/sh\necho ok\n".as_slice());
        let (old_sha, data_sha, exec_sha) = (sha256_hex(old_bytes), sha256_hex(data_bytes), sha256_hex(exec_bytes));
        let old_shard = hot_real.join("blobs").join(&old_sha[..2]);
        let (old_blob, old_x) = (old_shard.join(&old_sha), old_shard.join(format!("{old_sha}.x")));
        let old_tar_dir = hot_real.join("input");
        let old_tar = old_tar_dir.join(format!("{}.tar", "a".repeat(64)));
        let jobs_dir = hot_real.join("jobs");
        let legacy_att = jobs_dir.join("att_legacy");
        let legacy_input = legacy_att.join("input");
        let legacy_data = legacy_input.join("data");
        let legacy_file = legacy_data.join("old.txt");
        for d in [&old_shard, &old_tar_dir, &legacy_data] { fs::create_dir_all(d).unwrap(); }
        // Pre-seed legacy 0755 dirs, plus 0400/0500 blobs from the prior tightening so we prove materialize restores container-readability.
        for (p, b, m) in [(&old_blob, old_bytes, 0o400), (&old_x, old_bytes, 0o500), (&old_tar, b"legacy tar".as_slice(), 0o444), (&legacy_file, b"legacy input".as_slice(), 0o444)] {
            fs::write(p, b).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        }
        for d in [hot_real.join("blobs"), old_shard.clone(), old_tar_dir.clone(), jobs_dir.clone(), legacy_att.clone(), legacy_input.clone(), legacy_data.clone()] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (proj_blobs, proj_manifests) = (inputs_dir.join("proj/blobs"), inputs_dir.join("proj/manifests"));
        for d in [&proj_blobs, &proj_manifests] { fs::create_dir_all(d).unwrap(); }
        for (sha, bytes) in [(&old_sha, old_bytes), (&data_sha, data_bytes), (&exec_sha, exec_bytes)] {
            fs::write(proj_blobs.join(sha), bytes).unwrap();
        }
        let manifest_bytes = serde_json::to_vec(&json!({
            "format": INPUT_MANIFEST_FORMAT,
            "entries": [["sub", "dir", 0o750, null, 0], ["sub/data.txt", "file", 0o644, data_sha, data_bytes.len()], ["sub/run.sh", "file", 0o755, exec_sha, exec_bytes.len()], ["implicit/old.txt", "file", 0o644, old_sha, old_bytes.len()], ["implicit/old.sh", "file", 0o755, old_sha, old_bytes.len()]]
        })).unwrap();
        let manifest_sha = sha256_hex(&manifest_bytes);
        fs::write(proj_manifests.join(format!("{manifest_sha}.json")), &manifest_bytes).unwrap();

        let root_q = shell_quote(&node_root.to_string_lossy());
        let run = |script: &str, args: &[&str], cap: usize, writer: StdinWriter| {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", &format!("R={root_q}{LOCAL_TOOLS_SH}{script}"), "fabd-input"]).args(args);
            stream_into(cmd, "node-a", cap, Duration::from_secs(30), Duration::from_millis(20), &|| false, writer)
        };
        let mut req = ExecutionRequest {
            job_id: "job_1".into(), attempt_id: "att_manifest".into(), host: "node-a".into(), cores: 1,
            command: vec!["true".into()], workdir: None, source_bare_dir: None, tip: None, env: BTreeMap::new(),
            timeout_secs: Some(60), memory_props: vec![], cpu_claim: CpuClaim::default(), cargo_target: CargoTarget::NoTarget,
            input: Some(("proj".into(), manifest_sha.clone())), artifacts: vec![],
        };
        assert!(ship_input(&run, &req, resolve_staged_input(&inputs_dir, "proj", &manifest_sha).unwrap()).unwrap());

        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&hot_real.join("blobs")), mode(&old_shard), mode(&old_blob), mode(&old_x)), (0o700, 0o700, 0o444, 0o555));
        assert_eq!((mode(&old_tar_dir), mode(&old_tar)), (0o700, 0o400));
        assert_eq!((mode(&jobs_dir), mode(&legacy_input), mode(&legacy_data), mode(&legacy_file)), (0o700, 0o700, 0o755, 0o444));
        assert_eq!((mode(&hot_real.join("blobs").join(&data_sha[..2])), mode(&hot_real.join("blobs").join(&data_sha[..2]).join(&data_sha)), mode(&hot_real.join("blobs").join(&exec_sha[..2]).join(format!("{exec_sha}.x")))), (0o700, 0o444, 0o555));
        let att_dir = hot_real.join("jobs/att_manifest");
        assert_eq!((mode(&att_dir), mode(&att_dir.join("input")), mode(&att_dir.join("input/data")), mode(&att_dir.join("input/data/sub")), mode(&att_dir.join("input/data/implicit"))), (0o700, 0o700, 0o755, 0o750, 0o755));
        assert_eq!((mode(&att_dir.join("input/data/sub/data.txt")), mode(&att_dir.join("input/data/sub/run.sh")), mode(&att_dir.join("input/data/implicit/old.txt")), mode(&att_dir.join("input/data/implicit/old.sh"))), (0o444, 0o555, 0o444, 0o555));
        assert_eq!((fs::read(att_dir.join("input/data/sub/data.txt")).unwrap(), fs::read(att_dir.join("input/data/sub/run.sh")).unwrap()), (data_bytes.to_vec(), exec_bytes.to_vec()));

        let (mut tar_buf, tar_file_bytes) = (Vec::new(), b"from legacy tar\n".as_slice());
        push_tar_header(&mut tar_buf, b'0', b"nested/item.txt", b"", tar_file_bytes.len() as u64);
        tar_buf.extend_from_slice(tar_file_bytes);
        tar_buf.resize(tar_buf.len() + pad_512(tar_file_bytes.len() as u64) as usize + 1024, 0);
        let tar_sha = sha256_hex(&tar_buf);
        fs::write(proj_blobs.join(&tar_sha), &tar_buf).unwrap();
        req.attempt_id = "att_tar".into();
        req.input = Some(("proj".into(), tar_sha.clone()));
        assert!(ship_input(&run, &req, resolve_staged_input(&inputs_dir, "proj", &tar_sha).unwrap()).unwrap());
        assert_eq!((mode(&old_tar_dir), mode(&old_tar), mode(&old_tar_dir.join(format!("{tar_sha}.tar")))), (0o700, 0o400, 0o400));
        let tar_att = hot_real.join("jobs/att_tar");
        assert_eq!((mode(&tar_att), mode(&tar_att.join("input")), mode(&tar_att.join("input/data"))), (0o700, 0o700, 0o755));
        assert_eq!((mode(&tar_att.join("input/data/nested")), mode(&tar_att.join("input/data/nested/item.txt"))), (0o755, 0o444));
        assert_eq!(fs::read(tar_att.join("input/data/nested/item.txt")).unwrap(), tar_file_bytes);

        let mut drop_payload = Vec::new();
        for (k, d) in [(b"B".as_slice(), data_sha.as_str()), (b"B", exec_sha.as_str()), (b"T", tar_sha.as_str())] {
            push_nul(&mut drop_payload, &[k, d.as_bytes()]);
        }
        let drop_out = send_bytes(&run, DROP_INPUT_SH, &[], drop_payload).unwrap().unwrap();
        assert_eq!((drop_out.rc, drop_out.stdout.trim()), (0, "DROPPED 3 1"), "{}", drop_out.stderr);
        assert!(!hot_real.join("blobs").join(&data_sha[..2]).join(&data_sha).exists());
        assert!(!hot_real.join("blobs").join(&exec_sha[..2]).join(format!("{exec_sha}.x")).exists());
        assert!(!old_tar_dir.join(format!("{tar_sha}.tar")).exists() && old_blob.exists());
        assert_eq!(fs::read(att_dir.join("input/data/sub/data.txt")).unwrap(), data_bytes);
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: secret: another job inside the sandbox could read kept inputs if symlinked input stores or spill dirs stay unhidden.
    #[test]
    fn sandbox_hides_symlinked_input_store_and_unspilled_spill_dir() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let root = std::env::temp_dir().join(format!("fleetd-fab-sandbox-input-{nonce}"));
        let _ = fs::remove_dir_all(&root);
        let (bin, node_root, hot_real, blobs_real, input_real) = (root.join("bin"), root.join("node"), root.join("external-hot"), root.join("external-blobs"), root.join("external-input"));
        let scratch = node_root.join("hot/jobs/att_me");
        let (home, tmp, input_data, input_manifest) = (scratch.join("home"), scratch.join("tmp"), scratch.join("input/data"), scratch.join("input/manifest.json"));
        for d in [&bin, &node_root, &hot_real, &blobs_real, &input_real] { fs::create_dir_all(d).unwrap(); }
        for (src, dst) in [(&hot_real, node_root.join("hot")), (&blobs_real, hot_real.join("blobs")), (&input_real, hot_real.join("input"))] {
            std::os::unix::fs::symlink(src, dst).unwrap();
        }
        for d in [&home, &tmp, &input_data] { fs::create_dir_all(d).unwrap(); }
        fs::write(&input_manifest, b"{}").unwrap();
        fs::write(bin.join("bwrap"), "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(bin.join("bwrap"), fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new("bash")
            .args(["-c", SANDBOX_SH, "fabd-sandbox", node_root.to_str().unwrap(), "", "", "repo", "shared", "", "true"])
            .current_dir(&scratch).env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
            .env("FAB_JOB_SCRATCH", &scratch).env("HOME", &home).env("TMPDIR", &tmp)
            .env("FAB_INPUT_DIR", &input_data).env("FAB_INPUT_MANIFEST", &input_manifest).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let argv: Vec<String> = String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect();
        for hidden in [&hot_real, &blobs_real, &input_real] {
            assert!(argv.windows(2).any(|w| w == ["--tmpfs", hidden.to_str().unwrap()]), "missing --tmpfs {}: {argv:?}", hidden.display());
        }
        for own in [&input_data, &input_manifest] {
            assert!(argv.windows(3).any(|w| w == ["--ro-bind", own.to_str().unwrap(), own.to_str().unwrap()]), "missing --ro-bind {}: {argv:?}", own.display());
        }
        let _ = fs::remove_dir_all(&root);
    }

    // danger: secret: a package filler running npm postinstall reads the repo's mirror or caches through their logical paths when $R/hot or a mirror is symlinked.
    #[test]
    fn pkg_view_masks_logical_symlinked_mirror_and_cache_paths() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let root = std::env::temp_dir().join(format!("fleetd-fab-pkg-view-{nonce}"));
        let _ = fs::remove_dir_all(&root);
        let (bin, node_root, hot_real, cold_mirrors) = (root.join("bin"), root.join("node"), root.join("external-hot"), root.join("cold-mirrors"));
        for d in [&bin, &node_root, &hot_real, &cold_mirrors] { fs::create_dir_all(d).unwrap(); }
        std::os::unix::fs::symlink(&hot_real, node_root.join("hot")).unwrap();
        let cold_repo = cold_mirrors.join("repo.git");
        fs::create_dir_all(&cold_repo).unwrap();
        fs::create_dir_all(hot_real.join("mirrors")).unwrap();
        std::os::unix::fs::symlink(&cold_repo, hot_real.join("mirrors/repo.git")).unwrap();
        for sub in ["cache/repo", "cargo/repo", "pnpm-store/repo", "pnpm-store-2/repo", "jobs/att_fill/home", "jobs/att_fill/tmp"] {
            fs::create_dir_all(hot_real.join(sub)).unwrap();
        }
        let scratch = node_root.join("hot/jobs/att_fill");
        let (home, tmp) = (scratch.join("home"), scratch.join("tmp"));
        let logical_mirror = node_root.join("hot/mirrors/repo.git");
        let logical_cache = node_root.join("hot/cache/repo");
        let logical_cargo = node_root.join("hot/cargo/repo");
        let logical_npm_store = node_root.join("hot/pnpm-store/repo");
        let logical_pnpm_store = node_root.join("hot/pnpm-store-2/repo");
        fs::write(bin.join("bwrap"), "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(bin.join("bwrap"), fs::Permissions::from_mode(0o755)).unwrap();
        let out = Command::new("bash")
            .args(["-c", SANDBOX_SH, "fabd-sandbox", node_root.to_str().unwrap(), "", "", "repo", "shared", "", "true"])
            .current_dir(&scratch)
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
            .env("FAB_JOB_SCRATCH", &scratch)
            .env("HOME", &home)
            .env("TMPDIR", &tmp)
            .env("FAB_CACHE_HOME", &logical_cache)
            .env("CARGO_HOME", &logical_cargo)
            .env("npm_config_store_dir", &logical_npm_store)
            .env("pnpm_config_store_dir", &logical_pnpm_store)
            .env("FAB_PKG_VIEW", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let argv: Vec<String> = String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect();
        let last_idx = |needle: &[&str]| argv.windows(needle.len()).rposition(|w| w.iter().map(String::as_str).eq(needle.iter().copied()));
        for (bind_flag, logical) in [
            ("--ro-bind", &logical_mirror),
            ("--bind", &logical_cache),
            ("--bind", &logical_cargo),
            ("--bind", &logical_npm_store),
            ("--bind", &logical_pnpm_store),
        ] {
            let p = logical.to_str().unwrap();
            let bound = last_idx(&[bind_flag, p, p]).unwrap_or_else(|| panic!("expected {bind_flag} {p}: {argv:?}"));
            let masked = last_idx(&["--tmpfs", p]).unwrap_or_else(|| panic!("missing logical --tmpfs {p} after {bind_flag}: {argv:?}"));
            assert!(masked > bound, "--tmpfs {p} ({masked}) must come after {bind_flag} ({bound}): {argv:?}");
        }
        assert!(last_idx(&["--tmpfs", cold_repo.to_str().unwrap()]).is_some(), "resolved cold mirror must also be masked: {argv:?}");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: lost-data: a package layer skips binding the job's Cargo warm target or misroutes XDG_CACHE_HOME, while a Cargo layer disables pnpm RAM virtual store.
    #[test]
    fn sandbox_separates_package_layers_from_cargo_target_layers() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap());
        let root = std::env::temp_dir().join(format!("fleetd-fab-layer-split-{nonce}"));
        let _ = fs::remove_dir_all(&root);
        let (bin, node_root) = (root.join("bin"), root.join("node"));
        let scratch = node_root.join("hot/jobs/att_1");
        let (wt, home, tmp, warm_target, cold_target, base, up, work) = (
            scratch.join("wt"),
            scratch.join("home"),
            scratch.join("tmp"),
            node_root.join("hot/target/repo"),
            scratch.join("target"),
            node_root.join("hot/base/repo/npm-a/t"),
            scratch.join("layer/up"),
            scratch.join("layer/work"),
        );
        for d in [&bin, &wt, &home, &tmp, &warm_target, &cold_target, &base, &up, &work, &wt.join("node_modules")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(wt.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
        fs::write(bin.join("bwrap"), "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        fs::set_permissions(bin.join("bwrap"), fs::Permissions::from_mode(0o755)).unwrap();
        let target_mount = format!("/tmp/fab-target-split-{nonce}");
        let run = |layers: &str, cargo_target: &Path, target_mnt: Option<&str>| -> Vec<String> {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", SANDBOX_SH, "fabd-sandbox", node_root.to_str().unwrap(), "", "", "repo", "shared", "", "true"])
                .current_dir(&wt)
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
                .env("FAB_JOB_SCRATCH", &scratch)
                .env("HOME", &home)
                .env("TMPDIR", &tmp)
                .env("XDG_CACHE_HOME", home.join(".cache"))
                .env("FAB_HOME_PROFILE", "isolated-v1")
                .env("FAB_JOB_TMPFS_MB", "1024")
                .env("FAB_PNPM_TMP", "ram")
                .env("CARGO_TARGET_DIR", cargo_target)
                .env("FAB_LAYERS", layers)
                .env_remove("FAB_CHECKOUT_MOUNT")
                .env_remove("FAB_TARGET_PROFILES");
            if let Some(m) = target_mnt { cmd.env("FAB_TARGET_MOUNT", m); } else { cmd.env_remove("FAB_TARGET_MOUNT"); }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().lines().map(str::to_owned).collect()
        };
        let has = |argv: &[String], needle: &[&str]| argv.windows(needle.len()).any(|w| w.iter().map(String::as_str).eq(needle.iter().copied()));
        let pkg_layer = format!("{}|{}|{}|{}", wt.join("node_modules").display(), base.display(), up.display(), work.display());
        let cargo_layer = format!("{target_mount}|{}|{}|{}", base.display(), up.display(), work.display());

        // 1. Package layer + Cargo warm slot + FAB_TARGET_MOUNT: must still bind warm slot to target_mount, and must NOT enable pnpm RAM virtual store.
        let argv = run(&pkg_layer, &warm_target, Some(&target_mount));
        assert!(has(&argv, &["--bind", warm_target.to_str().unwrap(), &target_mount]), "package layer must not suppress Cargo target mount bind: {argv:?}");
        assert!(!has(&argv, &["--setenv", "npm_config_virtual_store_dir"]), "package layer must keep pnpm RAM virtual store off: {argv:?}");

        // 2. Package layer + Cargo warm slot WITHOUT FAB_TARGET_MOUNT: must still bind CARGO_TARGET_DIR.
        let argv = run(&pkg_layer, &warm_target, None);
        assert!(has(&argv, &["--bind", warm_target.to_str().unwrap(), warm_target.to_str().unwrap()]), "package layer must not suppress direct CARGO_TARGET_DIR bind: {argv:?}");

        // 3. Package layer + cold scratch CARGO_TARGET_DIR + FAB_TARGET_MOUNT: must NOT treat cold target as warm shared layer for XDG_CACHE_HOME.
        let argv = run(&pkg_layer, &cold_target, Some(&target_mount));
        assert!(has(&argv, &["--bind", cold_target.to_str().unwrap(), &target_mount]), "cold target must still bind: {argv:?}");
        assert!(!has(&argv, &["--setenv", "XDG_CACHE_HOME", &format!("{target_mount}/.fab-cache")]), "package layer must not route XDG_CACHE_HOME into cold scratch target: {argv:?}");

        // 4. Cargo target layer ONLY: must NOT bind CARGO_TARGET_DIR, MUST route XDG_CACHE_HOME into target_mount/.fab-cache, and MUST still allow pnpm RAM virtual store.
        let argv = run(&cargo_layer, &up, Some(&target_mount));
        assert!(!has(&argv, &["--bind", up.to_str().unwrap(), &target_mount]), "Cargo target layer must use overlay mount alone: {argv:?}");
        assert!(!has(&argv, &["--bind", up.to_str().unwrap(), up.to_str().unwrap()]), "Cargo target layer must not bind upper dir directly: {argv:?}");
        assert!(has(&argv, &["--setenv", "XDG_CACHE_HOME", &format!("{target_mount}/.fab-cache")]), "Cargo target layer should keep shared .fab-cache: {argv:?}");
        assert!(has(&argv, &["--setenv", "npm_config_virtual_store_dir"]), "Cargo target layer must not disable pnpm RAM virtual store: {argv:?}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ct_cap_counts_the_builds_a_nodes_threads_can_run_at_once() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-cap-cores-{}", std::process::id()));
        let cap = shell_fn(REMOTE_RUN_SH, "_ct_cap");
        // _gh_cpus stands for the compute slice's cpuset; 1 TiB of disk unless a line says less.
        let script = format!(
            "{GATE_HOLD_SH}{cap}_gh_cpus() {{ printf '%s' \"$CPUS\"; }}\n\
             df() {{ echo 1B-blocks; echo \"$SZ\"; }}\nSZ=$((1024 * 1073741824)); CTG=12; CTS=job.target_slot_max_gb; CTF=24576; CTR=0; GATE=; WTV=\n\
             at() {{ CPUS=$1; RESV=$2; CTN=$3; _ct_cap {r} 'hot disk' >/dev/null; echo \"$1/$2/$3=$_CAP\"; }}\n\
             at 0-7 1 10; at 0-7 0 10; at 0-127 4 20; at 0-47 2 14; at '' 1 10; at 0-1 0 10; at 0-7 8 10; at 0-7 0 3\n\
             SZ=$((36 * 1073741824)); at 0-127 0 10\n",
            r = shell_quote(root.to_str().unwrap()));
        let out = Command::new("bash").args(["-c", &script]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().collect::<Vec<_>>(),
            ["0-7/1/10=5", "0-7/0/10=5", "0-127/4/20=20", "0-47/2/14=14", "/1/10=10", "0-1/0/10=2", "0-7/8/10=2", "0-7/0/3=3", "0-127/0/10=1"]);
        // Placement counts the same: threads, reserve, the cap the disk left.
        assert_eq!([(8, 1, 10), (8, 0, 10), (128, 4, 20), (48, 2, 14), (0, 1, 10), (2, 0, 10), (8, 8, 10), (8, 0, 3), (128, 0, 1)]
            .map(|(total, reserve, cap)| super::warm_slots_by_threads(cap, total, reserve)), [5, 5, 20, 14, 10, 2, 2, 3, 1]);
    }

    #[test]
    fn target_ram_multislot_cap_try_and_admit() {
        let root = std::env::temp_dir().join(format!("fleetd-fab-nr-tram-multi-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (tram, nvme, logs, proc_dir) = (
            root.join("hot/target-ram"),
            root.join("hot/target"),
            root.join("logs"),
            root.join("proc"),
        );
        for d in [&tram, &nvme, &logs, &proc_dir] { fs::create_dir_all(d).unwrap(); }
        fs::write(proc_dir.join("meminfo"), "MemTotal: 134217728 kB\nMemAvailable: 67108864 kB\n").unwrap();
        let funcs = ["_ct_target_ram_admit", "_ct_bytes", "_ct_near", "_ct_order", "_ct_cap", "_ct_try"]
            .map(|n| shell_fn(REMOTE_RUN_SH, n))
            .concat();

        let run_bash = |body: &str| -> String {
            let script = format!(
                "{funcs}\n_GH_LOCK={GATE_LOCK_CMD}; _NR={r}; _LOG={r}/logs; FABD_PROC_ROOT={r}/proc\n\
                 CTS=job.target_slot_max_gb; _CT_CLOSEST_S=0; _CT_CLOSEST_PCT=50; CTX=5; GATE=; CTR=0\n{body}\n",
                r = shell_quote(root.to_str().unwrap())
            );
            let out = Command::new("bash").args(["-c", &script]).output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // 1. _ct_cap: 48 GiB tmpfs -> 6 slots, 40 GiB tmpfs -> 5 slots under CTG=24/32, while NVMe (WTV="") still uses full CTG.
        let cap_out = run_bash(
            r#"
            df() {
              case "$*" in
                *size*) echo 1B-blocks; echo "$MOCK_SZ";;
                *avail*) echo Avail; echo "$MOCK_AV";;
              esac
            }
            CTN=10
            MOCK_SZ=$((48 * 1073741824)); CTF=$(((48 * 1024) * 15 / 100))
            WTV=ram; CTG=24; _ct_cap "$_NR/hot/target-ram" "hot disk" >/dev/null; echo "ram48_ctg24=$_CAP"
            WTV=ram; CTG=32; _ct_cap "$_NR/hot/target-ram" "hot disk" >/dev/null; echo "ram48_ctg32=$_CAP"
            WTV="";  CTG=24; _ct_cap "$_NR/hot/target"     "hot disk" >/dev/null; echo "nvme48_ctg24=$_CAP"
            MOCK_SZ=$((40 * 1073741824)); CTF=$(((40 * 1024) * 15 / 100))
            WTV=ram; CTG=24; _ct_cap "$_NR/hot/target-ram" "hot disk" >/dev/null; echo "ram40_ctg24=$_CAP"
            MOCK_SZ=$((200 * 1073741824)); CTF=20480
            WTV="";  CTG=24; _ct_cap "$_NR/hot/target"     "hot disk" >/dev/null; echo "nvme200_ctg24=$_CAP"
            "#,
        );
        assert!(cap_out.contains("ram48_ctg24=6\n"), "{cap_out}");
        assert!(cap_out.contains("ram48_ctg32=6\n"), "{cap_out}");
        assert!(cap_out.contains("nvme48_ctg24=1\n"), "{cap_out}");
        assert!(cap_out.contains("ram40_ctg24=5\n"), "{cap_out}");
        assert!(cap_out.contains("nvme200_ctg24=7\n"), "{cap_out}");

        // 2. _ct_try: with slot 0 held and avail=20 GiB on 48 GiB tmpfs (CTF=7372 MB), WTV=ram creates slot 1 under CTG=24/32,
        //    whereas NVMe (WTV="") refuses because 20 GiB < 7.2 GiB + 24 GiB.
        let try_out = run_bash(
            r#"
            df() {
              case "$*" in
                *size*) echo 1B-blocks; echo $((48 * 1073741824));;
                *avail*) echo Avail; echo $((20 * 1073741824));;
              esac
            }
            mkdir -p "$_NR/hot/target-ram/.lease" "$_NR/hot/target-ram/repo" "$_NR/hot/target/.lease" "$_NR/hot/target/repo"
            : > "$_LOG/att_hold.spec"
            printf 'att_hold\n' > "$_NR/hot/target-ram/.lease/repo.0"
            printf 'att_hold\n' > "$_NR/hot/target/.lease/repo.0"
            ATT=att_new; CTK=repo; CTF=$(((48 * 1024) * 15 / 100)); CTG=32
            WTV=ram; WTN=; WTFD=
            if _ct_try "$_NR/hot/target-ram" 6 0 >/dev/null; then echo "ram_try=ok:$WTN"; exec {WTFD}>&-; else echo "ram_try=fail:$_CTF0"; fi
            WTV=""; CTG=24; WTN=; WTFD=
            if _ct_try "$_NR/hot/target" 6 0 >/dev/null; then echo "nvme_try=ok:$WTN"; exec {WTFD}>&-; else echo "nvme_try=fail:$_CTF0"; fi
            "#,
        );
        assert!(try_out.contains("ram_try=ok:1\n"), "{try_out}");
        assert!(try_out.contains("nvme_try=fail:20\n"), "{try_out}");

        // 3. _ct_target_ram_admit: admits a second repo at avail=20 GiB even when CTG=32, still refuses pct>=85% or av<4 GiB.
        let admit_out = run_bash(
            r#"
            stat() {
              if [ "$1" = -f ] && [ "$2" = -c ] && [ "$3" = %T ]; then echo tmpfs; return 0; fi
              command stat "$@"
            }
            df() {
              echo 'Filesystem 1024-blocks Used Available Capacity Mounted'
              echo "tmpfs $MOCK_SZ_K $MOCK_USED_K $MOCK_AV_K 0% $_NR/hot/target-ram"
            }
            _TRAM=1; CTM=warm; CTO=; CTG=32; CTK=second_repo
            # 48 GiB tmpfs, 28 GiB used, 20 GiB avail (58% < 85%, av >= 4 GiB, MemAvailable 64 GiB >= 16 GiB)
            MOCK_SZ_K=$((48 * 1048576)); MOCK_USED_K=$((28 * 1048576)); MOCK_AV_K=$((20 * 1048576))
            WTV=; _TRAM_USED=0
            if _ct_target_ram_admit >/dev/null; then echo "admit_20g=ok:$WTV:$_TRAM_USED"; else echo "admit_20g=fail"; fi
            # Refuses at pct >= 85% (41 GiB used / 48 GiB = 85%)
            MOCK_SZ_K=$((48 * 1048576)); MOCK_USED_K=$((41 * 1048576)); MOCK_AV_K=$((7 * 1048576))
            if _ct_target_ram_admit >/dev/null; then echo "admit_85pct=ok"; else echo "admit_85pct=fail"; fi
            # Refuses at av < 4 GiB when sz >= 8 GiB (16 GiB total, 13 GiB used = 81% < 85%, 3 GiB avail < 4 GiB)
            MOCK_SZ_K=$((16 * 1048576)); MOCK_USED_K=$((13 * 1048576)); MOCK_AV_K=$((3 * 1048576))
            if _ct_target_ram_admit >/dev/null; then echo "admit_3g=ok"; else echo "admit_3g=fail"; fi
            "#,
        );
        assert!(admit_out.contains("admit_20g=ok:ram:1\n"), "{admit_out}");
        assert!(admit_out.contains("admit_85pct=fail\n"), "{admit_out}");
        assert!(admit_out.contains("admit_3g=fail\n"), "{admit_out}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn packed_exit_matches_legacy_sidecars_and_leaves_only_log_and_exit() {
        let root = std::env::temp_dir().join(format!("fleetd-pack-exit-{}-{}", std::process::id(), now_ms()));
        let (home, run_dir) = (root.join("home"), root.join("shm-run"));
        let logs = home.join("fab/logs");
        fs::create_dir_all(&logs).unwrap(); fs::create_dir_all(&run_dir).unwrap();
        let fields: &[(&str, &str)] = &[
            ("boot", "boot-uuid-123\n"), ("cost", "9876543\n"), ("waits", "10 20 30 40 50 8:0:sda:100:200\n"),
            ("resources", "536870912 1073741824\n"), ("kinds", "build:2:1500:3000:2500\n"),
            ("hops", "scratch-leased-slot 1798240000\n"), ("slot", "1 4096 8192 kept\n"),
            ("tmpuse", "2048 8192 0\n"), ("boxio", "1 0 8:0:sda:50:90\n"), ("boxcpu", "20500000 0\n"), ("incremental", ""), ("cargo", "1\n"),
            ("oomkill", "fab.slice 1000000000 big.service 900000000 500000000\n"),
            ("view", "3 2 1 /etc/foo\n"), ("pidsmax", "512 4\n"), ("targetramfull", "2\n"),
            ("quota", "observe 9001 1000 2000 1500 0 0\n"),
        ];
        for (k, v) in [("att_legacy.log", "ok\n"), ("att_legacy.exit", "0\n"), ("att_legacy.hotdisk", "111111 222222\n"),
                       ("att_legacy.stopped", "box-memguard 424242\n"), ("att_pack.log", "ok\n"),
                       ("att_pack.stopped", "box-memguard 424242\n"), ("att_pack.boot", "boot-uuid-123\n"),
                       ("att_pack.tmpuse", "2048 8192 0\n"), ("att_pack.boxio", "1 0 8:0:sda:50:90\n"),
                       ("att_pack.boxcpu", "20500000 0\n")] { fs::write(logs.join(k), v).unwrap(); }
        for (suf, body) in fields {
            fs::write(logs.join(format!("att_legacy.{suf}")), body).unwrap();
            if !matches!(*suf, "boot" | "tmpuse" | "boxio" | "boxcpu") { fs::write(run_dir.join(format!("att_pack.{suf}")), body).unwrap(); }
        }
        for s in ["mpid", "pid", "cgroup", "grant", "target", "warm", "lease", "written", "gate", "booked", "adopt", "wait", "resize-ask", "resize-done", "writes"] {
            fs::write(logs.join(format!("att_pack.{s}")), "x\n").unwrap();
        }
        for s in ["cgstat", "memjob", "boxpeak", "pids", "unstarted", "stamps"] {
            fs::write(run_dir.join(format!("att_pack.{s}")), "x\n").unwrap();
        }
        fs::write(logs.join("att_pack.quota-pending"), "9001\n").unwrap();
        let script = format!("{}\n{}\n_HOT='111111 222222'\n_fab_pack_exit 0\n_fab_clean_run\n",
            shell_fn(REMOTE_RUN_SH, "_fab_pack_exit"), shell_fn(REMOTE_RUN_SH, "_fab_clean_run"));
        assert!(Command::new("bash").args(["-uc", &script]).env("_LOG", &logs).env("_RUN", &run_dir).env("ATT", "att_pack").status().unwrap().success());
        assert!(!run_dir.exists());
        assert_eq!(fs::read_to_string(logs.join("att_pack.exit")).unwrap(), "0\n");
        let mut pack_files: Vec<String> = fs::read_dir(&logs).unwrap().filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).filter(|n| n.starts_with("att_pack.")).collect();
        pack_files.sort();
        assert_eq!(pack_files, vec!["att_pack.exit", "att_pack.log", "att_pack.meta", "att_pack.quota-pending", "att_pack.stopped"]);

        let lookup = Command::new("bash").args(["-c", &lookup_sh(), "lookup", "att_legacy", "att_pack"]).env("HOME", &home).env("R", &root).output().unwrap();
        assert!(lookup.status.success(), "{lookup:?}");
        let stdout = String::from_utf8_lossy(&lookup.stdout);
        let rows: Vec<&str> = stdout.lines().skip(1).collect();
        let (legacy, packed) = (parse_lookup_row(rows[0]).unwrap(), parse_lookup_row(rows[1]).unwrap());
        assert_eq!((packed.state, packed.terminal_resources, packed.python), (legacy.state, legacy.terminal_resources, legacy.python));

        let adopt = Command::new("bash").args(["-c", &format!("{LIFELINE_SH}\n{REMOTE_ADOPT_SH}"), "adopt", "att_pack", "probe", "1", "0", "50"]).env("HOME", &home).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&adopt.stdout).trim(), "EXIT 0 log");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_run_sh_leaves_at_most_two_log_files_on_normal_exit() {
        let root = std::env::temp_dir().join(format!("fleetd-run-twofiles-{}-{}", std::process::id(), now_ms()));
        let (home, wdir) = (root.join("home"), root.join("work"));
        let logs = home.join("fab/logs");
        fs::create_dir_all(&logs).unwrap(); fs::create_dir_all(&wdir).unwrap();
        let script = format!(
            "_GH_LOCK={GATE_LOCK_CMD}\n_FOLDER_MAX=0\n_BOXED=\n_TASKS_MAX=0\n_JOB_ENV_SH='exec \"$@\"'\n_BROWSERS_DIR=\n_FAB_MIN_FREE_GB=0\n_FAB_SCRATCH_ASK_GB=0\n_MEM_SHARE=0\n_MEM_RESV=0\n_MEM_RAM=0\n_MJ_EVERY_MS=200\n_MJ_MIN=1\n_CT_CLOSEST_S=0\n_CT_CLOSEST_PCT=0\n_CT_SETTLE_S=0\n_TMP_MB=0\n_SPARES=0\n_TRAM=0\n_OWN_N=\n_OWN_WAIT=0\n_OWN_LOOK=5\n_OWN_BOOK=\n_FAB_V=\n_FAB_NO_SYNC=0\n_FAB_HOT_QUOTA=\n{}{GATE_HOLD_SH}{MEM_HOLD_SH}{SLOT_SWEEP_SH}{LIFELINE_SH}{DOOR_SH}{EXIT_COST_SH}{LINK_SLOTS_SH}{JOB_MEM_SH}{OWN_CORES_SH}{ROOM_RM_SH}{SPARE_CHECKOUT_SH}{}{}{}{REMOTE_RUN_SH}",
            fab_read_sh!(), crate::cache_ram::run_sh(), crate::layers::run_sh(), crate::pkg_base::run_sh(),
        );
        let run_sh = root.join("run.sh");
        fs::write(&run_sh, &script).unwrap();
        let mut child = Command::new("bash")
            .arg(&run_sh)
            .args(["att_e2e", "job_e2e", "1", "fab.slice", wdir.to_str().unwrap(), "",
                   "1", "", "", "0", "cold", "", "", "0", "", "", "0", "0", "50", "0", "0", "97"])
            .env("HOME", &home).env("R", &root).env_remove("XDG_RUNTIME_DIR")
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        let mut frame = encode_remote_env(&BTreeMap::new()).unwrap();
        frame.push(0);
        frame.extend(encode_remote_argv(&["echo".into(), "hello-packed".into()], 4096).unwrap());
        let mut stdin = child.stdin.take().unwrap();
        std::io::Write::write_all(&mut stdin, &frame).unwrap();
        let out = child.wait_with_output().unwrap();
        drop(stdin);
        assert!(out.status.success(), "stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("hello-packed"));
        let mut files: Vec<String> = fs::read_dir(&logs).unwrap().filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect();
        files.sort();
        assert_eq!(files, vec!["att_e2e.exit", "att_e2e.log", "att_e2e.meta"]);
        assert_eq!(fs::read_to_string(logs.join("att_e2e.exit")).unwrap(), "0\n");
        let meta_text = fs::read_to_string(logs.join("att_e2e.meta")).unwrap();
        assert!(meta_text.starts_with("meta-v1\n") && meta_text.contains("\nboot ") && meta_text.contains("\nresources "), "{meta_text}");
        let lookup = Command::new("bash").args(["-c", &lookup_sh(), "lookup", "att_e2e"]).env("HOME", &home).env("R", &root).output().unwrap();
        assert_eq!(parse_lookup_row(String::from_utf8_lossy(&lookup.stdout).lines().nth(1).unwrap()).unwrap().state, "exited");
        let _ = fs::remove_dir_all(&root);
    }
}
