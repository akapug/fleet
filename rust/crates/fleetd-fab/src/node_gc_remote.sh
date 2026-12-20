set -u
DAYS="${1:-7}"
FILL_CAP="${2:-85}"
H=${FAB_HOT_BASE:-$R/hot}; [ -e "$H" ] || H=$R
L="$HOME/fab/logs"
OUTD="$HOME/fab/out"
mkdir -p "$R" "$L" "$OUTD" 2>/dev/null || { echo "gc: 1 reap(s) FAILED: node root unreadable"; exit 1; }
exec 9>"$R/.gc.lock" || { echo "gc: 1 reap(s) FAILED: cannot open gc lock"; exit 1; }
flock -n 9 || { echo "gc: busy: another gc pass is running"; exit 75; }
FREED_ALL=0
FAIL=0
FAIL_WHY=""
RECLAIM="${3:-0}"
RIMG="${4:-}"
ME_U=$(id -u 2>/dev/null)
ME_G=$(id -g 2>/dev/null)
# Both removal routes use one same-mount claim. No size probe, recursive removal, or Docker bind
# uses the mutable original pathname. If the claim or a recheck fails, leave the entry in custody.
claim_dir() {
  local QN="$R/gc-quarantine" QR MOUNT ROOT_MOUNT
  case "$DI" in *[0-9]:[0-9]*) ;; *) LEFT="no dev:inode was read for it when judged"; return 1;; esac
  if [ "$C" = out ]; then
    out_root_ok || { LEFT="$OUT_WHY"; return 1; }
    out_key_ok "$B" || { LEFT="not a valid job key"; return 1; }
  fi
  [ -n "$ME_U" ] && [ -d "$D" ] && [ ! -L "$D" ] || { LEFT="judged path is no longer a plain directory"; return 1; }
  MOUNT=$(stat -c '%d %m' -- "${D%/*}" 2>/dev/null) && ROOT_MOUNT=$(stat -c '%d %m' -- "$R" 2>/dev/null) || {
    LEFT="cannot read the candidate's mount"; return 1;
  }
  if [ "$C" = hot ] && [ "$MOUNT" != "$ROOT_MOUNT" ]; then
    # The jobs parent is where the login can remove entries, even on a read-only hot parent.
    # Its ordinary glob skips this hidden custody; the native dry inventory excludes it too.
    QN="${D%/*}/.gc-quarantine"
    LOCAL_ONLY=1
  fi
  [ -e "$QN" ] || [ -L "$QN" ] || mkdir -m 0700 -- "$QN" 2>/dev/null
  if [ -L "$QN" ] || [ ! -d "$QN" ] || [ "$(stat -c '%u %a' -- "$QN" 2>/dev/null)" != "$ME_U 700" ]; then
    LEFT="quarantine $QN is not a plain mode 0700 directory the login owns"; return 1
  fi
  QR=$(realpath -e -- "$QN" 2>/dev/null)
  [ -n "$QR" ] || { LEFT="quarantine $QN does not resolve"; return 1; }
  if [ "$(stat -c '%d %m' -- "$QR" 2>/dev/null)" != "$MOUNT" ]; then
    LEFT="quarantine $QR is on another mount than $D"; return 1
  fi
  QROOT_ID=$(stat -c '%d:%i' -- "$QR" 2>/dev/null) || { LEFT="quarantine identity did not read"; return 1; }
  Q="$QR/$C.$B.$NOW.$$"
  [ ! -e "$Q" ] && [ ! -L "$Q" ] || { LEFT="quarantine entry $Q exists"; return 1; }
  # Refuse a cross-mount copy or a clobber. Older mv without these options also fails closed.
  if ! mv --no-copy -nT -- "$D" "$Q" 2>/dev/null || [ -e "$D" ] || [ -L "$D" ]; then
    LEFT="cannot prove the quarantine claim"
    if [ -e "$Q" ] || [ -L "$Q" ]; then LEFT="$LEFT; kept at $Q"; fi
    return 1
  fi
  CLAIMED=1
}

claim_parent_current() {
  local parent=${Q%/*}
  [ ! -L "$parent" ] && [ -d "$parent" ] &&
    [ "$(stat -c '%d:%i %u %a' -- "$parent" 2>/dev/null)" = "$QROOT_ID $ME_U 700" ]
}

# Keep the node's hot job marker (docker_gc::job_state) as well as the legacy log marker.
socket_retained(){ local S="${2:-$H/jobs/$1}/socket-retained"
  [ -e "$S" ] || [ -L "$S" ] || [ -e "$L/$1.socket-retained" ] || [ -L "$L/$1.socket-retained" ]; }

# The directory's inode and internal markers must still be eligible, along with the job's external
# claims and logs at the original name. This is rechecked after the rename and before either route.
claimed_eligible() {
  local MT QP
  claim_parent_current || { LEFT="the quarantine identity or permissions changed"; return 1; }
  QP=$(realpath -e -- "$Q" 2>/dev/null)
  if [ -L "$Q" ] || [ ! -d "$Q" ] || [ "$(stat -c %u -- "$Q" 2>/dev/null)" != "$ME_U" ] || [ "$QP" != "$Q" ]; then
    LEFT="the judged path was swapped (not a plain directory the login owns once quarantined)"; return 1
  fi
  if [ "$(stat -c %d:%i -- "$Q" 2>/dev/null)" != "$DI" ]; then
    LEFT="the entry at the judged name is not the judged dir (dev:inode $DI)"; return 1
  fi
  MT=$(stat -c '%Y' -- "$Q" 2>/dev/null) || { LEFT="the claimed directory age did not read"; return 1; }
  if ! [ "$MT" -lt "$(class_cutoff "$C")" ] || [ -e "$D" ] || [ -L "$D" ] || [ -e "$Q/.fab-keep" ] || [ -L "$Q/.fab-keep" ] ||
    { [ "$C" = out ] && { [ -e "$Q/.fab-gate-authority" ] || [ -L "$Q/.fab-gate-authority" ] || socket_retained "$B"; }; } ||
    { [ "$C" = hot ] && { [ -e "$R/claims/$B" ] || [ -L "$R/claims/$B" ] || socket_retained "$B" "$Q"; }; } ||
    { [ -e "$L/$B.spec" ] && [ ! -e "$L/$B.exit" ]; }; then
    LEFT="the claimed directory is no longer eligible"; return 1
  fi
}

# A dead dir the login owns whole can still refuse rm -rf: a directory it made read-only (a release tree is sealed so on
# purpose) or unreadable. Give each such directory the login owns u+rwx, before find reads into it, inside the claimed
# dir only: find follows no link and stays on the dir's mount. A dir holding another uid's entries is the Docker
# reclaim's. UNLOCKED counts the directories changed.
unlock_owned() {
  local N
  [ -z "$(find "$Q" ! -user "$ME_U" -print -quit 2>/dev/null)" ] || return 1
  N=$(find "$Q" -xdev -type d -user "$ME_U" ! -perm -u=rwx -exec chmod u+rwx -- {} \; -printf . 2>/dev/null)
  [ -n "$N" ] || return 1
  claimed_eligible || return 1
  rm -rf -- "$Q" 2>/dev/null || { LEFT="still not removable after making ${#N} read-only directories writable"; return 1; }
  UNLOCKED=${#N}
}

reclaim_claimed() {
  [ -n "$ME_G" ] && [ -n "$(find "$Q" ! -user "$ME_U" -print -quit 2>/dev/null)" ] || return 1
  if [ "$RECLAIM" != 1 ]; then LEFT="entries not owned by uid $ME_U; node.gc_docker_reclaim off"
  elif [ "$LOCAL_ONLY" = 1 ]; then LEFT="Docker reclaim is not available on the separate hot mount"
  elif ! command -v docker >/dev/null 2>&1; then LEFT="entries not owned by uid $ME_U; no docker on this node"
  elif case "$Q" in *[,:\"]*) true;; *) false;; esac; then LEFT="a path with , : or a quote cannot be bound"
  elif case "$RIMG" in ?*@sha256:????????????????????????????????????????????????????????????????) false;; *) true;; esac; then LEFT="entries not owned by uid $ME_U; node.gc_docker_reclaim_image '$RIMG' is not pinned as name@sha256:digest"
  elif ! docker image inspect "$RIMG" >/dev/null 2>&1; then LEFT="entries not owned by uid $ME_U; reclaim image $RIMG not present locally, not pulled"
  elif ! claimed_eligible; then return 1
  elif ! docker run --rm --pull never --network none --mount "type=bind,src=$Q,dst=/x" "$RIMG" chown -R -h -P "$ME_U:$ME_G" /x >/dev/null 2>&1; then
    LEFT="docker reclaim through $RIMG failed"
  elif ! claimed_eligible; then return 1
  elif ! rm -rf -- "$Q" 2>/dev/null && ! unlock_owned; then LEFT="still not removable after the docker reclaim through $RIMG"
  else return 0
  fi
  return 1
}

reap_dir() {
  local C=$1 D=$2 DI=$3 B=${2##*/} SZ WHY LEFT="" Q="" QROOT_ID="" CLAIMED=0 LOCAL_ONLY=0 DONE=0 UNLOCKED=0
  if claim_dir && claimed_eligible; then
    SZ=$(du -sb -- "$Q" 2>/dev/null | awk '{print $1}')
    if claimed_eligible; then
      if rm -rf -- "$Q" 2>/dev/null; then DONE=1
      elif claimed_eligible && unlock_owned; then
        echo "class $C: removed $B after making $UNLOCKED read-only directories writable (in quarantine, links not followed)"
        DONE=1
      elif claimed_eligible && reclaim_claimed; then
        echo "class $C: reclaimed $B through docker ($RIMG chown -R -h -P $ME_U:$ME_G in quarantine, network none)"
        DONE=1
      fi
    fi
  fi
  if [ "$DONE" = 1 ]; then
    FREED_ALL=$((FREED_ALL + ${SZ:-0}))
    echo "reaped $C $B (${SZ:-0} bytes)"
    return 0
  fi
  WHY="$C: failed to remove $D"
  if [ "$CLAIMED" = 1 ]; then
    if ! claim_parent_current; then
      LEFT="${LEFT:-the quarantine changed}; cannot restore from $Q"
    elif [ -e "$Q" ] || [ -L "$Q" ]; then
      # Never replace an entry made at the original name after our claim.
      mv --no-copy -nT -- "$Q" "$D" 2>/dev/null || :
      if [ -e "$Q" ] || [ -L "$Q" ]; then LEFT="${LEFT:-cannot restore the claimed directory}; kept at $Q"; fi
    fi
  fi
  if [ -n "$LEFT" ]; then
    echo "class $C: left $B ($LEFT)"
    WHY="$WHY ($LEFT)"
  fi
  FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="$WHY"
  return 1
}
NOW=$(date +%s 2>/dev/null || echo 0)
CUTOFF=$((NOW - DAYS * 86400))
OUT_CUTOFF=$((NOW - (DAYS + 1) * 86400))
class_cutoff(){ if [ "$1" = out ]; then echo "$OUT_CUTOFF"; else echo "$CUTOFF"; fi; }
DGC="${12:-0}"; DGRACE="${13:-900}"
case "$DGRACE" in ''|*[!0-9]*) DGRACE=900;; esac
if [ -d "$L" ]; then
  for EX in "$L/"*.exit; do
    [ -e "$EX" ] || continue
    BASE=${EX##*/}; K=${BASE%.exit}
    case "$K" in gate-*) continue;; esac
    socket_retained "$K" && continue
    MT=$(stat -c %Y -- "$EX" 2>/dev/null || echo "$NOW")
    if [ "$MT" -lt "$CUTOFF" ]; then
      # Even --days 0 must leave Docker its end time across passes. Keep .exit with
      # .kill-intent so this loop finds and expires both after the later marker ages out.
      HOLD_END=0
      if [ "$DGC" = 1 ]; then
        if [ -e "$L/$K.kill-intent" ]; then
          KM=$(stat -c %Y -- "$L/$K.kill-intent" 2>/dev/null || echo "$NOW")
          [ "$KM" -le "$MT" ] || MT=$KM
        fi
        [ $((NOW - MT)) -ge "$DGRACE" ] || HOLD_END=1
      fi
      SZ=0
      for F in "$L/$K."*; do
        [ -e "$F" ] || continue
        if [ "$HOLD_END" = 1 ] && { [ "$F" = "$EX" ] || [ "$F" = "$L/$K.kill-intent" ]; }; then continue; fi
        FSZ=$(stat -c %s -- "$F" 2>/dev/null || echo 0)
        if rm -f -- "$F" 2>/dev/null; then
          SZ=$((SZ + FSZ))
        else
          FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="logs: failed to remove $F"
        fi
      done
      FREED_ALL=$((FREED_ALL + SZ))
    fi
  done
fi
# The out root is reaped only while it is a real directory that resolves inside the node root, and an entry only under a
# valid job key (fleetd_fab::path_segment), as node_gc_classes::worker_inventory reads them; claim_dir rechecks the root
# just before its rename. Anything else is held, and a root that fails is a failed step.
out_root_ok(){ local RR OR
  [ -d "$OUTD" ] && [ ! -L "$OUTD" ] || { OUT_WHY="out root $OUTD is not a real directory"; return 1; }
  RR=$(realpath -e -- "$R" 2>/dev/null) && OR=$(realpath -e -- "$OUTD" 2>/dev/null) || { OUT_WHY="out root $OUTD does not resolve"; return 1; }
  case "$OR/" in "$RR/"?*) return 0;; esac
  OUT_WHY="out root $OUTD resolves to $OR, outside the node root $RR"; return 1
}
out_key_ok(){ case "$1" in ''|.|*..*|*/*|*\\*) return 1;; esac; }
OUT_WHY=
if { [ -e "$OUTD" ] || [ -L "$OUTD" ]; } && ! out_root_ok; then
  echo "class out: left every entry ($OUT_WHY)"
  FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="out: $OUT_WHY"
elif [ -d "$OUTD" ]; then
  for D in "$OUTD/"*; do
    [ -e "$D" ] || continue
    [ -L "$D" ] && continue
    BASE=${D##*/}
    out_key_ok "$BASE" || continue
    [ -e "$D/.fab-gate-authority" ] && continue
    [ -e "$D/.fab-keep" ] && continue
    socket_retained "$BASE" && continue
    [ -e "$L/$BASE.spec" ] && [ ! -e "$L/$BASE.exit" ] && continue
    ST=$(stat -c '%Y %d:%i' -- "$D" 2>/dev/null || echo "$NOW -"); MT=${ST%% *}
    [ "$MT" -lt "$OUT_CUTOFF" ] && reap_dir out "$D" "${ST#* }"
  done
fi
if [ -d "$H/jobs" ]; then
  for D in "$H/jobs/"*; do
    [ -e "$D" ] || continue
    [ -L "$D" ] && continue
    [ -e "$D/.fab-keep" ] && continue
    BASE=${D##*/}
    [ -e "$R/claims/$BASE" ] && continue
    socket_retained "$BASE" && continue
    [ -e "$L/$BASE.spec" ] && [ ! -e "$L/$BASE.exit" ] && continue
    ST=$(stat -c '%Y %d:%i' -- "$D" 2>/dev/null || echo "$NOW -"); MT=${ST%% *}
    [ "$MT" -lt "$CUTOFF" ] && reap_dir hot "$D" "${ST#* }"
  done
fi
CAP_GB="${5:-0}"; IDLE_S="${6:-900}"; SWEEP_D="${7:-0}"; CHILD_AGE="${8:-0}"; CACHE_CAP_GB="${9:-0}"; FLOOR_MB="${10:-0}"
case "$CAP_GB" in ''|*[!0-9]*) CAP_GB=0;; esac
case "$IDLE_S" in ''|*[!0-9]*) IDLE_S=900;; esac
case "$SWEEP_D" in ''|*[!0-9]*) SWEEP_D=0;; esac
case "$CHILD_AGE" in ''|*[!0-9]*) CHILD_AGE=0;; esac
case "$CACHE_CAP_GB" in ''|*[!0-9]*) CACHE_CAP_GB=0;; esac
case "$FLOOR_MB" in ''|*[!0-9]*) FLOOR_MB=0;; esac
case "$FILL_CAP" in ''|*[!0-9]*) FILL_CAP=0;; esac
T="$H/target"
TAB=$(printf '\t')
CUT=$((NOW - IDLE_S))
# _ct_lease appends only canonical positive integers. In particular, repo.0 and repo.01 are keys, not numbered slots.
slot_repo(){ local N=${1##*/}; case "${N##*.}" in "$N"|''|0*|*[!0-9]*) echo "$N";; *) echo "${N%.*}";; esac; }
att_live(){ local P= M=
  case "$1" in ''|.*|*/*) return 1;; esac
  if [ -e "$R/claims/$1" ] && [ ! -e "$L/$1.exit" ]; then
    read -r P < "$L/$1.pid" 2>/dev/null || return 0
    case "$P" in ''|*[!0-9]*) return 0;; esac
    kill -0 "$P" 2>/dev/null && return 0
    # REMOTE_RUN_SH still collects artifacts after wait. As in REMOTE_ADOPT_SH's _fab_alive,
    # an old monitor pid is not enough: its argv must still name this attempt.
    if [ -r "$L/$1.mpid" ] && read -r M < "$L/$1.mpid"; then
      case "$M" in ''|*[!0-9]*) return 0;; esac
      if [ -r "/proc/$M/cmdline" ] && tr '\0' '\n' < "/proc/$M/cmdline" 2>/dev/null | grep -Fxq -- "$1"; then return 0; fi
    fi
  fi
  [ -e "$L/$1.spec" ] && [ ! -e "$L/$1.exit" ] && [ ! -e "$L/$1.orphaned" ]; }
slot_held(){ local O=; read -r O < "$1" 2>/dev/null; att_live "$O"; }
slot_reap() (
  local N=${1##*/} DIR=${1%/*}/.lease K FD; shift
  [ -d "$DIR" ] && [ ! -L "$DIR" ] || exit 75
  # A pre-upgrade job can still hold repo.1 as slot zero of repo.1, not just as slot 1 of repo.
  # Hold every possible lease through the removal; each exec opens a separate fd until this subshell exits.
  local -a locks=("$DIR/$N.0") readings=()
  [ "$(slot_repo "$N")" = "$N" ] || locks+=("$DIR/$N")
  for K in "${locks[@]}"; do
    [ ! -L "$K" ] || exit 75
    exec {FD}<>"$K" || exit 75
    flock -n "$FD" || exit 75
    slot_held "$K" && exit 75
    readings+=("$K.bytes")
  done
  # No credit for removed bytes on either name. A reading we cannot drop keeps the slot whole.
  rm -f -- "${readings[@]}" || exit 75
  "$@"
)
# A failed fingerprint must also keep its slot out of later fill removals in this pass.
declare -A SWEEP_FAILED=()
# One whole warm slot. 0: reaped; 1: kept (KEPT_WHY says why); 2: the reap failed.
reap_target(){
  local MT=$1 SZ=$2 D=$3 RC=0
  KEPT_WHY=
  [ -z "${SWEEP_FAILED[$D]:-}" ] || return 1
  if [ "$MT" -gt "$CUT" ]; then KEPT_WHY=fresh; return 1; fi
  if [ -e "$D/.fab-keep" ]; then echo "  SKIP $D (.fab-keep protected)"; KEPT_WHY=keep; return 1; fi
  slot_reap "$D" rm -rf --one-file-system -- "$D" || RC=$?
  if [ "$RC" = 75 ]; then echo "  SKIP $D (a job holds its lease)"; KEPT_WHY=leased; return 1; fi
  if [ ! -e "$D" ]; then
    echo "  reaped $D ($((SZ >> 30))G)"; FREED_ALL=$((FREED_ALL + SZ)); return 0
  fi
  echo "  FAILED to reap $D: still present (modeled total unchanged)"
  FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target: failed to reap $D"
  return 2
}
# The cold units of slot $1 as "<last use>\t<bytes>\t<path in the slot>", least recently used first: each Cargo unit
# (<profile>/build/<package>/<16 hex>, or under a <target triple>/) and each <profile>/incremental/<session dir> whose
# newest mtime, and newest atime of a regular file, is older than $2 seconds; at most enough of them to free $3 bytes
# (0: all). One find over the slot, never following a link or leaving its filesystem.
units_of(){
  find "$1" -xdev -mindepth 3 -printf '%y\t%T@\t%A@\t%s\t%P\n' 2>/dev/null | awk -F '\t' -v OFS='\t' -v cut="$((NOW - $2))" -v need="$3" '
    function h16(x) { return x ~ /^[0-9a-f]+$/ && length(x) == 16 }
    { n = split($5, s, "/"); k = ""
      if (n >= 4 && s[2] == "build" && h16(s[4])) k = s[1] "/build/" s[3] "/" s[4]
      else if (n >= 5 && s[3] == "build" && h16(s[5])) k = s[1] "/" s[2] "/build/" s[4] "/" s[5]
      else if (n >= 3 && s[2] == "incremental") k = s[1] "/incremental/" s[3]
      else if (n >= 4 && s[3] == "incremental") k = s[1] "/" s[2] "/incremental/" s[4]
      if (k == "") next
      t = $2 + 0; if ($1 == "f" && $3 + 0 > t) t = $3 + 0
      if (!(k in M) || t > M[k]) M[k] = t
      if ($1 != "d") B[k] += $4 }
    END { for (k in M) if (M[k] < cut) printf "%d\t%d\t%s\n", M[k], B[k], k }' | sort -t "$TAB" -k1,1n |
    awk -F '\t' -v need="$3" '{ print; got += $2; if (need > 0 && got >= need) exit }'
}
# Inside slot_reap: remove the units listed in $2 from slot $1, each fingerprint first; print "<units> <bytes>" gone.
apply_units(){
  local S=$1 P=$2 MT SZ U FP N=0 B=0 RC=0
  while IFS="$TAB" read -r MT SZ U; do
    case "$U" in ''|/*|*..*) continue;; esac
    [ -d "$S/$U" ] && [ ! -L "$S/$U" ] || continue
    FP="$S/$U/fingerprint"
    if [ -e "$FP" ] || [ -L "$FP" ]; then
      if ! rm -rf --one-file-system -- "$FP" || [ -e "$FP" ] || [ -L "$FP" ]; then
        echo "target: failed to remove $FP; output kept" >&2
        RC=1; continue
      fi
    fi
    rm -rf --one-file-system -- "$S/$U" 2>/dev/null
    [ -e "$S/$U" ] || { N=$((N + 1)); B=$((B + SZ)); }
  done < "$P"
  echo "$N $B"
  return "$RC"
}
# Sweep slot $1's units colder than $2 seconds, enough to free $3 bytes (0: all), holding its lease. Sets SN and SB to
# the units and bytes gone; 1 when the slot is kept (SW_WHY says why).
sweep_slot(){
  local D=$1 PLAN OUT RC=0
  SN=0; SB=0; SW_WHY=
  [ -z "${SWEEP_FAILED[$D]:-}" ] || return 1
  [ -d "$D" ] && [ ! -L "$D" ] || return 1
  if [ -n "$(find "$D" -xdev -name .fab-keep -print -quit 2>/dev/null)" ]; then SW_WHY=".fab-keep protected"; return 1; fi
  PLAN=$(mktemp) || return 1
  units_of "$D" "$2" "$3" > "$PLAN"
  if [ -s "$PLAN" ]; then
    OUT=$(slot_reap "$D" apply_units "$D" "$PLAN") || RC=$?
    if [ "$RC" = 75 ]; then SW_WHY="a job holds its lease"; rm -f -- "$PLAN"; return 1; fi
    if [ "$RC" != 0 ]; then
      SWEEP_FAILED[$D]=1
      FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target: failed to remove a fingerprint in $D"
    fi
    read -r SN SB <<< "${OUT##*$'\n'}"
    case "$SN:$SB" in *[!0-9:]*|:*|*:) SN=0; SB=0;; esac
    FREED_ALL=$((FREED_ALL + SB))
  fi
  rm -f -- "$PLAN"
}
# Every warm slot as "<newest stamp>\t<bytes>\t<slot>" in $ROWS, and in $ROWS.order least recently used first but never a
# repo's slot ahead of a higher one (each slot sorts at the newest stamp of itself and every higher slot of its repo).
TOTAL=0; ROWS=
slot_rows(){
  local D MT SZ N S
  ROWS=$(mktemp) || return 1
  for D in "$T"/*; do
    [ -d "$D" ] && [ ! -L "$D" ] || continue
    MT=$(find "$D" -xdev -printf '%T@\n' 2>/dev/null | sort -n | tail -n 1); MT=${MT%.*}; MT=${MT:-0}
    SZ=$(du -sbx -- "$D" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}
    TOTAL=$((TOTAL + SZ))
    printf '%s\t%s\t%s\n' "$MT" "$SZ" "$D" >> "$ROWS"
  done
  while IFS="$TAB" read -r MT SZ D; do
    N=${D##*/}; S=0; [ "$(slot_repo "$N")" = "$N" ] || S=${N##*.}
    printf '%s\t%s\t%s\t%s\t%s\n' "$(slot_repo "$N")" "$S" "$MT" "$SZ" "$D"
  done < "$ROWS" | sort -t "$TAB" -k1,1 -k2,2nr |
    awk -F '\t' -v OFS='\t' '$1 != k {k = $1; m = 0} $3 > m {m = $3} {print m, $2, $3, $4, $5}' |
    sort -t "$TAB" -k1,1n -k2,2nr | cut -f3- > "$ROWS.order"
}
if [ -d "$T" ] && { [ "$CAP_GB" -gt 0 ] || [ "$FILL_CAP" -gt 0 ]; }; then
  # Trim rooms (<target>/.trim/<slot>) hold only dead output once no job holds the slot: emptied under its lease; what a
  # lease keeps there counts toward the cap.
  for Q in "$T"/.trim/*; do
    [ -d "$Q" ] && [ ! -L "$Q" ] || continue
    [ -n "$(ls -A -- "$Q" 2>/dev/null)" ] || continue
    SZ=$(du -sbx -- "$Q" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}; RC=0
    slot_reap "$T/${Q##*/}" find "$Q" -mindepth 1 -maxdepth 1 -exec rm -rf --one-file-system -- {} + || RC=$?
    LEFT=$(du -sbx -- "$Q" 2>/dev/null | awk '{print $1}'); LEFT=${LEFT:-0}
    if [ "$RC" = 75 ]; then echo "  SKIP trim room $Q (a job holds its slot's lease)"; TOTAL=$((TOTAL + SZ))
    elif [ -z "$(ls -A -- "$Q" 2>/dev/null)" ]; then echo "  reaped trim room $Q ($((SZ >> 30))G)"; FREED_ALL=$((FREED_ALL + SZ))
    else
      TOTAL=$((TOTAL + LEFT)); [ "$SZ" -gt "$LEFT" ] && FREED_ALL=$((FREED_ALL + SZ - LEFT))
      echo "  FAILED to empty trim room $Q: $((LEFT >> 30))G left"
      FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target: failed to empty trim room $Q"
    fi
  done
  slot_rows || { echo "gc: 1 reap(s) FAILED: target: no temp file"; exit 1; }
fi
if [ -n "$ROWS" ] && [ "$CAP_GB" -gt 0 ]; then
  CAP=$((CAP_GB * 1073741824)); LIVE_B=0
  # Track which slots contributed: a lease may end before the unit sweep.
  declare -A LIVE_SLOTS=()
  if [ "$TOTAL" -gt "$CAP" ]; then
    echo "target-cap: $((TOTAL >> 30))G > ${CAP_GB}G: LRU-reaping idle targets"
    while IFS="$TAB" read -r MT SZ D; do
      [ "$TOTAL" -le "$CAP" ] && break
      if reap_target "$MT" "$SZ" "$D"; then TOTAL=$((TOTAL - SZ))
      else case "$KEPT_WHY" in fresh|leased) LIVE_SLOTS[$D]=1; LIVE_B=$((LIVE_B + SZ));; esac; fi
    done < "$ROWS.order"
    if [ "$TOTAL" -gt "$CAP" ] && [ "$SWEEP_D" -gt 0 ]; then
      while IFS="$TAB" read -r MT SZ D; do
        [ "$TOTAL" -le "$CAP" ] && break
        [ -d "$D" ] || continue
        if ! sweep_slot "$D" "$((SWEEP_D * 86400))" "$((TOTAL - CAP))"; then
          [ -z "$SW_WHY" ] || echo "target-cap: sweep left $D ($SW_WHY)"
          continue
        fi
        [ "$SN" -gt 0 ] || continue
        echo "target-cap: swept $SN build output unit(s) older than ${SWEEP_D}d from $D ($((SB >> 30))G)"
        TOTAL=$((TOTAL - SB))
        if [ -n "${LIVE_SLOTS[$D]:-}" ]; then LIVE_B=$((LIVE_B - (SB < SZ ? SB : SZ))); fi
      done < "$ROWS.order"
    fi
    if [ "$TOTAL" -le "$CAP" ]; then echo "target-cap: now $((TOTAL >> 30))G within ${CAP_GB}G"
    elif [ $((TOTAL - LIVE_B)) -le "$CAP" ]; then
      echo "target-cap: now $((TOTAL >> 30))G STILL OVER ${CAP_GB}G: live jobs hold $((LIVE_B >> 30))G (leased or used within node.gc_idle_s), without them within"
    else echo "target-cap: now $((TOTAL >> 30))G STILL OVER ${CAP_GB}G"; fi
  else
    echo "target-cap: $((TOTAL >> 30))G within ${CAP_GB}G"
  fi
fi
DKEEP="${14:-172800}"; DKEEP_MAX="${15:-604800}"
case "$DKEEP" in ''|*[!0-9]*) DKEEP=172800;; esac
case "$DKEEP_MAX" in ''|*[!0-9]*) DKEEP_MAX=604800;; esac
dk(){ timeout 60 docker "$@" 2>&1; }
# One label of an object, read by a program over its own label map: "=<value>", or nothing when it has none.
dk_label(){ local F=.Labels; [ "$1" != container ] || F=.Config.Labels
  dk "$1" inspect -f "{{range \$k, \$v := $F}}{{if eq \$k \"$3\"}}={{json \$v}}{{end}}{{end}}" "$2"; }
dk_unquote(){ local V=${1#=}; V=${V#\"}; echo "${V%\"}"; }
# Like docker_gc::Loops::mounted, check the loop and its partitions by device number:
# a mount source need not be /dev/loopN, and a device-mapper holder is not a mount.
dk_loop_idle(){
  local TOP=$1 PART NUM HOLDER
  for PART in "$TOP" "$TOP/${TOP##*/}"p[0-9]*; do
    [ -d "$PART" ] || continue
    [ -r "$PART/holders" ] || return 1
    for HOLDER in "$PART/holders/"*; do [ ! -e "$HOLDER" ] && [ ! -L "$HOLDER" ] || return 1; done
    read -r NUM < "$PART/dev" && [[ "$NUM" =~ ^[0-9]+:[0-9]+$ ]] || return 1
    awk -v dev="$NUM" '$3 == dev { busy=1 } END { if (!NR || busy) exit 1 }' /proc/self/mountinfo || return 1
  done
  return 0
}
dk_judge(){
  local KIND=$1 ID=$2 ATT ROOT BORN END M K UNTIL=0 NOTE="" HELD OUT MP="" F B DEV SHORT=${2:0:12}
  ATT=$(dk_label "$KIND" "$ID" fab.attempt) && ROOT=$(dk_label "$KIND" "$ID" fab.root) && K=$(dk_label "$KIND" "$ID" fab.keep-until) ||
    { echo "class docker: left $KIND $SHORT (its labels are unread)"; return 0; }
  ATT=$(dk_unquote "$ATT"); ROOT=$(dk_unquote "$ROOT")
  case "$ATT" in ''|*[!A-Za-z0-9_-]*) return 0;; esac
  [ -n "$ROOT" ] && [ "$(realpath -e -- "$ROOT" 2>/dev/null)" = "$DROOT" ] || return 0
  att_live "$ATT" && return 0
  socket_retained "$ATT" && return 0
  if [ "$KIND" = volume ]; then BORN=$(dk volume inspect -f '{{.CreatedAt}}' "$ID"); else BORN=$(dk "$KIND" inspect -f '{{json .Created}}' "$ID"); fi || BORN=
  # GNU date treats an empty string as midnight, not an unreadable timestamp.
  BORN=$(dk_unquote "$BORN")
  [[ "$BORN" == [0-9][0-9][0-9][0-9]-* ]] && BORN=$(date -d "$BORN" +%s 2>/dev/null) || BORN=
  case "$BORN" in ''|*[!0-9]*) echo "class docker: left $KIND $SHORT ($ATT: creation time unread)"; return 0;; esac
  END=$BORN
  for F in "$L/$ATT.exit" "$L/$ATT.kill-intent"; do
    M=$(stat -c %Y -- "$F" 2>/dev/null) || continue
    [ "$M" -le "$END" ] || END=$M
  done
  [ $((NOW - END)) -ge "$DGRACE" ] || return 0
  if [ -n "$K" ]; then
    K=$(dk_unquote "$K")
    if [ -z "$K" ]; then UNTIL=$((BORN + DKEEP))
    elif [[ "$K" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?(Z|[+-][0-9]{2}:[0-9]{2})$ ]]; then
      UNTIL=$(date -d "$K" +%s 2>/dev/null) || UNTIL=0
    fi
    [ "$UNTIL" -le $((BORN + DKEEP_MAX)) ] || UNTIL=$((BORN + DKEEP_MAX))
    if [ "$UNTIL" -gt "$NOW" ]; then
      echo "class docker: kept $KIND $SHORT ($ATT: fab.keep-until holds it $((UNTIL - NOW))s more)"; return 0
    fi
    NOTE="; its fab.keep-until passed or reads wrong"
  fi
  if [ "$KIND" != container ]; then
    HELD=$(dk ps -aq --filter "$KIND=$ID") || { echo "class docker: left $KIND $SHORT ($ATT: holders unread)"; return 0; }
    [ -z "$HELD" ] || { echo "class docker: left $KIND $SHORT ($ATT: held by container ${HELD:0:12})"; return 0; }
  fi
  [ "$KIND" != volume ] || MP=$(dk volume inspect -f '{{.Mountpoint}}' "$ID") || MP=
  # Never cascade to anonymous volumes with -v: only the volume pass judges their own labels.
  case "$KIND" in container) OUT=$(dk rm -f "$ID");; *) OUT=$(dk "$KIND" rm "$ID");; esac || {
    case "$OUT" in
      *"volume is in use"*|*"has active endpoints"*) echo "class docker: left $KIND $SHORT ($ATT: in use at removal)"; return 0;;
      *"No such"*|*"not found"*) return 0;;
    esac
    OUT=${OUT%%$'\n'*}; echo "class docker: FAILED to remove $KIND $SHORT ($ATT: ${OUT:0:200})"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="docker: failed to remove $KIND $SHORT"
    return 0
  }
  echo "class docker: removed $KIND $SHORT ($ATT over $((NOW - END))s$NOTE)"; DN=$((DN + 1))
  # A loop device on an image file in the volume outlives it, and its unlinked file keeps its blocks. Only a loop whose
  # backing file this removal deleted, and that nothing mounts, is detached.
  case "$MP" in /*/*) ;; *) return 0;; esac
  for F in "${FAB_GC_SYSFS:-/sys}"/block/loop*/loop/backing_file; do
    [ -r "$F" ] && read -r B < "$F" 2>/dev/null || continue
    case "$B" in "$MP/"*" (deleted)") ;; *) continue;; esac
    DEV=${F%/loop/backing_file}; DEV=/dev/${DEV##*/}
    if ! dk_loop_idle "${F%/loop/backing_file}" || [ "$(cat "$F" 2>/dev/null)" != "$B" ]; then
      echo "class docker: left $DEV (held, mounted or no longer confirmed idle; volume $SHORT)"
    elif sudo -n losetup -d "$DEV" 2>/dev/null; then echo "class docker: detached $DEV (its file went with volume $SHORT)"
    else echo "class docker: left $DEV (sudo -n losetup -d refused; its file went with volume $SHORT)"; fi
  done
}
docker_gc(){
  local KIND IDS ID DROOT DN=0
  command -v docker >/dev/null 2>&1 || return 0
  DROOT=$(realpath -e -- "$R" 2>/dev/null) || return 0
  for KIND in container network volume; do
    case "$KIND" in
      container) IDS=$(dk ps -aq --no-trunc --filter label=fab.attempt);;
      network) IDS=$(dk network ls -q --no-trunc --filter label=fab.attempt);;
      volume) IDS=$(dk volume ls -q --filter label=fab.attempt);;
    esac || { IDS=${IDS%%$'\n'*}; echo "class docker: UNKNOWN $KIND list unreadable (${IDS:0:200}); no later kind judged"; return 0; }
    for ID in $IDS; do dk_judge "$KIND" "$ID"; done
  done
  [ "$DN" = 0 ] || echo "class docker: $DN object(s) of finished jobs removed"
}
[ "$DGC" != 1 ] || docker_gc
if [ "$CACHE_CAP_GB" -gt 0 ] && [ -d "$H/cache" ] && [ ! -L "$H/cache" ]; then
  C="$H/cache"; CCAP=$((CACHE_CAP_GB * 1073741824)); ENT=$(mktemp) && CROWS=$(mktemp) || { echo "gc: 1 reap(s) FAILED: cache-cap: no temp file"; exit 1; }
  LIVE_SINCE=$NOW
  for A in "$R"/claims/* "$L"/*.spec; do
    [ -e "$A" ] || continue
    K=${A##*/}; K=${K%.spec}
    att_live "$K" || continue
    S=$A; [ -e "$L/$K.pid" ] && S="$L/$K.pid"
    ST=$(stat -c %Y -- "$S" 2>/dev/null) || continue
    [ "$ST" -lt "$LIVE_SINCE" ] && LIVE_SINCE=$ST
  done
  for RD in "$C"/* "$C"/.[!.]*; do
    [ -d "$RD" ] && [ ! -L "$RD" ] || continue
    RK=0; [ -e "$RD/.fab-keep" ] || [ -L "$RD/.fab-keep" ] && RK=1
    for NM in "$RD"/* "$RD"/.[!.]*; do
      [ -e "$NM" ] || [ -L "$NM" ] || continue
      case "${NM##*/}" in .fab-keep|*.lock) continue;; esac
      [ -L "$NM" ] && continue
      if [ ! -d "$NM" ] || { [ -f "$NM/README" ] && [ -d "$NM/00" ]; }; then printf '%s\t%s\n' "$RK" "${NM#"$C"/}" >> "$ENT"; continue; fi
      NK=$RK; [ -e "$NM/.fab-keep" ] || [ -L "$NM/.fab-keep" ] && NK=1
      for CH in "$NM"/* "$NM"/.[!.]*; do
        [ -e "$CH" ] || [ -L "$CH" ] || continue
        case "${CH##*/}" in .fab-keep|*.lock) continue;; esac
        [ -L "$CH" ] && continue
        printf '%s\t%s\n' "$NK" "${CH#"$C"/}" >> "$ENT"
      done
    done
  done
  # One walk of the cache: each path's bytes and stamps folded into the entry that holds it.
  find "$C" -xdev -mindepth 2 -printf '%y\t%T@\t%A@\t%s\t%P\n' 2>/dev/null | awk -F '\t' -v OFS='\t' -v ent="$ENT" '
    BEGIN { while ((getline l < ent) > 0) { split(l, e, "\t"); K[e[2]] = e[1] } }
    { n = split($5, s, "/"); k = ""
      if (n >= 3 && (s[1] "/" s[2] "/" s[3]) in K) k = s[1] "/" s[2] "/" s[3]
      else if ((s[1] "/" s[2]) in K) k = s[1] "/" s[2]
      if (k == "") next
      t = $2 + 0; if ($1 == "f" && $3 + 0 > t) t = $3 + 0
      if (!(k in M) || t > M[k]) M[k] = t
      if ($1 != "d") B[k] += $4
      if (s[n] == ".fab-keep") KP[k] = 1 }
    END { for (k in K) if (k in M) printf "%d\t%d\t%d\t%s\n", M[k], B[k] + 0, (K[k] || (k in KP)), k }' | sort -t "$TAB" -k1,1n -k4,4 > "$CROWS"
  CTOT=$(awk -F '\t' '{t += $2} END {printf "%d", t}' "$CROWS")
  if [ "$CTOT" -le "$CCAP" ]; then echo "cache-cap: $((CTOT >> 30))G within ${CACHE_CAP_GB}G"
  else
    echo "cache-cap: $((CTOT >> 30))G > ${CACHE_CAP_GB}G: LRU-evicting idle cache entries"
    KN_KEEP=0; KB_KEEP=0; KN_LIVE=0; KB_LIVE=0; KN_IDLE=0; KB_IDLE=0; KN_LOCK=0; KB_LOCK=0
    while IFS="$TAB" read -r LU SZ KP E; do
      [ "$CTOT" -le "$CCAP" ] && break
      P="$C/$E"
      if [ "$KP" = 1 ]; then KN_KEEP=$((KN_KEEP + 1)); KB_KEEP=$((KB_KEEP + SZ)); continue; fi
      if [ "$LU" -ge $((LIVE_SINCE - 3600)) ] && [ "$LIVE_SINCE" -lt "$NOW" ]; then KN_LIVE=$((KN_LIVE + 1)); KB_LIVE=$((KB_LIVE + SZ)); continue; fi
      if [ "$LU" -gt "$CUT" ]; then KN_IDLE=$((KN_IDLE + 1)); KB_IDLE=$((KB_IDLE + SZ)); continue; fi
      LK="$P.lock"; RC=0
      if [ -f "$LK" ] && [ ! -L "$LK" ]; then
        ( exec 6<"$LK" || exit 1; flock -n 6 || exit 75; rm -rf --one-file-system -- "$P" ) || RC=$?
      else rm -rf --one-file-system -- "$P" || RC=$?; fi
      if [ "$RC" = 75 ]; then KN_LOCK=$((KN_LOCK + 1)); KB_LOCK=$((KB_LOCK + SZ))
      elif [ ! -e "$P" ] && [ ! -L "$P" ]; then CTOT=$((CTOT - SZ)); FREED_ALL=$((FREED_ALL + SZ)); echo "  evicted $P ($((SZ >> 20))M)"
      else echo "  FAILED to evict $P: still present (modeled total unchanged)"; FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cache-cap: failed to evict $P"; fi
    done < "$CROWS"
    [ "$KN_KEEP" = 0 ] || echo "  kept $KN_KEEP entr(ies) ($((KB_KEEP >> 30))G): .fab-keep protected"
    [ "$KN_LIVE" = 0 ] || echo "  kept $KN_LIVE entr(ies) ($((KB_LIVE >> 30))G): a live job may use it"
    [ "$KN_IDLE" = 0 ] || echo "  kept $KN_IDLE entr(ies) ($((KB_IDLE >> 30))G): used within ${IDLE_S}s"
    [ "$KN_LOCK" = 0 ] || echo "  kept $KN_LOCK entr(ies) ($((KB_LOCK >> 30))G): its lock is held"
    echo "cache-cap: now $((CTOT >> 30))G $([ "$CTOT" -le "$CCAP" ] && echo within || echo 'STILL OVER') ${CACHE_CAP_GB}G"
  fi
  rm -f -- "$ENT" "$CROWS"
fi
BL="$R/hot/blobs"
if [ -d "$BL" ] && [ ! -L "$BL" ]; then
  BCUT=$CUTOFF; [ "$CUT" -ge "$BCUT" ] || BCUT=$CUT
  BOUT=$(LC_ALL=C find "$BL" -xdev -mindepth 2 -maxdepth 2 -type f -regextype posix-extended \
    -regex '.*/[0-9a-f]{2}/[0-9a-f]{64}(\.x)?' ! -newermt "@$BCUT" -delete -printf '%n %s\n' 2>&1)
  BRC=$?
  read -r BN BB BERR <<< "$(printf '%s\n' "$BOUT" | awk '$1 ~ /^[0-9]+$/ && $2 ~ /^[0-9]+$/ && NF == 2 { n++; if ($1 == 1) b += $2; next }
    NF { e++ } END { printf "%d %d %d\n", n, b, e }')"
  if [ "$BN" -gt 0 ]; then
    FREED_ALL=$((FREED_ALL + BB))
    echo "class blobs: freed $BB bytes in $BN tree(s)"
  fi
  if [ "$BRC" != 0 ] || [ "$BERR" -gt 0 ]; then
    BOUT=$(printf '%s\n' "$BOUT" | awk 'NF != 2 || $1 !~ /^[0-9]+$/ { print; exit }')
    echo "class blobs: FAILED (find exit $BRC: ${BOUT:0:200})"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="blobs: ${BOUT:0:200}"
  fi
fi
WAITER_MB=${11:-0}
case "$WAITER_MB" in ''|*[!0-9]*) WAITER_MB=0;; esac
fill_now(){ df -Pk -- "$H" 2>/dev/null | awk -v fill="$FILL_CAP" -v floor_mb="$FLOOR_MB" -v waiter="$WAITER_MB" -v cap="$CAP_GB" '
  NR==2 && $3 ~ /^[0-9]+$/ && $4 ~ /^-?[0-9]+$/ && (t = $3 + $4) > 0 {
    p = $3 * 100 / t; e = fill
    if (floor_mb > 0) { e = int((t - floor_mb * 1024) * 100 / t); if (e < 1) e = 1; if (e > fill) e = fill }
    gap = waiter * 1024 - $4
    if (waiter == 0 || waiter * 1024 > t || gap < 0 || (cap > 0 && gap > cap * 524288)) gap = 0
    printf "%d %d %.0f\n", (p == int(p) ? p : int(p) + 1), e, gap; found = 1 }
  END { if (!found) print -1, fill, 0 }'; }
pressure(){ [ "$P" -ge "$EFF" ] || [ "$GAP_KIB" -gt 0 ]; }
CM_PCT="${16:-0}"; CM_COLD="${17:-}"; CM_SUB="${18:-}"; CM_NODE="${19:-}"; CM_KEEP_PM="${20:-100}"; CM_MAX_GB="${21:-0}"; CM_MAX_N="${22:-0}"
CM_DOC="${23:-}"
for CM_V in CM_PCT CM_KEEP_PM CM_MAX_GB CM_MAX_N; do case "${!CM_V}" in ''|*[!0-9]*) printf -v "$CM_V" 0;; esac; done
MD="$R/hot/mirrors"
if [ -n "$CM_DOC" ] && [ "$(cat -- "$R/state/disk.json" 2>/dev/null)" != "$CM_DOC" ]; then
  if ! { mkdir -p -- "$R/state" && printf '%s\n' "$CM_DOC" > "$R/state/disk.json.$$" && mv -f -- "$R/state/disk.json.$$" "$R/state/disk.json"; }; then
    rm -f -- "$R/state/disk.json.$$"; echo "cold: could not keep the disk policy at $R/state/disk.json"
  fi
fi
cm_pct(){ df -Pk -- "$1" 2>/dev/null | awk 'NR==2 && $3 ~ /^[0-9]+$/ && $4 ~ /^[0-9]+$/ && ($3 + $4) > 0 { p = $3 * 100 / ($3 + $4); printf "%d\n", (p == int(p) ? p : int(p) + 1); f = 1 } END { if (!f) print -1 }'; }
# One pass over the worktrees: the newest alternates naming each mirror, and the mirrors a live attempt's worktree names.
declare -A CM_ALT=() CM_LIVE=()
cm_scan(){ local CM_A CM_J CM_K CM_T CM_LINE
  CM_ALT=(); CM_LIVE=()
  for CM_A in "$R"/hot/jobs/*/wt/.git/objects/info/alternates; do
    [ -f "$CM_A" ] || continue
    CM_J=${CM_A#"$R/hot/jobs/"}; CM_J=${CM_J%%/*}
    CM_T=$(stat -c %Y -- "$CM_A" 2>/dev/null) || CM_T=$NOW
    while IFS= read -r CM_LINE; do
      case "$CM_LINE" in */mirrors/*.git/objects) ;; *) continue;; esac
      CM_K=${CM_LINE%.git/objects}; CM_K=${CM_K##*/}
      [ "${CM_ALT[$CM_K]:-0}" -ge "$CM_T" ] || CM_ALT[$CM_K]=$CM_T
      att_live "$CM_J" && CM_LIVE[$CM_K]=1
    done < "$CM_A"
  done; }
if [ -d "$MD" ] && [ ! -L "$MD" ]; then
  for CM_M in "$MD"/*.git; do
    [ -L "$CM_M" ] && [ ! -d "$CM_M" ] || continue
    CM_K=${CM_M##*/}; CM_K=${CM_K%.git}; CM_T=$(readlink -- "$CM_M")
    if ( exec 8>>"$CM_M.lock" && flock -n 8 && [ -L "$CM_M" ] && [ ! -d "$CM_M" ] && rm -f -- "$CM_M" ); then
      echo "cold: dropped mirror link $CM_K: its cold copy $CM_T is gone; the next push fetches it into the hot store"
    else echo "cold: left mirror link $CM_K to the missing $CM_T: its lock is held"; fi
  done
  cm_scan
  for CM_M in "$MD"/*.git.cold-aside.*; do
    [ -d "$CM_M" ] && [ ! -L "$CM_M" ] || continue
    # A stop between the two hot renames leaves the original here and no replacement. Recover under the push lock.
    CM_ID=${CM_M##*.}; CM_HOT=${CM_M%.cold-aside.*}; CM_K=${CM_HOT##*/}; CM_K=${CM_K%.git}
    case "$CM_ID" in ''|*[!0-9]*) continue;; esac
    case "$CM_K" in ''|.*|*[!A-Za-z0-9._-]*) continue;; esac
    [ "$CM_M" = "$MD/$CM_K.git.cold-aside.$CM_ID" ] || continue
    CM_RC=0
    (
      exec 8>>"$CM_HOT.lock" || exit 1
      flock -n 8 || exit 75
      if [ ! -e "$CM_HOT" ] && [ ! -L "$CM_HOT" ]; then
        mv -T -- "$CM_M" "$CM_HOT" || exit 1
        echo "cold: restored mirror $CM_K after an interrupted swap"
      elif [ -f "$CM_HOT/HEAD" ] && [ -z "${CM_LIVE[$CM_K]:-}" ]; then
        rm -rf -- "$CM_M" || exit 1
        echo "cold: removed the old hot copy of mirror $CM_K"
      fi
    ) || CM_RC=$?
    if [ "$CM_RC" = 75 ]; then echo "cold: kept mirror $CM_K aside: a push holds it"
    elif [ "$CM_RC" != 0 ]; then
      FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cold: cannot recover mirror $CM_K"
    fi
  done
fi
# A partial listing or two failed hash runs must not compare equal. Keep only a digest of the sorted file hashes.
cm_print(){ ( set -o pipefail; find "$1" -printf '%P %s %T@\0' | sort -z | cksum ) 2>/dev/null; }
cm_sums(){ ( set -o pipefail; cd -- "$1" && find . -type f -print0 | sort -z | xargs -0 -r sha256sum | sha256sum ) 2>/dev/null; }
# Move one idle mirror $1 of $2 bytes into $DROOT. 0: moved.
cm_move(){
  local CM_K=$1 CM_SZ=$2 CM_M="$MD/$1.git" CM_MR CM_D CM_PART CM_FP CM_AS CM_LNK CM_FD
  CM_MR=$(realpath -e -- "$CM_M") || { echo "cold: left mirror $CM_K: it does not resolve"; return 1; }
  CM_D="$DROOT$CM_MR"; CM_PART="$CM_D.fab-disk-partial"
  if ! mkdir -p -- "${CM_D%/*}"; then echo "cold: left mirror $CM_K: cannot make ${CM_D%/*}"; FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cold: cannot make ${CM_D%/*}"; return 1; fi
  local CM_SRC CM_DST CM_AFTER
  if ! rm -rf -- "$CM_PART" || ! CM_FP=$(cm_print "$CM_M") || [ -z "$CM_FP" ] ||
     ! cp -a -- "$CM_M" "$CM_PART" || ! CM_SRC=$(cm_sums "$CM_M") || ! CM_DST=$(cm_sums "$CM_PART") ||
     [ -z "$CM_SRC" ] || [ "$CM_SRC" != "$CM_DST" ]; then
    rm -rf -- "$CM_PART"; echo "cold: left mirror $CM_K: the copy to $CM_PART failed or does not read back the same"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cold: the copy of mirror $CM_K failed"; return 1
  fi
  exec {CM_FD}>>"$CM_M.lock" || { rm -rf -- "$CM_PART"; echo "cold: left mirror $CM_K: its lock does not open"; return 1; }
  if ! flock -n "$CM_FD"; then exec {CM_FD}>&-; rm -rf -- "$CM_PART"; echo "cold: kept mirror $CM_K: a push holds it"; return 1; fi
  cm_scan
  if ! CM_AFTER=$(cm_print "$CM_M"); then
    exec {CM_FD}>&-; rm -rf -- "$CM_PART"; echo "cold: kept mirror $CM_K: source recheck failed"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cold: cannot recheck mirror $CM_K"; return 1
  fi
  if [ "$CM_AFTER" != "$CM_FP" ] || [ -n "${CM_LIVE[$CM_K]:-}" ]; then
    exec {CM_FD}>&-; rm -rf -- "$CM_PART"; echo "cold: kept mirror $CM_K: written or taken by a job during the copy; the copy was dropped"; return 1
  fi
  CM_AS="$CM_M.cold-aside.$$"; CM_LNK="$CM_M.cold-link.$$"
  # Only retire a stale cold cache after the new copy and the locked source both passed verification.
  if ! { rm -rf -- "$CM_D" && mv -T -- "$CM_PART" "$CM_D" && ln -s -- "$CM_D" "$CM_LNK" && mv -T -- "$CM_M" "$CM_AS" && mv -T -- "$CM_LNK" "$CM_M"; }; then
    { [ -e "$CM_M" ] || [ -L "$CM_M" ]; } || mv -T -- "$CM_AS" "$CM_M" 2>/dev/null
    rm -f -- "$CM_LNK"; exec {CM_FD}>&-
    echo "cold: left mirror $CM_K: the swap to its cold copy failed"; FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cold: the swap of mirror $CM_K failed"; return 1
  fi
  exec {CM_FD}>&-
  printf '{"source":"%s","dest":"%s","bytes":%s,"rollback":"rm %s (the next push fetches it into the hot store)","time":%s}\n' "$CM_M" "$CM_D" "$CM_SZ" "$CM_M" "$NOW" >> "$DROOT/MANIFEST.jsonl"
  cm_scan
  if [ -n "${CM_LIVE[$CM_K]:-}" ]; then echo "cold: mirror $CM_K's old hot copy stays at $CM_AS until no live job reads it"
  else rm -rf -- "$CM_AS"; fi
  echo "cold: moved mirror $CM_K ($CM_SZ bytes) to $CM_D"
}
if [ "$CM_PCT" -gt 0 ] && [ -d "$MD" ] && [ ! -L "$MD" ]; then
  CM_P=$(cm_pct "$H"); CM_WHY=; CM_CR=; CM_MOVED=0; CM_MOVED_B=0
  case "$CM_COLD" in "~/"*) CM_COLD="$HOME/${CM_COLD#"~/"}";; esac
  if [ "$CM_P" -lt 0 ]; then echo "cold: UNKNOWN, df of $H unreadable; no mirror moved"
  elif [ "$CM_P" -lt "$CM_PCT" ]; then echo "cold: hot storage $CM_P% under $CM_PCT%; no mirror moved"
  else
    case "$CM_COLD" in
      '') CM_WHY="no cold tier declared for this node ([node.disk.cold] path)";;
      /*) ;;
      *) CM_WHY="the cold tier $CM_COLD is no absolute path";;
    esac
    case "$CM_SUB/$CM_NODE" in */|/*|*..*|*/*/*|*[!A-Za-z0-9._/-]*) [ -n "$CM_WHY" ] || CM_WHY="disk.cold_subdir '$CM_SUB' or node '$CM_NODE' is no plain name";; esac
    if [ -z "$CM_WHY" ]; then
      if [ -L "$CM_COLD" ] || [ ! -d "$CM_COLD" ] || ! CM_CR=$(realpath -e -- "$CM_COLD" 2>/dev/null); then
        CM_WHY="the cold tier $CM_COLD is not a directory (not mounted?)"
      else
        CM_CST=$(stat -c '%d %m' -- "$CM_CR" 2>/dev/null)
        if [ "${CM_CST#* }" != "$CM_CR" ]; then CM_WHY="the cold tier $CM_COLD is not a mount point (it sits on ${CM_CST#* }); nothing is written under an unmounted directory"
        elif [ "${CM_CST%% *}" = "$(stat -c %d -- "$H/" 2>/dev/null)" ]; then CM_WHY="the cold tier $CM_COLD is on the hot store's filesystem, so a move frees nothing"; fi
      fi
    fi
    if [ -n "$CM_WHY" ]; then echo "cold: no mirror moved: $CM_WHY"
    else
      DROOT="$CM_CR/$CM_SUB/$CM_NODE"
      CM_ROWS=$(mktemp) || { echo "gc: 1 reap(s) FAILED: cold: no temp file"; exit 1; }
      for CM_M in "$MD"/*.git; do
        [ -d "$CM_M" ] && [ ! -L "$CM_M" ] || continue
        CM_K=${CM_M##*/}; CM_K=${CM_K%.git}
        case "$CM_K" in ''|.*|*[!A-Za-z0-9._-]*) continue;; esac
        CM_LU=$(find "$CM_M" -xdev -printf '%T@\n' 2>/dev/null | sort -rn | head -n 1); CM_LU=${CM_LU%.*}; CM_LU=${CM_LU:-$NOW}
        [ "${CM_ALT[$CM_K]:-0}" -le "$CM_LU" ] || CM_LU=${CM_ALT[$CM_K]}
        printf '%s\t%s\n' "$CM_LU" "$CM_K" >> "$CM_ROWS"
      done
      while IFS="$TAB" read -r CM_LU CM_K; do
        [ "$CM_P" -ge "$CM_PCT" ] || break
        if [ "$CM_MAX_N" -gt 0 ] && [ "$CM_MOVED" -ge "$CM_MAX_N" ]; then echo "cold: this pass's move budget is spent (disk.max_moves_per_run $CM_MAX_N)"; break; fi
        if [ -n "${CM_LIVE[$CM_K]:-}" ]; then echo "cold: kept mirror $CM_K: a live job reads it"; continue; fi
        if [ "$CM_LU" -gt "$CUT" ]; then echo "cold: kept mirror $CM_K: used within ${IDLE_S}s"; continue; fi
        CM_SZ=$(du -sb -- "$MD/$CM_K.git" 2>/dev/null | awk '{print $1}'); CM_SZ=${CM_SZ:-0}
        if [ "$CM_MAX_GB" -gt 0 ] && [ $((CM_MOVED_B + CM_SZ)) -gt $((CM_MAX_GB * 1073741824)) ]; then
          echo "cold: kept mirror $CM_K: this pass's move budget is spent (disk.max_move_gb_per_run $CM_MAX_GB)"; continue
        fi
        read -r CM_CSZ CM_CFREE <<< "$(df -Pk -- "$CM_CR" 2>/dev/null | awk 'NR==2 {print $2, $4}')"
        case "$CM_CSZ$CM_CFREE" in ''|*[!0-9]*) echo "cold: no mirror moved: df of the cold tier $CM_CR unreadable"; break;; esac
        if [ $(((CM_CFREE * 1024 - CM_SZ) * 1000)) -lt $((CM_KEEP_PM * CM_CSZ * 1024)) ]; then
          echo "cold: kept mirror $CM_K: the cold tier has $((CM_CFREE >> 20))G free; the copy would leave less than $CM_KEEP_PM/1000 of it (disk.cold_keep_free_frac)"; continue
        fi
        if cm_move "$CM_K" "$CM_SZ"; then
          CM_MOVED=$((CM_MOVED + 1)); CM_MOVED_B=$((CM_MOVED_B + CM_SZ)); FREED_ALL=$((FREED_ALL + CM_SZ)); CM_P=$(cm_pct "$H")
        fi
      done < <(sort -n -- "$CM_ROWS")
      rm -f -- "$CM_ROWS"
      echo "cold: moved $CM_MOVED mirror(s), $CM_MOVED_B bytes to $DROOT; hot storage now $CM_P% (line $CM_PCT%)"
    fi
  fi
fi
# The whole store's size is read only there: it tells a store that fills its disk from a disk full of something else.
STORE_B=-1
if [ "$FILL_CAP" -gt 0 ]; then
  read -r P EFF GAP_KIB <<< "$(fill_now)"
  if [ "$P" -lt 0 ]; then echo "fill: UNKNOWN, df of $H unreadable; nothing freed for fill"
  elif pressure; then
    if [ "$P" -ge "$EFF" ]; then
      [ "$EFF" -ge "$FILL_CAP" ] || echo "fill: hot storage $P% >= $EFF%, where free space meets the placement floor $FLOOR_MB MB (under $FILL_CAP%)"
      echo "fill: hot storage $P% >= $EFF%: cold Cargo children, then unleased slots, least recently used first"
    else echo "fill: waiting job short $GAP_KIB KiB of $WAITER_MB MiB"; fi
    if [ -n "$ROWS" ] && [ "$CHILD_AGE" -gt 0 ]; then
      while IFS="$TAB" read -r MT SZ D; do
        pressure || break
        NEED=0
        [ "$P" -ge "$EFF" ] || NEED=$((GAP_KIB * 1024))
        if ! sweep_slot "$D" "$CHILD_AGE" "$NEED"; then
          [ -z "$SW_WHY" ] || echo "fill: sweep left $D ($SW_WHY)"
          continue
        fi
        [ "$SN" -gt 0 ] || continue
        echo "fill: swept $SN cold unit(s) older than ${CHILD_AGE}s from $D ($((SB >> 30))G)"
        read -r P EFF GAP_KIB <<< "$(fill_now)"
      done < "$ROWS.order"
    fi
    if [ -n "$ROWS" ]; then
      while IFS="$TAB" read -r MT SZ D; do
        pressure || break
        [ -d "$D" ] || continue
        SZ=$(du -sbx -- "$D" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}
        reap_target "$MT" "$SZ" "$D" && read -r P EFF GAP_KIB <<< "$(fill_now)"
      done < "$ROWS.order"
    fi
    echo "fill: hot storage now $P%"
    [ "$GAP_KIB" -eq 0 ] || echo "fill: waiting job still short $GAP_KIB KiB; live, protected or fresh targets kept"
    if [ "$P" -ge "$EFF" ]; then
      echo "fill: STILL OVER $P% >= $EFF%; live, protected or fresh targets kept; hot base holds $(du -shx -- "$H/" 2>/dev/null | cut -f1):"
      du -shx -- "$H"/*/ 2>/dev/null | sort -rh | sed 's/^/  /'
      STORE_B=$(du -sb -- "$R" 2>/dev/null | awk '{print $1}')
      if [ "$H" != "$R" ] && [ -d "$H" ]; then
        case "$H/" in "$R/"*) ;; *)
          HB=$(du -sb -- "$H" 2>/dev/null | awk '{print $1}')
          STORE_B=$(( ${STORE_B:-0} + ${HB:-0} ))
        ;; esac
      fi
    fi
  else echo "fill: hot storage $P% under $EFF%"; fi
fi
[ -z "$ROWS" ] || rm -f -- "$ROWS" "$ROWS.order"
DISK_INFO=$(df -PB1 -- "$H" 2>/dev/null | awk 'NR==2{print "disk_used_bytes=" $3, "disk_size_bytes=" $2}')
echo "gc-sum: freed_bytes=$FREED_ALL store_bytes=${STORE_B:--1} $DISK_INFO"
TIMES=$(mktemp) && { times > "$TIMES"; echo "gc: node cpu $(tr '\n' ' ' < "$TIMES")"; rm -f -- "$TIMES"; }
[ "$FAIL" = 0 ] || { echo "gc: $FAIL reap(s) FAILED: $FAIL_WHY"; exit 1; }
