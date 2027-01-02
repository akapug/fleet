set -u
# find -execdir (unlock_tree) refuses any empty or relative PATH entry; keep only absolute segments and restore
# standard system directories when nothing usable remains (handles leading/trailing/doubled colons, '.', relative paths).
_GC_PATH=""
_GC_RAW="${PATH:-}"
while :; do
  _GC_SEG="${_GC_RAW%%:*}"
  case "$_GC_SEG" in
    /*) _GC_PATH="${_GC_PATH:+${_GC_PATH}:}${_GC_SEG}" ;;
  esac
  case "$_GC_RAW" in
    *:*) _GC_RAW="${_GC_RAW#*:}" ;;
    *) break ;;
  esac
done
PATH="${_GC_PATH:-/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin}"
if ! command -v find >/dev/null 2>&1 || ! command -v chmod >/dev/null 2>&1; then
  PATH="${PATH}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
fi
export PATH
unset _GC_PATH _GC_RAW _GC_SEG
DAYS="${1:-7}"
FILL_CAP="${2:-85}"
H=${FAB_HOT_BASE:-$R/hot}; [ -e "$H" ] || H=$R
L="$HOME/fab/logs"
OUTD="$HOME/fab/out"
# $32, 1: a dry run. It is this same pass over the same files, asked what it would take: each step says it (took, "would-take: "),
# counts it as gone (gone, taken; df below) and leaves it. The words that change a disk are functions that act under the
# pass's own temp folder alone, so a step written later with no plan takes nothing and is named at the end.
DRY="${32:-0}"
if [ "$DRY" = 1 ]; then
  [ -d "$R" ] || { echo "gc: 1 reap(s) FAILED: node root unreadable"; exit 1; }
  DRYT=$(mktemp -d) && [ -n "$DRYT" ] && [ -d "$DRYT" ] || { echo "gc: 1 reap(s) FAILED: no temp folder"; exit 1; }
  export TMPDIR="$DRYT"; : > "$DRYT/gone"; DRY_OFF=0; FREED_ALL=0
  # Said as the pass ends, wherever that is: a step after the last line of the report is named too.
  trap '[ ! -s "$DRYT/unplanned" ] || sed "s/^/dry: a step with no plan did nothing: /" "$DRYT/unplanned"; command rm -rf -- "$DRYT"' EXIT
  dry_own(){ local A; for A; do case "$A" in -*|@*) ;; *..*) return 1;; "$DRYT"/?*) ;; *) return 1;; esac; done; }
  dry_said(){ printf '%s\n' "$*" >> "$DRYT/unplanned"; }
  for W in rm rmdir mv cp ln mkdir chmod chown touch truncate; do
    eval "$W(){ if dry_own \"\$@\"; then command $W \"\$@\"; else dry_said $W \"\$@\"; return 1; fi; }"
  done
  sudo(){ dry_said sudo "$@"; return 1; }
  # find lists what -delete would remove, and runs no -exec.
  find(){ local A X=; local -a V=(); for A; do
      if [ -n "$X" ]; then case "$A" in ';'|+) X=;; esac; continue; fi
      case "$A" in -delete) ;; -exec|-execdir) X=1;; *) V+=("$A");; esac
    done; command find "${V[@]}"; }
  # The hot store's free space as it would be after what is said to go so far (logs on another disk free nothing there).
  df(){ if [ "${*: -1}" = "$H" ] && [ "$1" = -Pk ]; then command df "$@" | awk -v k="$(((FREED_ALL - DRY_OFF) / 1024))" 'NR == 2 { if (k > $3) k = $3; $3 -= k; $4 += k } 1'
    else command df "$@"; fi; }
fi
# Did the dry run take $1? And is $1 gone, or in a dry run taken?
taken(){ [ "$DRY" = 1 ] && grep -Fxq -- "$1" "$DRYT/gone"; }
gone(){ if [ "$DRY" = 1 ]; then taken "$1"; else [ ! -e "$1" ] && [ ! -L "$1" ]; fi; }
goes(){ printf '%s\n' "$1" >> "$DRYT/gone"; }
[ "$DRY" = 1 ] || mkdir -p "$R" "$L" "$OUTD" 2>/dev/null || { echo "gc: 1 reap(s) FAILED: node root unreadable"; exit 1; }
exec 9>"$R/.gc.lock" || { echo "gc: 1 reap(s) FAILED: cannot open gc lock"; exit 1; }
flock -n 9 || { echo "gc: busy: another gc pass is running"; exit 75; }
FREED_ALL=0
MARKS=; mark(){ MARKS="$MARKS $1=${SECONDS}"; }
# What a pass took, a line each: when, by which step, bytes, name, why. fabd keeps them seven days (node_gc.rs GcTaken). They
# wait in a file until the pass ends, so what a pass cut short took is told by the next one; unwritable, they go out at once.
TOOK="$R/state/gc-took"; STEP=age; BECAUSE="older than $DAYS days"
[ "$DRY" = 1 ] || mkdir -p "$R/state" 2>/dev/null
took(){ local AT N=${3#"${H:-}/"}; N=${N//[$'\t\r\n']/?}; printf -v AT '%(%s)T' -1  # step, bytes, name, why
  [ "$DRY" = 0 ] || { printf 'would-take: %s\t%s\t%s\t%s\n' "$1" "$2" "$N" "$4"; return 0; }
  { printf '%s\t%s\t%s\t%s\t%s\n' "$AT" "$1" "$2" "$N" "$4" >> "$TOOK"; } 2>/dev/null ||
    printf 'gc-took: %s\t%s\t%s\t%s\t%s\n' "$AT" "$1" "$2" "$N" "$4"; }
# $24: the MiB of a memory-backed hot store to free for a job waiting on the node's RAM alone (NodeGcCaps::ram_short_mb).
# Whatever this pass frees from the hot store counts toward it: the store's own used bytes, read before anything goes.
# As r<MiB> it is NodeGcCaps::ram_slots_short_mb: this pass takes idle warm slots in memory for such a job (memory_slots) and ends.
RAM_SLOTS_MB=0; RAM_MB="${24:-0}"; case "$RAM_MB" in r*) RAM_SLOTS_MB=${RAM_MB#r}; RAM_MB=0;; esac
case "$RAM_SLOTS_MB" in ''|*[!0-9]*) RAM_SLOTS_MB=0;; esac; case "$RAM_MB" in ''|*[!0-9]*) RAM_MB=0;; esac
RAM_U0=0
if [ "$RAM_MB" -gt 0 ]; then
  RAM_U0=$(df -Pk -- "$H" 2>/dev/null | awk 'NR==2 && $3 ~ /^[0-9]+$/ {print $3}')
  case "$RAM_U0" in ''|*[!0-9]*) echo "memory: UNKNOWN, df of $H unreadable; nothing freed for a job waiting on RAM"; RAM_MB=0; RAM_U0=0;; esac
fi
FAIL=0
FAIL_WHY=""
RECLAIM="${3:-0}"
RIMG="${4:-}"
RECLAIM_PULL_TRIED=0
ME_U=$(id -u 2>/dev/null)
ME_G=$(id -g 2>/dev/null)
# Is anything mounted inside directory $1? It would move with it, and a removal or a chown would go on in what is mounted
# there; a bind from the same disk has the same device, so --one-file-system does not see it. An unread table is a yes.
holds_mount(){ local RP TABLE AT
  RP=$(realpath -e -- "$1" 2>/dev/null) && TABLE=$(cat /proc/self/mountinfo 2>/dev/null) && [ -n "$TABLE" ] || { echo "  left $1: the mount table does not read"; return 0; }
  while read -r _ _ _ _ AT _; do
    printf -v AT '%b' "$AT"
    case "$AT" in "$RP"/*) echo "  left $1: $AT is mounted inside it"; return 0;; esac
  done <<< "$TABLE"
  return 1
}
# Both removal routes use one same-mount claim. No size probe, recursive removal, or Docker bind
# uses the mutable original pathname. If the claim or a recheck fails, leave the entry in custody.
claim_dir() {
  local QN="$R/gc-quarantine" QR MOUNT ROOT_MOUNT
  case "$DI" in *[0-9]:[0-9]*) ;; *) LEFT="no dev:inode was read for it when judged"; return 1;; esac
  ! holds_mount "$D" || { LEFT="a mount inside it, or none that reads"; return 1; }
  if [ "$C" = out ]; then
    out_root_ok || { LEFT="$OUT_WHY"; return 1; }
    out_key_ok "$B" || { LEFT="not a valid job key"; return 1; }
  fi
  [ -n "$ME_U" ] && [ -d "$D" ] && [ ! -L "$D" ] || { LEFT="judged path is no longer a plain directory"; return 1; }
  MOUNT=$(stat -c '%d %m' -- "${D%/*}" 2>/dev/null) && ROOT_MOUNT=$(stat -c '%d %m' -- "$R" 2>/dev/null) || {
    LEFT="cannot read the candidate's mount"; return 1;
  }
  if { [ "$C" = hot ] || [ "$C" = spill ]; } && [ "$MOUNT" != "$ROOT_MOUNT" ]; then
    # The jobs parent is where the login can remove entries, even on a read-only hot parent.
    # Its ordinary glob skips this hidden custody; the native dry inventory excludes it too.
    QN="${D%/*}/.gc-quarantine"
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

# Keep the node's hot job marker as well as the legacy log marker.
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
  ! holds_mount "$Q" || { LEFT="a mount inside it, or none that reads"; return 1; }
  MT=$(stat -c '%Y' -- "$Q" 2>/dev/null) || { LEFT="the claimed directory age did not read"; return 1; }
  if ! class_due "$C" "$Q" "$MT" "$B" || [ -e "$D" ] || [ -L "$D" ] || [ -e "$Q/.fab-keep" ] || [ -L "$Q/.fab-keep" ] ||
    { [ "$C" = out ] && { [ -e "$Q/.fab-gate-authority" ] || [ -L "$Q/.fab-gate-authority" ] || socket_retained "$B"; }; } ||
    { { [ "$C" = hot ] || [ "$C" = spill ]; } && { room_pinned "$B" || [ -e "$R/claims/$B" ] || [ -L "$R/claims/$B" ] || socket_retained "$B" "$Q" || att_live "$B" || room_box_live "$B"; }; } ||
    { [ -e "$L/$B.spec" ] && [ ! -e "$L/$B.exit" ]; }; then
    LEFT="the claimed directory is no longer eligible"; return 1
  fi
}

# Every tree gc removes (a dead dir in quarantine, a cache entry, a warm slot, a cold unit, a trim room's child) can
# refuse rm -rf though the login owns all of it: a directory left read-only or unreadable (Go writes its module cache
# 0555, an extracted toolchain keeps its archive's modes, a release tree is sealed on purpose). unlock_tree gives each
# such directory the login owns u+rwx, inside tree $1 only (find follows no link and stays on its mount): first those
# find cannot read into, each before find reads it, then the rest in batches, each from the directory that holds it. A tree
# holding another uid's entries is left as it is (for a dead dir, the Docker reclaim's). UNLOCKED counts the directories
# changed; RM_WHY says why not.
unlock_tree() {
  local FOREIGN RC=0 I ENTRY B TOP ROOT=${1%/}
  local -a OPENED=()
  UNLOCKED=0; RM_WHY=
  case "$ROOT" in ""|/) RM_WHY="an empty name, or the root of the disk"; return 1 ;; esac
  [ -d "$ROOT" ] && [ ! -L "$ROOT" ] || { RM_WHY="not a plain directory"; return 1; }
  TOP=$(readlink -f -- "$ROOT")
  case "$TOP" in ""|/) RM_WHY="an empty name, or the root of the disk"; return 1 ;; esac
  FOREIGN=$(find "$ROOT" ! -user "$ME_U" -print -quit 2>/dev/null) || RC=$?
  # A sealed directory can hide a foreign entry. Grant only traversal/read on our own directories,
  # then require a complete ownership walk before granting write. Undo in child-first order on refusal.
  if [ "$RC" -ne 0 ] && [ -z "$FOREIGN" ]; then
    mapfile -d '' -t OPENED < <(find "$ROOT" -xdev -type d -user "$ME_U" ! -perm -u=rx -printf '%m %p\0' -execdir chmod u+rx -- {} \; 2>/dev/null)
    if [ "${#OPENED[@]}" -gt 0 ]; then
      RC=0
      FOREIGN=$(find "$ROOT" ! -user "$ME_U" -print -quit 2>/dev/null) || RC=$?
    fi
  fi
  if [ -n "$FOREIGN" ] || [ "$RC" -ne 0 ]; then
    RM_WHY="ownership scan failed"
    [ -z "$FOREIGN" ] || RM_WHY="holds entries not owned by uid $ME_U"
    for ((I=${#OPENED[@]}-1; I>=0; I--)); do
      ENTRY=${OPENED[I]}
      B=${ENTRY#* }
      ( cd -P -- "$B" && [ "$(readlink /proc/self/cwd)" = "$TOP${B#"$ROOT"}" ] && chmod "${ENTRY%% *}" -- . ) 2>/dev/null || RM_WHY+="; could not restore directory mode"
    done
    return 1
  fi
  B=$(find "$ROOT" -xdev -type d -user "$ME_U" ! -perm -u=w -execdir chmod u+w -- {} + -printf . 2>/dev/null)
  UNLOCKED=${#B}
  # The write pass already counted every opened directory without owner write.
  for ENTRY in "${OPENED[@]}"; do
    if (( (8#${ENTRY%% *} & 0200) != 0 )); then UNLOCKED=$((UNLOCKED + 1)); fi
  done
  [ "$UNLOCKED" -gt 0 ] || { RM_WHY="no read-only directory of uid $ME_U in it"; return 1; }
}
# Remove tree $1 (no link followed, its own mount only), unlocking it once when rm alone refuses. 0: gone. 1: still
# there, its reason on stderr as "left <path>: <why>" ($2 is the path to say, else $1). A tree another uid holds part of is
# never unlocked.
rm_tree() {
  local E
  [ "$DRY" = 0 ] || { goes "${2:-$1}"; return 0; }
  rm -rf --one-file-system -- "$1" 2>/dev/null
  [ -e "$1" ] || [ -L "$1" ] || return 0
  if unlock_tree "$1"; then
    E=$(rm -rf --one-file-system -- "$1" 2>&1)
    [ -e "$1" ] || [ -L "$1" ] || return 0
    RM_WHY="still not removable after making $UNLOCKED read-only directories writable${E:+: ${E%%$'\n'*}}"
  fi
  echo "  left ${2:-$1}: $RM_WHY" >&2
  return 1
}
# Remove file or link $1.
rm_one(){ if [ "$DRY" = 1 ]; then goes "$1"; else rm -f -- "$1"; fi; }
# What a pass cut short left: $1 goes, and is said.
rm_left(){ rm_tree "$1" && took leftover 0 "$1" "left by a pass that was cut short"; }
# rm_tree of entry $2 (a/b, a/b/c) of directory $1, which a running job writes in: rm follows no link in the last name and
# every one before it. So the entry's own directory is entered first, and held: the kernel must name it as $1's a/b.
rm_inside() ( cd -P -- "$1/${2%/*}" 2>/dev/null && [ "$(readlink /proc/self/cwd)" = "$(readlink -f -- "$1")/${2%/*}" ] ||
    { echo "  left $1/$2: its directory was moved or linked elsewhere since it was listed" >&2; exit 1; }
  rm_tree "./${2##*/}" "$1/$2"
)
# Every entry of directory $1 through rm_tree; 1 when any stays.
rm_children() {
  local E RC=0
  for E in "$1"/* "$1"/.[!.]* "$1"/..?*; do
    [ -e "$E" ] || [ -L "$E" ] || continue
    rm_tree "$E" || RC=1
  done
  return "$RC"
}
# A claimed dead dir: unlocked, its claim rechecked, then removed (UNLOCKED as unlock_tree's).
unlock_owned() {
  unlock_tree "$Q" || return 1
  claimed_eligible || return 1
  rm -rf --one-file-system -- "$Q" 2>/dev/null || { LEFT="still not removable after making $UNLOCKED read-only directories writable"; return 1; }
}

reclaim_pull() {
  [ "$DRY" = 1 ] && { dry_said docker pull "$RIMG"; return 1; }
  [ "${RECLAIM_PULL_TRIED:-0}" = 0 ] || return 1
  RECLAIM_PULL_TRIED=1
  timeout 120 docker pull --quiet "$RIMG" >/dev/null 2>&1 || return 1
  # The pin is what the reclaim runs through: read it back after the pull, so a pull that reports success without
  # landing the digest fails here, where the receipt can still name it.
  docker image inspect "$RIMG" >/dev/null 2>&1 || return 1
  echo "reclaim: pulled the image $RIMG by digest for $B (once, this pass)"
}

# Only the folders change owner: that is all a removal needs, and a file here can be a file outside too, by a second name
# (a hard link), whose owner would change with it.
reclaim_claimed() {
  [ -n "$ME_G" ] && [ -n "$(find "$Q" ! -user "$ME_U" -print -quit 2>/dev/null)" ] || return 1
  if [ "$RECLAIM" != 1 ]; then LEFT="entries not owned by uid $ME_U; node.gc_docker_reclaim off"
  elif ! command -v docker >/dev/null 2>&1; then LEFT="entries not owned by uid $ME_U; no docker on this node"
  elif case "$Q" in *[,:\"]*) true;; *) false;; esac; then LEFT="a path with , : or a quote cannot be bound"
  elif case "$RIMG" in ?*@sha256:????????????????????????????????????????????????????????????????) false;; *) true;; esac; then LEFT="entries not owned by uid $ME_U; node.gc_docker_reclaim_image '$RIMG' is not pinned as name@sha256:digest"
  elif ! docker image inspect "$RIMG" >/dev/null 2>&1 && ! reclaim_pull; then LEFT="entries not owned by uid $ME_U; reclaim image $RIMG not present locally, and pulling that digest failed"
  elif ! claimed_eligible; then return 1
  elif ! docker run --rm --pull never --network none --mount "type=bind,src=$Q,dst=/x,bind-recursive=disabled" "$RIMG" find /x -xdev -type d -exec chown -h "$ME_U:$ME_G" {} + -exec chmod u+rwx {} + >/dev/null 2>&1; then
    LEFT="docker reclaim through $RIMG failed"
  elif ! claimed_eligible; then return 1
  elif ! rm -rf --one-file-system -- "$Q" 2>/dev/null && ! unlock_owned; then LEFT="still not removable after the docker reclaim through $RIMG"
  else return 0
  fi
  return 1
}

reap_dir() {
  local C=$1 D=$2 DI=$3 B=${2##*/} SZ WHY LEFT="" Q="" QROOT_ID="" CLAIMED=0 DONE=0 UNLOCKED=0
  if [ "$DRY" = 1 ]; then
    if holds_mount "$D"; then return 1; fi
    SZ=$(du -sb -- "$D" 2>/dev/null | awk '{print $1}'); goes "$D"; DONE=1
  elif claim_dir && claimed_eligible; then
    SZ=$(du -sb -- "$Q" 2>/dev/null | awk '{print $1}')
    if claimed_eligible; then
      if rm -rf --one-file-system -- "$Q" 2>/dev/null; then DONE=1
      elif claimed_eligible && unlock_owned; then
        echo "class $C: removed $B after making $UNLOCKED read-only directories writable (in quarantine, links not followed)"
        DONE=1
      elif claimed_eligible && reclaim_claimed; then
        echo "class $C: reclaimed $B through docker ($RIMG gave its folders to $ME_U:$ME_G in quarantine, network none)"
        DONE=1
      fi
    fi
  fi
  if [ "$DONE" = 1 ]; then
    FREED_ALL=$((FREED_ALL + ${SZ:-0}))
    if [ "${OUT_EARLY:-0}" -gt 0 ]; then took received "${SZ:-0}" "$C/$B" "its receiver has it"
    elif [ -n "${ROOM_WHY:-}" ]; then took age "${SZ:-0}" "$C/$B" "$ROOM_WHY"
    else took age "${SZ:-0}" "$C/$B" "older than $DAYS days"; fi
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
# $39: "<no_exit_h> <green_h> <red_h>" job room retention hours (defaults: 6 4 48; 0 falls back to DAYS).
# $40: newline-separated attempt IDs that fabd's store currently records as live on this node.
read -r ROOM_NO_EXIT_H ROOM_GREEN_H ROOM_RED_H <<< "${39:-6 4 48}"
case "$ROOM_NO_EXIT_H" in ''|*[!0-9]*) ROOM_NO_EXIT_H=6;; esac
case "$ROOM_GREEN_H" in ''|*[!0-9]*) ROOM_GREEN_H=4;; esac
case "$ROOM_RED_H" in ''|*[!0-9]*) ROOM_RED_H=48;; esac
FABD_LIVE_ATTS="${40:-}"
ROOM_WHY=""
room_box_live(){ local A=$1 PR="${FAB_PROC_ROOT:-/proc}" ST=
  case "$A" in ''|.*|*/*|*[!A-Za-z0-9_.-]*) return 0;; esac
  if command -v systemctl >/dev/null 2>&1; then
    ST=$(XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" systemctl --user is-active -- "fab-$A.scope" 2>/dev/null || true)
    case "$ST" in active|activating|deactivating|reloading) return 0;; esac
  fi
  if [ -d "$PR" ]; then
    [ -n "$(command find "$PR" -maxdepth 2 -name cwd \( -lname "*/hot/jobs/$A" -o -lname "*/hot/jobs/$A/*" -o -lname "*/fab-spill/$A" -o -lname "*/fab-spill/$A/*" \) -print -quit 2>/dev/null)" ] && return 0
    grep -qF -- "fab-$A.scope" "$PR"/[0-9]*/cgroup 2>/dev/null && return 0
  fi
  return 1
}
room_due(){ local B=$1 MT=$2 EX="$L/$1.exit" RAW= L2= L3= H_LIM= RCUT=
  if [ -e "$EX" ] || [ -L "$EX" ]; then
    [ -f "$EX" ] && [ ! -L "$EX" ] && [ -r "$EX" ] || return 1
    local ENDED
    ENDED=$(stat -c %Y -- "$EX" 2>/dev/null) || return 1
    case "$ENDED" in ''|*[!0-9]*) return 1;; esac
    [ "$ENDED" -le "$MT" ] || MT=$ENDED
    {
      IFS= read -r RAW || [ -n "$RAW" ] || return 1
      if IFS= read -r L2 || [ -n "$L2" ]; then
        if [ -z "$L2" ]; then
          { IFS= read -r L3 || [ -n "$L3" ]; } && return 1
        elif [ "$L2" != meta-v1 ]; then
          return 1
        fi
      fi
    } < "$EX" 2>/dev/null || return 1
    case "$RAW" in
      ''|-) return 1;;
      -[0-9]*) case "${RAW#-}" in *[!0-9]*) return 1;; esac;;
      *[!0-9]*) return 1;;
    esac
    if [ "$RAW" = 0 ] || [ "$RAW" = -0 ]; then
      H_LIM=$ROOM_GREEN_H; ROOM_WHY="ended green (exit 0), older than ${ROOM_GREEN_H}h"
    else
      H_LIM=$ROOM_RED_H; ROOM_WHY="ended red (exit $RAW), older than ${ROOM_RED_H}h"
    fi
  else
    H_LIM=$ROOM_NO_EXIT_H; ROOM_WHY="no exit record, older than ${ROOM_NO_EXIT_H}h"
  fi
  if [ "$H_LIM" -gt 0 ]; then
    RCUT=$((NOW - H_LIM * 3600))
    [ "$MT" -lt "$RCUT" ]
  else
    ROOM_WHY="older than $DAYS days"
    [ "$MT" -lt "$CUTOFF" ]
  fi
}
room_pinned(){
  [ -e "$L/$1.keep" ] || [ -L "$L/$1.keep" ]
}
room_held(){ local B=$1 D=$2
  [ -e "$D/.fab-keep" ] || [ -L "$D/.fab-keep" ] ||
    room_pinned "$B" ||
    [ -e "$R/claims/$B" ] || [ -L "$R/claims/$B" ] ||
    socket_retained "$B" "$D" ||
    att_live "$B" ||
    { [ -e "$L/$B.spec" ] && [ ! -e "$L/$B.exit" ]; }
}
class_due(){
  if [ "$1" = out ]; then out_due "$2" "$3"
  elif [ "$1" = hot ] || [ "$1" = spill ]; then room_due "$4" "$3"
  else [ "$3" -lt "$CUTOFF" ]; fi
}
# Run a command holding directory $1's own exclusive lock, which nothing that uses the directory shares: a job holds the
# shared one on its home for its life (SANDBOX_SH), and an attempt's output is held while it is collected, read or marked
# (REMOTE_RUN_SH, REMOTE_ARTIFACTS_TAR_SH, MARK_FETCHED_SH). 75, with LOCK_WHY, when it was not just taken on the directory at that
# name, or on a filesystem not known to keep its locks on this box alone: over a network one another box's jobs would not show.
lock_dir(){ local D=$1 T FD RC; shift
  [ ! -L "$D" ] && [ -d "$D" ] || { LOCK_WHY="not a plain directory"; return 75; }
  { exec {FD}<"$D"; } 2>/dev/null || { LOCK_WHY="it does not open"; return 75; }
  T=$(stat -f -c %T -- "/proc/self/fd/$FD" 2>/dev/null)
  case "$T" in ext2/ext3|btrfs|xfs|tmpfs|zfs|f2fs|bcachefs) ;; *)
    exec {FD}<&-; LOCK_WHY="other boxes may not see locks on ${T:-an unread filesystem}"; return 75;; esac
  if flock -xn "$FD" 2>/dev/null && [ ! -L "$D" ] && [ "$D" -ef "/proc/self/fd/$FD" ]; then "$@"; RC=$?
  else LOCK_WHY="in use"; RC=75; fi
  exec {FD}<&-
  return "$RC"
}
CGRACE="${25:-3600}"; case "$CGRACE" in ''|*[!0-9]*) CGRACE=3600;; esac
att_live(){ local P= M= CT=
  case "$1" in ''|.*|*/*) return 1;; esac
  case $'\n'"$FABD_LIVE_ATTS"$'\n' in *$'\n'"$1"$'\n'*) return 0;; esac
  [ ! -e "$L/$1.exit" ] || return 1
  if [ -e "$R/claims/$1" ]; then
    read -r P < "$L/$1.pid" 2>/dev/null
    case "$P" in ''|*[!0-9]*) P=;; esac
    [ -n "$P" ] && kill -0 "$P" 2>/dev/null && return 0
    # No payload pid yet: live within the grace, measured from the claim's making. An age that does not read is live.
    if [ -z "$P" ]; then
      CT=$(stat -c %Y -- "$R/claims/$1" 2>/dev/null) || return 0
      case "$CT" in ''|*[!0-9]*) return 0;; esac
      [ "$NOW" -gt 0 ] && [ $((NOW - CT)) -ge "$CGRACE" ] || return 0
    fi
  fi
  # REMOTE_RUN_SH makes the claim best-effort and still collects artifacts after the payload ends.
  # REMOTE_ADOPT_SH can adopt without a claim: the monitor's argv must still name this attempt.
  if [ -r "$L/$1.mpid" ] && read -r M < "$L/$1.mpid"; then
    case "$M" in ''|*[!0-9]*) return 0;; esac
    if [ -r "/proc/$M/cmdline" ] && tr '\0' '\n' < "/proc/$M/cmdline" 2>/dev/null | grep -Fxq -- "$1"; then return 0; fi
  fi
  [ -e "$L/$1.spec" ] && [ ! -e "$L/$1.orphaned" ]; }
case "${6:-}" in ''|*[!0-9]*) OUT_IDLE_S=900;; *) OUT_IDLE_S=$6;; esac
# Output its receiver has need not wait out the keep. $29, node.gc_out_fetched_h (0 is off): it goes that many hours after its
# receipt. The receipt is .fab-fetched (MARK_FETCHED_SH), made only once the job's submitter unpacked the delivery, checked
# every file and named the manifest it holds. A tar that was sent, or a manifest that was read, is none: output nobody
# received keeps its days.
# .fab-project, which the collector writes, names the repo in the lines below.
FETCH_H="${29:-0}"
case "$FETCH_H" in ''|*[!0-9]*) FETCH_H=0;; esac
OUT_EARLY=0; TAB=$(printf '\t')
out_fetched(){ local M="$1/.fabd-artifacts.json" F="$1/.fab-fetched" T  # when entry $1 was received; 1 when no mark says it was
  [ -f "$M" ] && [ ! -L "$M" ] && [ -f "$F" ] && [ ! -L "$F" ] && [ ! "$F" -ot "$M" ] || return 1
  T=$(stat -c %Y -- "$F" 2>/dev/null)
  case "$T" in ''|*[!0-9]*) return 1;; esac
  echo "$T"
}
out_due(){ local T  # may entry $1, last changed $2, go: past its days, or received before OUT_EARLY
  [ "$2" -lt "$OUT_CUTOFF" ] && return 0
  [ "$OUT_EARLY" -gt 0 ] && T=$(out_fetched "$1") && [ -n "$T" ] && [ "$T" -lt "$OUT_EARLY" ]
}
out_held(){ [ -e "$1/.fab-keep" ] || out_held_without_keep "$1"; }
out_held_without_keep(){ local B=${1##*/}
  [ -L "$1" ] || [ ! -d "$1" ] || ! out_key_ok "$B" || [ -e "$1/.fab-gate-authority" ] || socket_retained "$B" || att_live "$B" ||
    { [ -e "$L/$B.spec" ] && [ ! -e "$L/$B.exit" ]; }
}
out_reap_locked(){ local D=$1 ST MT
  ! out_held "$D" || { LOCK_WHY="held"; return 75; }
  ST=$(stat -c '%Y %d:%i' -- "$D" 2>/dev/null) || { LOCK_WHY="unreadable"; return 75; }
  MT=${ST%% *}
  out_due "$D" "$MT" || { LOCK_WHY="no longer due"; return 75; }
  reap_dir out "$D" "${ST#* }"
}
out_reap(){ lock_dir "$1" out_reap_locked "$1"; local RC=$?
  if [ "$RC" = 75 ]; then echo "class out: kept ${1##*/}: $LOCK_WHY"
  elif [ "$RC" = 0 ]; then OUT_N=$((OUT_N + 1)); fi
  return "$RC"; }
gib(){ awk -v b="$1" 'BEGIN { printf "%.1fG", b / 1073741824 }'; }
DGC="${12:-0}"; DGRACE="${13:-900}"
case "$DGRACE" in ''|*[!0-9]*) DGRACE=900;; esac
if [ "$RAM_SLOTS_MB" = 0 ]; then  # logs, out/ and rooms, to the warm targets below: minutes a job waiting on memory would wait too
LOG_B=0; LOG_N=0
if [ -d "$L" ]; then
  # find names the ones past the days: a stat for each of 24,000 exits, young ones too, was minutes of every pass.
  while IFS= read -r EX; do
    [ -e "$EX" ] || continue
    BASE=${EX##*/}; K=${BASE%.exit}
    case "$K" in gate-*) continue;; esac
    socket_retained "$K" && continue
    room_pinned "$K" && continue
    # Do not turn an ended room into a no-exit room before its own deadline (including --days 0).
    if [ -d "$H/jobs/$K" ] || [ -L "$H/jobs/$K" ]; then continue; fi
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
        if rm_one "$F" 2>/dev/null; then
          SZ=$((SZ + FSZ))
        else
          FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="logs: failed to remove $F"
        fi
      done
      FREED_ALL=$((FREED_ALL + SZ)); LOG_B=$((LOG_B + SZ)); LOG_N=$((LOG_N + 1))
    fi
  done < <(find "$L/" -maxdepth 1 -name '*.exit' ! -newermt "@$CUTOFF")
  [ "$LOG_N" = 0 ] || took age "$LOG_B" "logs of $LOG_N attempt(s)" "older than $DAYS days"
fi
DEAD_END=$((NOW - DGRACE)); [ "$CUTOFF" -ge "$DEAD_END" ] || DEAD_END=$CUTOFF
DEAD_B=0; DEAD_N=0
if [ "$NOW" -gt 0 ] && [ -d "$L" ]; then
  for KI in "$L/"att_*.kill-intent "$L/"att_*.mpid; do
    [ -e "$KI" ] && [ -r "$R/claims" ] && [ -x "$R/claims" ] || continue
    K=${KI##*/}; K=${K%.*}
    [ -e "$L/$K.exit" ] && continue
    att_live "$K" && continue
    socket_retained "$K" && continue
    room_pinned "$K" && continue
    P=; read -r P < "$L/$K.pid" 2>/dev/null
    case "$P" in ''|*[!0-9]*) ;; *) kill -0 "$P" 2>/dev/null && continue;; esac
    NEW=0; SZ=0
    for F in "$L/$K."*; do
      MT=$(stat -c %Y -- "$F" 2>/dev/null) && [ "$MT" -lt "$DEAD_END" ] || NEW=1
    done
    [ "$NEW" = 0 ] || continue
    for F in "$L/$K."*; do
      FSZ=$(stat -c %s -- "$F" 2>/dev/null || echo 0)
      if rm_one "$F" 2>/dev/null; then SZ=$((SZ + FSZ))
      else FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="logs: failed to remove $F"; fi
    done
    FREED_ALL=$((FREED_ALL + SZ)); DEAD_B=$((DEAD_B + SZ)); DEAD_N=$((DEAD_N + 1))
  done
  [ "$DEAD_N" = 0 ] || took age "$DEAD_B" "records of $DEAD_N ended attempt(s) with no exit" "older than $DAYS days"
  FPD="$HOME/fab/step-fingerprints"
  if [ -d "$FPD" ] && [ ! -L "$FPD" ]; then
    read -r N SZ < <(find "$FPD" -maxdepth 1 -type f ! -newermt "@$DEAD_END" -printf '%s\n' -delete 2>/dev/null | awk '{ n++; b += $1 } END { print n + 0, b + 0 }')
    FREED_ALL=$((FREED_ALL + SZ))
    [ "$N" = 0 ] || took age "$SZ" "$N step fingerprint(s)" "older than $DAYS days, nothing writes or reads them"
  fi
fi
# An empty claim past the days whose attempt ended: a run removes its own claim as it ends (REMOTE_RUN_SH), one that was killed
# or cut off by a restart never does. It kept the node from sleeping (QUIET_SH) and its hot/jobs folder for good. Only an
# empty folder goes, by rmdir; one that att_live or its socket holds stays.
CLAIM_N=0
if [ "$NOW" -gt 0 ] && [ -r "$R/claims" ] && [ -x "$R/claims" ] && [ ! -L "$R/claims" ]; then
  for D in "$R/claims/"*; do
    [ -d "$D" ] && [ ! -L "$D" ] || continue
    MT=$(stat -c %Y -- "$D" 2>/dev/null) && [ "$MT" -lt "$DEAD_END" ] || continue
    K=${D##*/}
    att_live "$K" && continue
    socket_retained "$K" && continue
    if [ "$DRY" = 1 ]; then goes "$D"; else rmdir -- "$D" 2>/dev/null || continue; fi
    CLAIM_N=$((CLAIM_N + 1))
  done
  [ "$CLAIM_N" = 0 ] || took age 0 "claims of $CLAIM_N ended attempt(s)" "older than $DAYS days"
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
mark records
if { [ -e "$OUTD" ] || [ -L "$OUTD" ]; } && ! out_root_ok; then
  echo "class out: left every entry ($OUT_WHY)"
  FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="out: $OUT_WHY"
elif [ -d "$OUTD" ]; then
  OUT_N=0; OUT_B0=$FREED_ALL
  if [ "$FETCH_H" -gt 0 ]; then
    OUT_EARLY=$((FETCH_H * 3600)); [ "$OUT_EARLY" -ge "$OUT_IDLE_S" ] || OUT_EARLY=$OUT_IDLE_S
    OUT_EARLY=$((NOW - OUT_EARLY))
  fi
  for D in "$OUTD/"*; do
    out_held "$D" && continue
    ST=$(stat -c '%Y %d:%i' -- "$D" 2>/dev/null || echo "$NOW -"); MT=${ST%% *}
    out_due "$D" "$MT" && out_reap "$D" "${ST#* }"
  done
  OUT_EARLY=0
  [ "$OUT_N" = 0 ] || echo "class out: freed $((FREED_ALL - OUT_B0)) bytes in $OUT_N tree(s)"
fi
[ "$DRY" = 0 ] || [ "$(stat -c %d -- "$L" 2>/dev/null)" = "$(stat -c %d -- "$H/." 2>/dev/null)" ] || DRY_OFF=$FREED_ALL
mark out
if [ -d "$H/jobs" ]; then
  for D in "$H/jobs/"*; do
    [ -d "$D" ] && [ ! -L "$D" ] || continue
    BASE=${D##*/}
    room_held "$BASE" "$D" && continue
    ST=$(stat -c '%Y %d:%i' -- "$D" 2>/dev/null || echo "$NOW -"); MT=${ST%% *}
    ROOM_WHY=""
    room_due "$BASE" "$MT" || continue
    room_box_live "$BASE" && continue
    reap_dir hot "$D" "${ST#* }"
  done
  ROOM_WHY=""
fi
fi
CAP_GB="${5:-0}"; IDLE_S="${6:-900}"; SWEEP_D="${7:-0}"; CHILD_AGE="${8:-0}"; CACHE_CAP_GB="${9:-0}"; FLOOR_MB="${10:-0}"
case "$CAP_GB" in ''|*[!0-9]*) CAP_GB=0;; esac
case "$IDLE_S" in ''|*[!0-9]*) IDLE_S=900;; esac
case "$SWEEP_D" in ''|*[!0-9]*) SWEEP_D=0;; esac
case "$CHILD_AGE" in ''|*[!0-9]*) CHILD_AGE=0;; esac
case "$CACHE_CAP_GB" in ''|*[!0-9]*) CACHE_CAP_GB=0;; esac
case "$FLOOR_MB" in ''|*[!0-9]*) FLOOR_MB=0;; esac
# $38: 1 when the hot store is in memory (the probe's hot_io_memory). There the cache cap weighs everything the cache holds, so
# idle entries give their memory back beside what live jobs hold. On a disk with room it weighs only what the pass could take.
HOT_IN_RAM="${38:-0}"
case "$FILL_CAP" in ''|*[!0-9]*) FILL_CAP=0;; esac
T="$H/target"
SLOTS="${27:-0}"; case "$SLOTS" in ''|*[!0-9]*) SLOTS=0;; esac
CUT=$((NOW - IDLE_S))
# GC_SLOT_IDLE_S ($26): a whole warm slot used within it goes only to pressure (the fill line, a waiting job) that older
# slots and idle caches did not relieve, never to the target cap. REAP_CUT is the pass's cut for whole slots.
SLOT_IDLE_S="${26:-$IDLE_S}"; case "$SLOT_IDLE_S" in ''|*[!0-9]*) SLOT_IDLE_S=$IDLE_S;; esac
mark rooms
[ "$SLOT_IDLE_S" -ge "$IDLE_S" ] || SLOT_IDLE_S=$IDLE_S
# 60: just under what the fill line leaves them.
SLOT_DISK_PCT=60
RULES_WAIT=0; [ ! -e "$R/state/gc-rules-wait" ] || { RULES_WAIT=1; SLOT_DISK_PCT=0; }
REAP_CUT=$((NOW - SLOT_IDLE_S))
# _ct_lease appends only canonical positive integers. In particular, repo.0 and repo.01 are keys, not numbered slots.
slot_repo(){ local N=${1##*/}; case "${N##*.}" in "$N"|''|0*|*[!0-9]*) echo "$N";; *) echo "${N%.*}";; esac; }
# The same for a slot of $T, whose own lease tells slot 0 of a key that ends in a number (<key>.0) from another repo's slot. Only
# a lease that names a holder tells it: slot_reap opens, and so makes, an empty one for every slot it has tried to take.
held_repo(){ local N=${1##*/}; if [ -s "$T/.lease/$N.0" ]; then echo "$N"; else slot_repo "$N"; fi; }
slot_held(){ local O=; read -r O < "$1" 2>/dev/null; att_live "$O"; }
slot_drop_bytes(){ [ "$DRY" = 1 ] || rm -f -- "${SLOT_READINGS[@]}" || exit 75; }
slot_is_base(){
  local N=${1##*/} DIR=${1%/*}/.lease
  [ -e "$DIR/$N.0.base" ] || { [ "$(slot_repo "$N")" != "$N" ] && [ -e "$DIR/$N.base" ]; }
}
slot_reap() (
  local N=${1##*/} DIR=${1%/*}/.lease K FD; shift
  [ -d "$DIR" ] && [ ! -L "$DIR" ] || exit 75
  # A pre-upgrade job can still hold repo.1 as slot zero of repo.1, not just as slot 1 of repo.
  # Hold every possible lease through the removal; each exec opens a separate fd until this subshell exits.
  local -a locks=("$DIR/$N.0") SLOT_READINGS=()
  [ "$(slot_repo "$N")" = "$N" ] || locks+=("$DIR/$N")
  for K in "${locks[@]}"; do
    [ ! -L "$K" ] || exit 75
    exec {FD}<>"$K" || exit 75
    flock -n "$FD" || exit 75
    slot_held "$K" && exit 75
    SLOT_READINGS+=("$K.bytes")
  done
  "$@"
)
# Inside slot_reap: recheck under the lease, before dropping .bytes or removing the tree, that no job used the slot
# (including within the 60 s waiter floor) or wrote .fab-keep since slot_rows ran.
reap_target_locked(){
  local D=$1 REAP_AGE FNOW FCUT USED DM
  [ -d "$D" ] && [ ! -L "$D" ] || return 76
  [ ! -e "$D/.fab-keep" ] && [ ! -L "$D/.fab-keep" ] || return 77
  REAP_AGE=$((NOW - REAP_CUT))
  if [ "$REAP_AGE" -gt 0 ]; then
    FNOW=$(date +%s 2>/dev/null || echo "$NOW")
    FCUT=$((FNOW - REAP_AGE)); [ "$FCUT" -ge "$REAP_CUT" ] || FCUT=$REAP_CUT
    USED=$(slot_used "$D")
    if [ "$USED" -gt "$FCUT" ]; then return 76; fi
    if [ -n "${SWEPT_SLOT[$D]:-}" ]; then
      # sweep_slot in this pass removed unit dirs inside $D, bumping their parent dir mtimes;
      # still reject if $D itself was touched (e.g. _ct_try) or any non-directory entry is fresh.
      DM=$(stat -c %Y -- "$D" 2>/dev/null || echo 0)
      if [ "$DM" -gt "$FCUT" ] || [ -n "$(find "$D" -xdev ! -type d -newermt "@$FCUT" -print -quit 2>/dev/null)" ]; then return 76; fi
    elif [ -n "$(find "$D" -xdev -newermt "@$FCUT" -print -quit 2>/dev/null)" ]; then
      return 76
    fi
  fi
  # No credit for removed bytes on either name. A reading we cannot drop keeps the slot whole.
  slot_drop_bytes
  rm_tree "$D"
}
# A failed fingerprint must also keep its slot out of later fill removals in this pass.
declare -A SWEEP_FAILED=()
# Slots whose units sweep_slot already removed in this pass (which bumps parent dir mtimes inside the slot).
declare -A SWEPT_SLOT=()
# The bytes of slot units a dry run took, which du still finds in the slot.
declare -A DRY_UNITS=()
# What this pass freed of the warm targets (whole slots, swept units, trim rooms): its `class target:` line, the node's
# per-class reading (last_gc_classes) beside the logs, blobs and docker classes.
TGT_B=0; TGT_N=0
# One whole warm slot. 0: reaped; 1: kept (KEPT_WHY says why); 2: the reap failed.
reap_target(){
  local MT=$1 SZ=$2 D=$3 RC=0
  KEPT_WHY=
  [ -z "${SWEEP_FAILED[$D]:-}" ] && ! taken "$D" || return 1
  if [ "$MT" -gt "$REAP_CUT" ]; then
    KEPT_WHY=fresh
    [ "$MT" -gt "$CUT" ] || echo "  SKIP $D (used $((NOW - MT))s ago, within $SLOT_IDLE_S s)"
    return 1
  fi
  if [ -e "$D/.fab-keep" ] || [ -L "$D/.fab-keep" ]; then echo "  SKIP $D (.fab-keep protected)"; KEPT_WHY=keep; return 1; fi
  slot_reap "$D" reap_target_locked "$D" || RC=$?
  if [ "$RC" = 75 ]; then echo "  SKIP $D (a job holds its lease)"; KEPT_WHY=leased; return 1; fi
  if [ "$RC" = 76 ]; then echo "  SKIP $D (used since the scan)"; KEPT_WHY=fresh; return 1; fi
  if [ "$RC" = 77 ]; then echo "  SKIP $D (.fab-keep protected)"; KEPT_WHY=keep; return 1; fi
  if gone "$D"; then
    echo "  reaped $D ($((SZ >> 30))G)"; FREED_ALL=$((FREED_ALL + SZ)); TGT_B=$((TGT_B + SZ)); TGT_N=$((TGT_N + 1))
    took "$STEP" "$SZ" "$D" "$BECAUSE"; return 0
  fi
  echo "  FAILED to reap $D: still present (modeled total unchanged)"
  FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target: failed to reap $D"
  return 2
}
# The cold units of slot $1 as "<last use>\t<bytes>\t<path in the slot>", least recently used first: each Cargo unit
# (<profile>/build/<package>/<16 hex>, or under a <target triple>/) and each <profile>/incremental/<session dir> whose
# newest mtime, and newest atime of a regular file, is older than $2 seconds; at most enough of them to free $3 bytes
# (0: all). One find over the slot, never following a link or leaving its filesystem. With $4 set, the incremental session
# dirs alone.
units_of(){
  find "$1" -xdev -mindepth 3 -printf '%y\t%T@\t%A@\t%s\t%P\n' 2>/dev/null | awk -F '\t' -v OFS='\t' -v cut="$((NOW - $2))" -v only="${4:-}" -v slot="$1" -v went="${DRYT:+$DRYT/gone}" '
    BEGIN { if (went != "") while ((getline l < went) > 0) G[l] = 1 }
    function h16(x) { return x ~ /^[0-9a-f]+$/ && length(x) == 16 }
    { n = split($5, s, "/"); k = ""
      if (n >= 4 && s[2] == "build" && h16(s[4])) k = s[1] "/build/" s[3] "/" s[4]
      else if (n >= 5 && s[3] == "build" && h16(s[5])) k = s[1] "/" s[2] "/build/" s[4] "/" s[5]
      else if (n >= 3 && s[2] == "incremental") k = s[1] "/incremental/" s[3]
      else if (n >= 4 && s[3] == "incremental") k = s[1] "/" s[2] "/incremental/" s[4]
      if (k == "" || (only != "" && k !~ /\/incremental\//)) next
      t = $2 + 0; if ($1 == "f" && $3 + 0 > t) t = $3 + 0
      if (!(k in M) || t > M[k]) M[k] = t
      if ($1 != "d") B[k] += $4 }
    END { for (k in M) if (M[k] < cut && !((slot "/" k) in G)) printf "%d\t%d\t%s\n", M[k], B[k], k }' | sort -t "$TAB" -k1,1n |
    awk -F '\t' -v need="$3" '{ print; got += $2; if (need > 0 && got >= need) exit }'
}
# Inside slot_reap: remove the units listed in $2 from slot $1, each fingerprint first; print "<units> <bytes>" gone. The list
# was read before the lease was held, so a job since may have linked a directory, written .fab-keep, or refreshed a unit.
apply_units(){
  local S=$1 P=$2 AGE=${3:-0} MT SZ U FP N=0 B=0 RC=0 TOP FNOW UCUT DROPPED=0
  [ -d "$S" ] && [ ! -L "$S" ] && TOP=$(readlink -e -- "$S") || return 1
  [ -z "$(find "$S" -xdev -name .fab-keep -print -quit 2>/dev/null)" ] || return 77
  ! slot_is_base "$S" || return 78
  FNOW=$(date +%s 2>/dev/null || echo "$NOW")
  UCUT=$((FNOW - AGE)); [ "$UCUT" -ge $((NOW - AGE)) ] || UCUT=$((NOW - AGE))
  while IFS="$TAB" read -r MT SZ U; do
    case "$U" in ''|/*|*..*) continue;; esac
    [ -d "$S/$U" ] && [ "$(readlink -f -- "$S/$U")" = "$TOP/$U" ] || continue
    if [ "$AGE" -gt 0 ] && [ -n "$(find "$S/$U" -xdev \( -newermt "@$UCUT" -o -type f -newerat "@$UCUT" \) -print -quit 2>/dev/null)" ]; then
      continue
    fi
    if [ "$DROPPED" = 0 ]; then slot_drop_bytes; DROPPED=1; fi
    FP="$S/$U/fingerprint"
    if [ -e "$FP" ] || [ -L "$FP" ]; then
      if ! rm_tree "$FP"; then
        echo "target: failed to remove $FP; output kept" >&2
        RC=1; continue
      fi
    fi
    rm_tree "$S/$U" && { N=$((N + 1)); B=$((B + SZ)); }
  done < "$P"
  echo "$N $B"
  return "$RC"
}
# Sweep slot $1's units colder than $2 seconds, enough to free $3 bytes (0: all), holding its lease ($4 as units_of). Sets SN and SB to
# the units and bytes gone; 1 when the slot is kept (SW_WHY says why). A shared folder (<lease>.base) has no cold unit: a job reads
# it below its own layer, and overlayfs sets no atime there. Its use is its lease's time (slot_used), so it goes whole or not at all.
sweep_slot(){
  local D=$1 PLAN OUT RC=0
  SN=0; SB=0; SW_WHY=
  [ -z "${SWEEP_FAILED[$D]:-}" ] || return 1
  [ -d "$D" ] && [ ! -L "$D" ] && ! taken "$D" || return 1
  if slot_is_base "$D"; then SW_WHY="a shared folder, which goes whole when no job reads it"; return 1; fi
  if [ -n "$(find "$D" -xdev -name .fab-keep -print -quit 2>/dev/null)" ]; then SW_WHY=".fab-keep protected"; return 1; fi
  PLAN=$(mktemp) || return 1
  units_of "$D" "$2" "$3" "${4:-}" > "$PLAN"
  if [ -s "$PLAN" ]; then
    OUT=$(slot_reap "$D" apply_units "$D" "$PLAN" "$2") || RC=$?
    if [ "$RC" = 75 ]; then SW_WHY="a job holds its lease"; rm -f -- "$PLAN"; return 1; fi
    if [ "$RC" = 77 ]; then SW_WHY=".fab-keep protected"; rm -f -- "$PLAN"; return 1; fi
    if [ "$RC" = 78 ]; then SW_WHY="a shared folder, which goes whole when no job reads it"; rm -f -- "$PLAN"; return 1; fi
    if [ "$RC" != 0 ]; then
      SWEEP_FAILED[$D]=1
      FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target: failed to remove a fingerprint in $D"
    fi
    read -r SN SB <<< "${OUT##*$'\n'}"
    case "$SN:$SB" in *[!0-9:]*|:*|*:) SN=0; SB=0;; esac
    FREED_ALL=$((FREED_ALL + SB)); TGT_B=$((TGT_B + SB)); TGT_N=$((TGT_N + SN))
    [ "$SN" = 0 ] || { SWEPT_SLOT[$D]=1; took "$STEP" "$SB" "$D ($SN unit(s) of it)" "$BECAUSE"; }
    [ "$DRY" = 0 ] || DRY_UNITS[$D]=$((${DRY_UNITS[$D]:-0} + SB))
  fi
  rm -f -- "$PLAN"
}
# When slot $1 was last leased or released: the newest stamp of its lease records (node_runner writes the holder at the lease,
# .stamps and .bytes at the release; gc opens the lease and never writes it). What a job only read, or ran for an hour after
# its last write, says nothing in the slot itself.
slot_used(){
  local N=${1##*/} DIR=${1%/*}/.lease K S M=0; local -a names
  names=("$DIR/$N.0"); [ "$(slot_repo "$N")" = "$N" ] || names+=("$DIR/$N")
  for K in "${names[@]}"; do for S in "$K" "$K.bytes" "$K.stamps"; do
    [ -s "$S" ] || continue  # an empty lease names no holder: a lock gc made to take the slot or its trim room, or a try that found no slot
    S=$(stat -c %Y -- "$S" 2>/dev/null) || continue; [ "$S" -le "$M" ] || M=$S
  done; done
  echo "$M"
}
# Every warm slot as "<newest stamp>\t<bytes>\t<slot>" in $ROWS, and in $ROWS.order least recently used first, whatever its
# number: a job leases the slot closest to its commit (node_runner _ct_order), so a low number can lie idle for hours.
TOTAL=0; ROWS=
slot_rows(){
  local D MT SZ USED
  ROWS=$(mktemp) || return 1
  for D in "$T"/*; do
    [ -d "$D" ] && [ ! -L "$D" ] || continue
    MT=$(find "$D" -xdev -printf '%T@\n' 2>/dev/null | sort -n | tail -n 1); MT=${MT%.*}; MT=${MT:-0}
    USED=$(slot_used "$D"); [ "$USED" -le "$MT" ] || MT=$USED
    SZ=$(du -sbx -- "$D" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}
    TOTAL=$((TOTAL + SZ))
    printf '%s\t%s\t%s\n' "$MT" "$SZ" "$D" >> "$ROWS"
  done
  sort -t "$TAB" -k1,1n -k3,3r "$ROWS" > "$ROWS.order"
}
# A project whose jobs read a shared folder here (ci.shared_base: its slot has <lease>.base, which a reader touches) builds in no
# warm slot of its own: those unused for SHARED_IDLE_S go, in $T now, whatever is free. With the setting off no reader touches the folder.
SHARED_IDLE_S=1800
shared_rows(){
  local MT SZ D N K B SERVED SLOT_IDLE_S=$SHARED_IDLE_S REAP_CUT=$((NOW - SHARED_IDLE_S))
  local STEP=shared BECAUSE="its project's jobs read a shared folder here, and none took this one for $((SHARED_IDLE_S / 60)) minutes"
  while IFS="$TAB" read -r MT SZ D; do
    N=${D##*/}; K=$(held_repo "$N"); SERVED=0
    for B in "$H/target/.lease/$K".*.base; do
      B=${B%.base}; case "${B##*/"$K".}" in ''|*[!0-9]*) continue;; esac
      [ -f "$B.base" ] && [ "$(stat -c %Y -- "$B" 2>/dev/null || echo 0)" -gt "$REAP_CUT" ] && SERVED=1
    done
    [ "$K" != "$N" ] || N=$N.0
    if [ "$SERVED" = 1 ] && { [ "$T" != "$H/target" ] || [ ! -e "$T/.lease/$N.base" ]; } && reap_target "$MT" "$SZ" "$D"; then TOTAL=$((TOTAL - SZ))
    else printf '%s\t%s\t%s\n' "$MT" "$SZ" "$D" >&3; fi
  done < "$ROWS.order" 3> "$ROWS.left" && mv -f -- "$ROWS.left" "$ROWS.order"
}
trim_empty(){ slot_drop_bytes; rm_children "$1"; }
# The trim rooms of the warm-target root $T, then its slot rows (slot_rows).
trim_rows(){
  local Q SZ LEFT RC
  # Trim rooms (<target>/.trim/<slot>) hold only dead output once no job holds the slot: emptied under its lease; what a
  # lease keeps there counts toward the cap.
  for Q in "$T"/.trim/*; do
    [ -d "$Q" ] && [ ! -L "$Q" ] || continue
    [ -n "$(ls -A -- "$Q" 2>/dev/null)" ] || continue
    SZ=$(du -sbx -- "$Q" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}; RC=0
    slot_reap "$T/${Q##*/}" trim_empty "$Q" || RC=$?
    LEFT=$(du -sbx -- "$Q" 2>/dev/null | awk '{print $1}'); LEFT=${LEFT:-0}
    if [ "$RC" = 75 ]; then echo "  SKIP trim room $Q (a job holds its slot's lease)"; TOTAL=$((TOTAL + SZ))
    elif [ "$DRY:$RC" = 1:0 ] || [ -z "$(ls -A -- "$Q" 2>/dev/null)" ]; then echo "  reaped trim room $Q ($((SZ >> 30))G)"; FREED_ALL=$((FREED_ALL + SZ)); TGT_B=$((TGT_B + SZ)); TGT_N=$((TGT_N + 1)); took trim "$SZ" "$Q" "dead output of a slot no job holds"
    else
      TOTAL=$((TOTAL + LEFT)); [ "$SZ" -gt "$LEFT" ] && { FREED_ALL=$((FREED_ALL + SZ - LEFT)); TGT_B=$((TGT_B + SZ - LEFT)); }
      echo "  FAILED to empty trim room $Q: $((LEFT >> 30))G left"
      FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target: failed to empty trim room $Q"
    fi
  done
  slot_rows
}
# Hold $T's slot rows to the target cap, least recently used first, its lines starting with $1.
# SLOTS ($27, 0 is off): the warm slots job.target_slots_max lets a repo hold on this node. A slot numbered past them, which no
# job can lease, goes first, and the cap is then SLOTS times what each repo's fullest slot holds, never $5's figure: a node
# keeps the slots it is allowed, and only its fill line and a waiting job take from them.
cap_rows(){
  local PFX=$1 MT SZ D N CAP_GB=$CAP_GB
  if [ "$SLOTS" -gt 0 ]; then
    while IFS="$TAB" read -r MT SZ D; do
      N=${D##*/}; [ "$(held_repo "$N")" != "$N" ] && [ "${N##*.}" -ge "$SLOTS" ] || continue
      reap_target "$MT" "$SZ" "$D" && { TOTAL=$((TOTAL - SZ)); echo "$PFX: $D is past this node's $SLOTS slots (job.target_slots_max)"; }
    done < "$ROWS.order"
    CAP_GB=$(while IFS="$TAB" read -r MT SZ D; do [ ! -d "$D" ] || taken "$D" || printf '%s\t%s\n' "$(held_repo "$D")" "$SZ"; done < "$ROWS.order" |
      awk -F '\t' -v n="$SLOTS" '$2 > m[$1] {m[$1] = $2} END {for (k in m) s += m[k]; s = s * n / 1073741824; printf "%d\n", (s == int(s) ? s : int(s) + 1)}')
  fi
  local ROOM
  ROOM=$(df -Pk -- "$T" 2>/dev/null | awk -v pct="$SLOT_DISK_PCT" 'NR==2 && $2 ~ /^[0-9]+$/ { printf "%d\n", $2 * pct / 100 / 1048576 }')
  [ "${ROOM:-0}" -le 0 ] || [ "$CAP_GB" -le "$ROOM" ] || CAP_GB=$ROOM
  CAP=$((CAP_GB * 1073741824)); LIVE_B=0; WARM_B=0
  # Track which slots contributed: a lease may end before the unit sweep.
  declare -A LIVE_SLOTS=()
  # Which of them a JOB's lease holds, so a swept unit comes off the holder that actually kept it.
  declare -A LEASED_SLOTS=()
  if [ "$TOTAL" -gt "$CAP" ]; then
    STEP=cap; BECAUSE="$PFX: $((TOTAL >> 30))G over ${CAP_GB}G"
    echo "$PFX: $((TOTAL >> 30))G > ${CAP_GB}G: LRU-reaping idle targets"
    while IFS="$TAB" read -r MT SZ D; do
      [ "$TOTAL" -le "$CAP" ] && break
      if reap_target "$MT" "$SZ" "$D"; then TOTAL=$((TOTAL - SZ))
      else case "$KEPT_WHY" in
             # The two holders are counted apart because they are held by DIFFERENT settings and a reader
             # who sees one number reads it as running work. `leased` is a job's lease; `fresh` is a warm
             # folder kept only by GC_SLOT_IDLE_S (SLOT_IDLE_S), with no job in it at all.
             leased) LIVE_SLOTS[$D]=1; LEASED_SLOTS[$D]=1; LIVE_B=$((LIVE_B + SZ)) ;;
             fresh)  LIVE_SLOTS[$D]=1; WARM_B=$((WARM_B + SZ)) ;;
           esac; fi
    done < "$ROWS.order"
    if [ "$TOTAL" -gt "$CAP" ] && [ "$SWEEP_D" -gt 0 ]; then
      while IFS="$TAB" read -r MT SZ D; do
        [ "$TOTAL" -le "$CAP" ] && break
        [ -d "$D" ] || continue
        if ! sweep_slot "$D" "$((SWEEP_D * 86400))" "$((TOTAL - CAP))"; then
          [ -z "$SW_WHY" ] || echo "$PFX: sweep left $D ($SW_WHY)"
          continue
        fi
        [ "$SN" -gt 0 ] || continue
        echo "$PFX: swept $SN build output unit(s) older than ${SWEEP_D}d from $D ($((SB >> 30))G)"
        TOTAL=$((TOTAL - SB))
        if [ -n "${LIVE_SLOTS[$D]:-}" ]; then
          # A swept unit came out of whichever holder kept this slot, so it comes off that holder's count.
          if [ -n "${LEASED_SLOTS[$D]:-}" ]; then LIVE_B=$((LIVE_B - (SB < SZ ? SB : SZ)))
          else WARM_B=$((WARM_B - (SB < SZ ? SB : SZ))); fi
        fi
      done < "$ROWS.order"
    fi
    if [ "$TOTAL" -le "$CAP" ]; then echo "$PFX: now $((TOTAL >> 30))G within ${CAP_GB}G"
    elif [ $((TOTAL - LIVE_B - WARM_B)) -le "$CAP" ]; then
      echo "$PFX: now $((TOTAL >> 30))G STILL OVER ${CAP_GB}G: running jobs hold $((LIVE_B >> 30))G (leased within $IDLE_S s), warm folders used within $SLOT_IDLE_S s hold $((WARM_B >> 30))G, without them within"
    else echo "$PFX: now $((TOTAL >> 30))G STILL OVER ${CAP_GB}G"; fi
  else
    echo "$PFX: $((TOTAL >> 30))G within ${CAP_GB}G"
  fi
}
# A job was refused for this node's memory alone, and the warm slots kept in memory (<hot>/target-ram, ci.target_ram) that no job
# holds are part of it: as many go as it is short of, longest unused first, none used within a minute.
memory_slots(){
  local T="$H/target-ram" MT SZ D LEFT=$((RAM_SLOTS_MB * 1048576)) REAP_CUT=$((NOW - 60)) SLOT_IDLE_S=60
  local STEP=memory BECAUSE="a waiting job was short $RAM_SLOTS_MB MiB of RAM"
  [ -d "$T" ] && [ ! -L "$T" ] && slot_rows || return 0
  while IFS="$TAB" read -r MT SZ D; do
    [ "$LEFT" -gt 0 ] || break
    reap_target "$MT" "$SZ" "$D" && LEFT=$((LEFT - SZ))
  done < "$ROWS.order"
  rm -f -- "$ROWS" "$ROWS.order"
  echo "class target_ram: freed $TGT_B bytes in $TGT_N tree(s)"
}
if [ "$RAM_SLOTS_MB" -gt 0 ]; then
  memory_slots; echo "gc-sum: freed_bytes=$FREED_ALL store_bytes=-1"
  [ "$FAIL" = 0 ] || { echo "gc: $FAIL reap(s) FAILED: $FAIL_WHY"; exit 1; }
  exit 0
fi
if [ -d "$T" ] && { [ "$CAP_GB" -gt 0 ] || [ "$FILL_CAP" -gt 0 ]; }; then
  trim_rows || { echo "gc: 1 reap(s) FAILED: target: no temp file"; exit 1; }
fi
[ -z "$ROWS" ] || shared_rows
[ -z "$ROWS" ] || [ "$CAP_GB" -le 0 ] || cap_rows target-cap
# Keep the node's rendered disk policy ($23, fabd_node::apply_disk) synced before reading the overflow work volume so
# the first pass after a policy update sees it too.
CM_DOC="${23:-}"
if [ "$DRY" = 1 ] && [ -n "$CM_DOC" ]; then mkdir -p -- "$DRYT/state" && printf '%s\n' "$CM_DOC" > "$DRYT/state/disk.json"; FABD_STATE_ROOT="$DRYT/state"
elif [ -n "$CM_DOC" ] && [ "$(cat -- "$R/state/disk.json" 2>/dev/null)" != "$CM_DOC" ]; then
  if ! { mkdir -p -- "$R/state" && printf '%s\n' "$CM_DOC" > "$R/state/disk.json.$$" && mv -f -- "$R/state/disk.json.$$" "$R/state/disk.json"; }; then
    rm -f -- "$R/state/disk.json.$$"; echo "cold: could not keep the disk policy at $R/state/disk.json"
  fi
fi
# Overflow slots: a spilled land gate's warm slots beside its room on the overflow volume (<work volume>/fab-spill/.target,
# node_runner _ct_lease; the volume as _fab_work_vol reads it, the probe's work_disk_kb), slots and leases laid out as in
# $H/target. Nothing else frees them. They are held to the same target cap and GC_IDLE_S on a total of their own,
# never summed with the hot store's: reaping one frees nothing on the hot disk, so the fill pass and this pass's freed
# bytes (gc-sum, class target) read the hot store alone. Each goes as a hot slot does (reap_target, under its lease).
OV_T=; OV_WV=$(_fab_work_vol "$H" 2>/dev/null) && OV_T="${OV_WV#* }/fab-spill/.target"
if [ -n "$OV_T" ] && [ -d "$OV_T" ] && [ ! -L "$OV_T" ] && [ "$CAP_GB" -gt 0 ]; then
  HOT_KEPT=("$T" "$ROWS" "$TOTAL" "$FREED_ALL" "$TGT_B" "$TGT_N")
  T=$OV_T; ROWS=; TOTAL=0; TGT_B=0; TGT_N=0
  if trim_rows; then cap_rows overflow-target-cap
  else FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="overflow target: no temp file"; fi
  echo "class overflow_target: freed $TGT_B bytes in $TGT_N tree(s)"
  [ -z "$ROWS" ] || rm -f -- "$ROWS" "$ROWS.order"
  T=${HOT_KEPT[0]} ROWS=${HOT_KEPT[1]} TOTAL=${HOT_KEPT[2]} FREED_ALL=${HOT_KEPT[3]} TGT_B=${HOT_KEPT[4]} TGT_N=${HOT_KEPT[5]}
fi
# Overflow job rooms (<work volume>/fab-spill/<attempt>, SPILL_ROOM_SH): ended rooms left behind when _fab_room_rm
# failed (e.g. root-owned files from a container or an interrupted exit) stay on the overflow volume because hot/jobs
# skips links. Reap them by the same age rule, quarantine, unlock and docker reclaim as hot/jobs, never touching a
# running, claimed, kept or socket-retained room, and leaving FREED_ALL to the hot store alone.
SP_DIR="${OV_WV:+${OV_WV#* }/fab-spill}"
if [ -n "$SP_DIR" ] && [ -d "$SP_DIR" ] && [ ! -L "$SP_DIR" ]; then
  SP_FREED0=$FREED_ALL; SP_N=0
  for D in "$SP_DIR/"*; do
    [ -d "$D" ] && [ ! -L "$D" ] || continue
    BASE=${D##*/}
    room_held "$BASE" "$D" && continue
    ST=$(stat -c '%Y %d:%i' -- "$D" 2>/dev/null || echo "$NOW -"); MT=${ST%% *}
    ROOM_WHY=""
    room_due "$BASE" "$MT" || continue
    room_box_live "$BASE" && continue
    if reap_dir spill "$D" "${ST#* }"; then
      SP_N=$((SP_N + 1))
      if [ -L "$H/jobs/$BASE" ] && [ "$(readlink -- "$H/jobs/$BASE" 2>/dev/null)" = "$D" ]; then
        rm_one "$H/jobs/$BASE"
        took leftover 0 "hot/$BASE" "a link to an overflow room that is gone"
      fi
    fi
  done
  ROOM_WHY=""
  SP_B=$((FREED_ALL - SP_FREED0))
  FREED_ALL=$SP_FREED0
  [ "$SP_N" = 0 ] || echo "class overflow_rooms: freed $SP_B bytes in $SP_N tree(s)"
fi
# RAM-backed warm target slots (<hot>/target-ram, ci.target_ram): on a tmpfs of their own, so -xdev and df "$H"
# never see them. Inspect and reap idle unleased slots here under their own leases, both against a cap derived from
# target-ram's own tmpfs size minus one slot (6 GiB) and when the target-ram filesystem fill is at or above FILL_CAP
# (default 85%), never touching a live leased slot.
TRAM_T="$H/target-ram"
if [ -d "$TRAM_T" ] && [ ! -L "$TRAM_T" ]; then
  HOT_KEPT=("$T" "$ROWS" "$TOTAL" "$FREED_ALL" "$TGT_B" "$TGT_N" "$REAP_CUT" "$CAP_GB" "$SLOT_DISK_PCT" "$SLOTS")
  T=$TRAM_T; ROWS=; TOTAL=0; TGT_B=0; TGT_N=0
  if trim_rows; then
    shared_rows
    TRAM_SZ_GB=$(df -Pk -- "$TRAM_T" 2>/dev/null | awk 'NR==2 && $2 ~ /^[0-9]+$/ { printf "%d\n", int($2 / 1048576) }')
    if [ "${TRAM_SZ_GB:-0}" -gt 6 ]; then
      CAP_GB=$((TRAM_SZ_GB - 6)); SLOT_DISK_PCT=0; SLOTS=0
      cap_rows target-ram-cap
    fi
    TRAM_FILL=$FILL_CAP; [ "$TRAM_FILL" -gt 0 ] || TRAM_FILL=85
    tram_pct(){ df -Pk -- "$TRAM_T" 2>/dev/null | awk 'NR==2 && $3 ~ /^[0-9]+$/ && $4 ~ /^-?[0-9]+$/ && ($3 + $4) > 0 { p = $3 * 100 / ($3 + $4); printf "%d\n", (p == int(p) ? p : int(p) + 1); f = 1 } END { if (!f) print -1 }'; }
    TRAM_P=$(tram_pct)
    if [ "$TRAM_P" -ge "$TRAM_FILL" ]; then
      echo "target-ram-fill: $TRAM_T $TRAM_P% >= $TRAM_FILL%: reaping idle unleased slots"
      STEP=fill; BECAUSE="target-ram $TRAM_P% >= $TRAM_FILL%"
      while IFS="$TAB" read -r MT SZ D; do
        [ "$TRAM_P" -ge "$TRAM_FILL" ] || break
        [ -d "$D" ] || continue
        SZ=$(du -sbx -- "$D" 2>/dev/null | awk '{print $1}'); SZ=$((${SZ:-0} - ${DRY_UNITS[$D]:-0}))
        reap_target "$MT" "$SZ" "$D" && TRAM_P=$(tram_pct)
      done < "$ROWS.order"
      if [ "$TRAM_P" -ge "$TRAM_FILL" ] && [ "$SLOT_IDLE_S" -gt "$IDLE_S" ]; then
        REAP_CUT=$CUT
        while IFS="$TAB" read -r MT SZ D; do
          [ "$TRAM_P" -ge "$TRAM_FILL" ] || break
          [ -d "$D" ] || continue
          SZ=$(du -sbx -- "$D" 2>/dev/null | awk '{print $1}'); SZ=$((${SZ:-0} - ${DRY_UNITS[$D]:-0}))
          reap_target "$MT" "$SZ" "$D" && TRAM_P=$(tram_pct)
        done < "$ROWS.order"
      fi
      echo "target-ram-fill: $TRAM_T now $TRAM_P%"
    fi
  else FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="target-ram: no temp file"; fi
  echo "class target_ram: freed $TGT_B bytes in $TGT_N tree(s)"
  [ -z "$ROWS" ] || rm -f -- "$ROWS" "$ROWS.order"
  T=${HOT_KEPT[0]} ROWS=${HOT_KEPT[1]} TOTAL=${HOT_KEPT[2]} FREED_ALL=${HOT_KEPT[3]} TGT_B=${HOT_KEPT[4]} TGT_N=${HOT_KEPT[5]} REAP_CUT=${HOT_KEPT[6]} CAP_GB=${HOT_KEPT[7]} SLOT_DISK_PCT=${HOT_KEPT[8]} SLOTS=${HOT_KEPT[9]}
fi
BIND_ROOTS="${35:-}"; GC_NEVER="${36:-}"; BIND_ON="${37:-0}"
DKEEP="${14:-172800}"; DKEEP_MAX="${15:-604800}"
case "$DKEEP" in ''|*[!0-9]*) DKEEP=172800;; esac
case "$DKEEP_MAX" in ''|*[!0-9]*) DKEEP_MAX=604800;; esac
dk(){ timeout 60 docker "$@" 2>&1; }
# One label of an object, read by a program over its own label map: "=<value>", or nothing when it has none.
dk_label(){ local F=.Labels; [ "$1" != container ] || F=.Config.Labels
  dk "$1" inspect -f "{{range \$k, \$v := $F}}{{if eq \$k \"$3\"}}={{json \$v}}{{end}}{{end}}" "$2"; }
dk_unquote(){ local V=${1#=}; V=${V#\"}; echo "${V%\"}"; }
# Check the loop and its partitions by device number:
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
# The host directory of a removed bind volume (node.gc_docker_bind_roots), removed as root: docker makes such a directory and
# the files in it as root. argv: the directory, the roots, the paths gc never touches, the login's uid, every path another
# volume or container binds (each of these lists one a line), and "list" to say its size and remove nothing, "park" to rename it
# to argv[7], or "remove" once it is parked, with the name it had in argv[7]. Exit 3 names the loop devices on its files, which go first.
read -r -d '' BIND_PY <<'PY' || :
import fnmatch, os, pwd, re, stat, subprocess, sys, time
path, uid = sys.argv[1], int(sys.argv[4])
roots, never, others = ([l for l in sys.argv[i].split("\n") if l] for i in (2, 3, 5))
real = os.path.realpath
def under(a, b): return a == b or a.startswith(b.rstrip("/") + "/")
if not path.startswith("/") or path.startswith("//") or os.path.normpath(path) != path or path == "/":
    sys.exit("it is not an absolute, normal path")
if not os.path.isdir(path): sys.exit("it is not a directory")
if real(path) != path: sys.exit("a symlink leads to it, never followed")
home = pwd.getpwuid(uid).pw_dir
roots = [r for r in map(real, roots) if not re.fullmatch(r"/|/root|/home(/[^/]+)?", r) and not under(real(home), r)]
if any(under(r, path) for r in roots): sys.exit("it is the bind root itself")
if not any(under(path, r) for r in roots): sys.exit("outside every node.gc_docker_bind_roots root")
# A never pattern reads as a shell case does, here as in node_gc_classes.rs: a * matches across a slash. It covers the
# directory when it matches it or one above it, or when a start of it matches the directory and its slash, so that the rest
# can name something inside.
def never_covers(form, path):
    form, inside = form.rstrip("/"), path + "/"
    if fnmatch.fnmatchcase(inside, form + "/*") or under(form, path): return True
    return any(fnmatch.fnmatchcase(inside, form[:n]) for n in range(1, len(form) + 1))
for entry in never:
    full = home + entry[1:] if entry == "~" or entry.startswith("~/") else entry
    for form in (full.rstrip("/"), os.path.normpath(full), real(full)):
        if never_covers(form, path): sys.exit("node.gc_never covers it")
# Its own name and, parked or about to be, the other one: a bind of either holds it.
for other in others:
    if not other.startswith("/"): continue
    o = real(other)
    # A bind of a directory above the root (a host-wide mount) shares every bed and holds none.
    for bound in filter(None, (path, sys.argv[7])):
        if under(o, bound) or under(bound, o) and any(under(o, r) for r in roots if under(bound, r)): sys.exit("%s is still bound" % other)
with open("/proc/self/mountinfo") as table:
    for line in table:
        at = re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), line.split()[4])
        if under(at, path): sys.exit("%s is a mountpoint" % at)
# The directory and all in it, by device and inode: a process inside a container names them by other paths.
def inodes(top):
    yield top
    for at, dirs, names in os.walk(top, onerror=lambda e: sys.exit("what is in it is unread: %s" % e)):
        for name in dirs + names: yield os.path.join(at, name)
held_here = {(st.st_dev, st.st_ino) for st in map(os.lstat, inodes(path))}
for pid in filter(str.isdigit, os.listdir("/proc")):
    base = "/proc/%s/" % pid
    if int(pid) == os.getpid(): continue
    try:
        for link in ["cwd", "root"] + ["fd/" + fd for fd in os.listdir(base + "fd")]:
            # One that closed meanwhile says nothing of the others.
            try: st = os.stat(base + link)
            except (FileNotFoundError, ProcessLookupError): continue
            if (st.st_dev, st.st_ino) in held_here: sys.exit("process %s has it open" % pid)
        with open(base + "maps") as maps:
            for line in maps:
                _, _, _, dev, ino = line.split()[:5]
                major, minor = (int(n, 16) for n in dev.split(":"))
                if (os.makedev(major, minor), int(ino)) in held_here: sys.exit("process %s has it mapped" % pid)
    except (FileNotFoundError, ProcessLookupError): continue
    except PermissionError:
        # Root reads every process: a refusal to it is no answer.
        if os.geteuid() == 0: sys.exit("what process %s has open is unread" % pid)
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
def mount(fd):
    with open("/proc/self/fdinfo/%d" % fd) as info:
        return next(l.split()[1] for l in info if l.startswith("mnt_id:"))
def files(fd):
    for name in os.listdir(fd):
        st = os.stat(name, dir_fd=fd, follow_symlinks=False)
        if stat.S_ISDIR(st.st_mode):
            sub = os.open(name, flags, dir_fd=fd)
            try:
                if mount(sub) != top: sys.exit("removal stopped: %s is on another mount" % name)
                yield from files(sub)
            finally: os.close(sub)
        elif stat.S_ISREG(st.st_mode): yield st
def purge(fd):
    for name in os.listdir(fd):
        if stat.S_ISDIR(os.stat(name, dir_fd=fd, follow_symlinks=False).st_mode):
            sub = os.open(name, flags, dir_fd=fd)
            try:
                if mount(sub) != top: sys.exit("removal stopped: %s is on another mount" % name)
                purge(sub)
            finally: os.close(sub)
            os.rmdir(name, dir_fd=fd)
        else: os.unlink(name, dir_fd=fd)
def loops_on(mine):
    if not mine: return []
    held = subprocess.run(["losetup", "-lnO", "NAME,BACK-MAJ:MIN,BACK-INO"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, text=True)
    loops = [l.split() for l in held.stdout.splitlines() if l.strip()]
    if held.returncode or any(len(l) != 3 for l in loops): sys.exit("loop devices unread")
    return [(l[0].rsplit("/", 1)[-1], l[1], l[2]) for l in loops if (l[1], l[2]) in mine]
try:
    # Each component is opened under the one before it, no link followed: nothing swapped in above the directory leads away.
    up, fd = -1, os.open("/", flags)
    for part in path[1:].split("/"):
        if up >= 0: os.close(up)
        up, fd = fd, os.open(part, flags, dir_fd=fd)
    top = mount(fd)
    if mount(up) != top: sys.exit("it is a mountpoint")
    if sys.argv[6] == "list":
        found = list(files(fd))
        mt = max([st.st_mtime for st in found] or [os.fstat(fd).st_mtime])
        try: when = time.strftime("%Y-%m-%d", time.gmtime(mt))
        except (OSError, OverflowError, ValueError): when = "unknown"
        held = loops_on({("%d:%d" % (os.major(st.st_dev), os.minor(st.st_dev)), str(st.st_ino)) for st in found})
        print("%.1fG, last written %s%s" % (sum(st.st_blocks for st in found) * 512 / 2**30, when,
              ", loop devices " + " ".join("/dev/" + l[0] for l in held) if held else ""))
        sys.exit(0)
    if sys.argv[6] == "park":
        os.rename(os.path.basename(path), os.path.basename(sys.argv[7]), src_dir_fd=up, dst_dir_fd=up)
        sys.exit(0)
    held = loops_on({("%d:%d" % (os.major(st.st_dev), os.minor(st.st_dev)), str(st.st_ino)) for st in files(fd)})
    if held:
        # Each with the file that made it ours: the caller detaches it only while it still names that one.
        print("\n".join(" ".join(l) for l in held))
        sys.exit(3)
    purge(fd)
    os.rmdir(os.path.basename(path), dir_fd=up)
except (OSError, RecursionError) as exc: sys.exit("removal stopped: %s" % exc)
PY
# Detaches the loop device of the sysfs directory $1 if it still reads the backing file $2 and nothing uses it. $3: why.
# $4: the device:inode and file number it must still name, asked last: its number may have gone to another file.
dk_detach(){
  local DEV=/dev/${1##*/}
  if ! dk_loop_idle "$1" || [ "$(cat "$1/loop/backing_file" 2>/dev/null)" != "$2" ]; then
    echo "class docker: left $DEV (held, mounted or no longer confirmed idle; volume $SHORT)"; return 1
  elif [ -n "${4:-}" ] && ! (set -o pipefail; sudo -n losetup -lnO NAME,BACK-MAJ:MIN,BACK-INO 2>/dev/null | awk -v d="$DEV" -v f="$4" '$1 == d { n++; same = ($2 " " $3 == f) } END { exit !(n == 1 && same) }'); then
    echo "class docker: left $DEV (it names another file now, or that is unread; volume $SHORT)"; return 1
  elif sudo -n losetup -d "$DEV" 2>/dev/null; then echo "class docker: detached $DEV ($3)"
  else echo "class docker: left $DEV (sudo -n losetup -d refused; $3)"; return 1; fi
}
# Every host path a volume but $1 (empty once it is removed: a new job may have taken its name) or a container here binds, one a line. One that ended between two calls fails the read, so it is
# asked again.
dk_binds(){
  local V C TRY
  for TRY in 1 2 3; do
    V=$(dk volume ls -q) && { V=$(grep -vxF -- "$1" <<< "$V"); [ -z "$V" ] || V=$(dk volume inspect -f '{{index .Options "device"}}' $V); } &&
      C=$(dk ps -aq --no-trunc) && { [ -z "$C" ] || C=$(dk container inspect -f '{{range .Mounts}}{{println .Source}}{{end}}' $C); } &&
      { printf '%s\n' "$V" "$C"; return 0; }
  done
  return 1
}
# docker volume rm leaves the host directory a volume binds, and its files. A job that wants it gone with the volume labels
# the volume fab.bind-path=<the directory>. $1: that label. $2: the removed volume's driver|o|device. One left is told and
# is no failure: the label went with the volume, so no later pass sees it. $3 list: the volume still stands, and BIND_DIR says
# what would go, or it fails and says nothing.
bind_dir(){
  local DIR=$1 O WHY OTHERS OUT RC TRY LOOP PAIR LOOPS PARK
  O=${2#*|}; O=${O%%|*}
  if [ -z "$BIND_ROOTS" ]; then WHY="node.gc_docker_bind_roots is empty"
  elif [[ "$2" != local\|* || ",$O," != *,bind,* || "${2##*|}" != "$1" ]]; then WHY="the volume did not bind it"
  elif [[ "$1" == */ || "$1" == *[[:space:]]* ]]; then WHY="it is not an absolute, normal path"
  elif [ "$3" != list ] && [ "$BIND_ON" != 1 ]; then WHY="node.gc_docker_bind_dirs is off"
  elif ! OTHERS=$(dk_binds "${3:+$ID}"); then WHY="what else binds it is unread"
  elif [ "$3" = list ]; then
    OUT=$(bind_py "$DIR" list 2>&1); RC=$?
    [ "$RC" != 0 ] || { BIND_DIR="$DIR (${OUT##*$'\n'})"; return 0; }
    WHY=${OUT##*$'\n'}; WHY=${WHY:-sudo -n python3 ended $RC}
  else
    # Parked under another name first, so no new job can bind it; whoever bound it before that shows in the read after it.
    PARK=${DIR%/*}/.fab-gc.${DIR##*/}
    OUT=$(bind_py "$DIR" park "$PARK" 2>&1); RC=$?
    if [ "$RC" = 0 ]; then
      for TRY in 1 2 3 4 5; do
        OTHERS=$(dk_binds "") || { RC=1; OUT="what else binds it is unread"; break; }
        OUT=$(bind_py "$PARK" remove "$DIR" 2>&1); RC=$?
        [ "$RC" != 0 ] || { echo "class docker: removed bind dir $DIR (volume $SHORT)"; return 0; }
        [ "$RC" = 3 ] && [ "$TRY" != 5 ] || break
        LOOPS=$OUT
        # All or none: one in use keeps the directory, so the others stay with it.
        while read -r LOOP PAIR; do dk_loop_idle "${FAB_GC_SYSFS:-/sys}/block/$LOOP" || break 2; done <<< "$LOOPS"
        while read -r LOOP PAIR; do
          LOOP="${FAB_GC_SYSFS:-/sys}/block/$LOOP"
          dk_detach "$LOOP" "$(cat "$LOOP/loop/backing_file" 2>/dev/null)" "its file is in the bind dir of volume $SHORT" "$PAIR"
        done <<< "$LOOPS"
        # The kernel may free a loop device a moment after losetup -d returns.
        sleep 0.5
      done
      [ "$RC" != 3 ] || OUT="$(cut -d' ' -f1 <<< "$OUT" | paste -sd, -) still on a file in it"
      sudo -n mv -nT -- "$PARK" "$DIR" 2>/dev/null
      [ ! -e "$PARK" ] || OUT="${OUT##*$'\n'}; it is now $PARK"
    fi
    WHY=${OUT##*$'\n'}; WHY=${WHY:-sudo -n python3 ended $RC}
  fi
  BIND_WHY=$WHY
  [ -z "$3" ] || return 1
  echo "class docker: left bind dir ${DIR:0:200} (volume $SHORT: ${WHY:0:200})"
}
# $1: the directory. $2: list, park or remove. $3: its other name.
bind_py(){ timeout 600 sudo -n python3 -I -c "$BIND_PY" "$1" "$BIND_ROOTS" "$DROOT"$'\n'"$GC_NEVER" "$ME_U" "$OTHERS" "$2" "${3:-}"; }
dk_judge(){
  local X ANON= KIND=$1 ID=$2 ATT ROOT BORN END M K UNTIL=0 NOTE="" HELD OUT MP="" BIND="" SPEC="" BIND_DIR="" BIND_WHY="" F B SHORT=${2:0:12}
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
    # A container the dry run took holds nothing any more; ps gives the short id.
    [ "$DRY" = 0 ] || HELD=$(for X in $HELD; do taken "container:${X:0:12}" || echo "$X"; done)
    [ -z "$HELD" ] || { echo "class docker: left $KIND $SHORT ($ATT: held by container ${HELD:0:12})"; return 0; }
  fi
  if [ "$KIND" = volume ]; then
    MP=$(dk volume inspect -f '{{.Mountpoint}}' "$ID") || MP=
    BIND=$(dk_label volume "$ID" fab.bind-path) && SPEC=$(dk volume inspect -f '{{.Driver}}|{{index .Options "o"}}|{{index .Options "device"}}' "$ID") ||
      { echo "class docker: left volume $SHORT ($ATT: what it binds is unread)"; return 0; }
    BIND=$(dk_unquote "$BIND")
    if [ -n "$BIND" ]; then
      if bind_dir "$BIND" "$SPEC" list; then
        [ "$BIND_ON" = 1 ] ||
        { echo "class docker: would remove volume $ID and its bind dir $BIND_DIR; its job $ATT is over $((NOW - END))s; node.gc_docker_bind_dirs is off, neither removed"; return 0; }
      else case "$BIND_WHY" in
        "node.gc_docker_bind_roots is empty"|"the volume did not bind it"|"outside every node.gc_docker_bind_roots root"|"it is the bind root itself"|"node.gc_never covers it"|"a symlink leads to it, never followed"|"it is not an absolute, normal path"|"it is not a directory"|*" is still bound") ;;
        *) echo "class docker: left volume $SHORT ($ATT: its bind dir stays: ${BIND_WHY:0:200})"; return 0;;
      esac; fi
    fi
  fi
  # -v: the volumes docker made for this container alone go with it. They carry no label, so no later pass can know them,
  # and a node kept hundreds. Docker leaves a volume that was given by name or id, and one another container holds.
  # They are named here, before they go: it is the one record of them.
  if [ "$KIND" = container ]; then
    for X in $(dk container inspect -f '{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}} {{end}}{{end}}' "$ID"); do
      if [[ "$X" =~ ^[0-9a-f]{64}$ ]]; then ANON="$ANON ${X:0:12}"; fi
    done
    [ -z "$ANON" ] || ANON=" with its nameless volume(s)$ANON"
  fi
  if [ "$DRY" = 1 ]; then
    goes "$KIND:$SHORT"; DN=$((DN + 1)); took docker 0 "$KIND $SHORT$ANON" "its job $ATT is over${BIND_DIR:+, with its bind dir $BIND_DIR}"; return 0
  fi
  case "$KIND" in container) OUT=$(dk rm -f -v "$ID");; *) OUT=$(dk "$KIND" rm "$ID");; esac || {
    case "$OUT" in
      *"volume is in use"*|*"has active endpoints"*) echo "class docker: left $KIND $SHORT ($ATT: in use at removal)"; return 0;;
      *"No such"*|*"not found"*) return 0;;
    esac
    OUT=${OUT%%$'\n'*}; echo "class docker: FAILED to remove $KIND $SHORT ($ATT: ${OUT:0:200})"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="docker: failed to remove $KIND $SHORT"
    return 0
  }
  echo "class docker: removed $KIND $SHORT ($ATT over $((NOW - END))s$NOTE)"; DN=$((DN + 1)); took docker 0 "$KIND $SHORT$ANON" "its job $ATT is over"
  [ "$KIND" = volume ] || return 0
  # A loop device on an image file in the volume outlives it, and its unlinked file keeps its blocks. Only a loop whose
  # backing file this removal deleted, and that nothing mounts, is detached.
  for F in "${FAB_GC_SYSFS:-/sys}"/block/loop*/loop/backing_file; do
    [ -r "$F" ] && read -r B < "$F" 2>/dev/null || continue
    case "$B" in "${MP:-/dev/null}/"*" (deleted)") ;; *) continue;; esac
    dk_detach "${F%/loop/backing_file}" "$B" "its file went with volume $SHORT"
  done
  if [ -n "$BIND" ]; then
    if [ "$BIND_ON" = 1 ]; then bind_dir "$BIND" "$SPEC" ""
    else
      BIND=${BIND%/}; BIND_WHY=${BIND_WHY:-node.gc_docker_bind_dirs is off}
      echo "class docker: left bind dir ${BIND:0:200} (volume $SHORT: ${BIND_WHY:0:200})"
    fi
  fi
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
mark slots
[ "$DGC" != 1 ] || docker_gc
mark docker
C="$H/cache"; CCAP=$((CACHE_CAP_GB * 1073741824)); ENT=; CROWS=; CTOT=0; CACHE_B=0; CACHE_N=0
# Read entries once a pass, least recently used first. Check live jobs just before eviction, not before this walk.
cache_rows(){
  [ -z "$CROWS" ] || return 0
  ENT=$(mktemp) && CROWS=$(mktemp) || { echo "gc: 1 reap(s) FAILED: cache: no temp file"; exit 1; }
  for RD in "$C"/* "$C"/.[!.]*; do
    [ -d "$RD" ] && [ ! -L "$RD" ] || continue
    RK=0; [ -e "$RD/.fab-keep" ] || [ -L "$RD/.fab-keep" ] && RK=1
    for NM in "$RD"/* "$RD"/.[!.]*; do
      [ -e "$NM" ] || [ -L "$NM" ] || continue
      case "${NM##*/}" in .fab-keep|*.lock|.fab-aside.*|.fab-link.*) continue;; esac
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
}
# $30, node.gc_cache_hold: <name>|<seconds> lines. An entry of a folder so named (<repo>/<name>), used within its seconds, is
# in use to the cap and to a disk short of room: a standing job's builds outlive the time between two of its runs. A disk short
# of room moves it to the overflow volume (held_moves); only `cache_evict floor`, the pass's last step with less free than the
# placement floor, removes one, when that volume did not take it.
declare -A HOLD=()
while IFS='|' read -r HOLD_N HOLD_S; do case "$HOLD_S" in ''|*[!0-9]*) ;; *) HOLD[$HOLD_N]=$HOLD_S;; esac; done <<< "${30:-}"
under_floor(){ [ "$FLOOR_MB" -gt 0 ] && df -Pk -- "$H" 2>/dev/null | awk -v f="$FLOOR_MB" 'NR==2 && $4 ~ /^[0-9]+$/ { u = ($4 < f * 1024) } END { exit !u }'; }
# One pass over the worktrees: the newest alternates naming each mirror, and the mirrors a live attempt's worktree names
# along with each repo's oldest live attempt start (CM_LIVE_SINCE).
declare -A CM_ALT=() CM_LIVE=() CM_BOUND=() CM_LIVE_SINCE=()
att_start(){ local F
  for F in "$L/$1.pid" "$R/claims/$1" "$L/$1.mpid" "$L/$1.spec"; do
    [ -e "$F" ] || continue
    stat -c %Y -- "$F" 2>/dev/null && return 0
  done
  echo 0; }
cm_scan(){ local CM_A CM_J CM_K CM_T CM_LINE CM_ST
  CM_ALT=(); CM_LIVE=(); CM_BOUND=(); CM_LIVE_SINCE=()
  for CM_A in "$R"/hot/jobs/*/wt/.git/objects/info/alternates; do
    [ -f "$CM_A" ] || continue
    CM_J=${CM_A#"$R/hot/jobs/"}; CM_J=${CM_J%%/*}
    CM_T=$(stat -c %Y -- "$CM_A" 2>/dev/null) || CM_T=$NOW
    while IFS= read -r CM_LINE; do
      case "$CM_LINE" in */mirrors/*.git/objects) ;; *) continue;; esac
      CM_K=${CM_LINE%.git/objects}; CM_K=${CM_K##*/}
      [ "${CM_ALT[$CM_K]:-0}" -ge "$CM_T" ] || CM_ALT[$CM_K]=$CM_T
      if att_live "$CM_J"; then
        CM_LIVE[$CM_K]=1; CM_BOUND[$CM_J]=1
        CM_ST=$(att_start "$CM_J")
        case "$CM_ST" in ''|*[!0-9]*) CM_ST=0;; esac
        if [ -z "${CM_LIVE_SINCE[$CM_K]:-}" ] || [ "$CM_ST" -lt "${CM_LIVE_SINCE[$CM_K]}" ]; then CM_LIVE_SINCE[$CM_K]=$CM_ST; fi
      fi
    done < <(_fab_read "$CM_A" "$R/hot/jobs/$CM_J")
  done; }
# Read what a live job may use, into the caller's LIVE_SINCE (the start of the oldest live job no mirror names), beside
# CM_LIVE and CM_LIVE_SINCE for the repos the others' worktrees name.
cache_live(){
  local A K S ST
  LIVE_SINCE=
  cm_scan
  # An explicit workdir or no tip skips the Git checkout, not FAB_CACHE_HOME. For a running attempt
  # we cannot bind to a mirror, keep the node-wide use window. Only att_live decides whether a claim
  # without a payload pid is still starting (grace or monitor) or has expired.
  for A in "$R"/claims/* "$L"/*.spec; do
    [ -e "$A" ] || continue
    K=${A##*/}; K=${K%.spec}
    [ -z "$K" ] && continue
    [ -z "${CM_BOUND[$K]:-}" ] || continue
    att_live "$K" || continue
    S=$A; [ -e "$L/$K.pid" ] && S="$L/$K.pid"
    ST=$(stat -c %Y -- "$S" 2>/dev/null) || ST=0
    if [ -z "$LIVE_SINCE" ] || [ "$ST" -lt "$LIVE_SINCE" ]; then LIVE_SINCE=$ST; fi
  done
}
# Whether entry $E (last use $LU, $SZ bytes, .fab-keep $KP) stays in $MODE, counted under why it does; 1 when a pass may take it.
# Its lock is read apart.
cache_keeps(){ local CP="$C/$E" A
  if [ "$KP" = 1 ]; then KN_KEEP=$((KN_KEEP + 1)); KB_KEEP=$((KB_KEEP + SZ)); return 0; fi
  if [ "$MODE" = fill ] && [ -n "${CM_LIVE[${E%%/*}]:-}" ]; then KN_REPO=$((KN_REPO + 1)); KB_REPO=$((KB_REPO + SZ)); return 0; fi
  if [ "$MODE" = cap ] && [ -n "${CM_LIVE_SINCE[${E%%/*}]:-}" ] && [ "$LU" -ge $((CM_LIVE_SINCE[${E%%/*}] - 3600)) ]; then KN_REPO=$((KN_REPO + 1)); KB_REPO=$((KB_REPO + SZ)); return 0; fi
  if [ -n "${HELD_USED[${CP#"$C"/}]:-}${HELD_USED[${E%/*}]:-}" ] || { [ -n "$LIVE_SINCE" ] && [ "$LU" -ge $((LIVE_SINCE - 3600)) ]; }; then KN_LIVE=$((KN_LIVE + 1)); KB_LIVE=$((KB_LIVE + SZ)); return 0; fi
  A=${E#*/}; A=${HOLD[${A%%/*}]:-}
  if [ -n "$A" ] && [ -z "$FLOOR" ] && [ "$LU" -gt $((NOW - A)) ]; then KN_HELD=$((KN_HELD + 1)); KB_HELD=$((KB_HELD + SZ)); return 0; fi
  if [ "$LU" -gt "$CUT" ]; then KN_IDLE=$((KN_IDLE + 1)); KB_IDLE=$((KB_IDLE + SZ)); return 0; fi
  return 1; }
# The entries of $1 a cap pass may take now, into $2, their bytes into CWEIGH; the rest are counted as kept.
cache_weigh(){ local LU SZ KP E CP
  CWEIGH=0
  while IFS="$TAB" read -r LU SZ KP E; do
    CP="$C/$E"
    [ -e "$CP" ] && ! taken "$CP" && ! taken "${CP%/*}" && [ ! -L "$CP" ] && [ ! -L "${CP%/*}" ] || continue
    ! cache_keeps || continue
    if [ -f "$CP.lock" ] && [ ! -L "$CP.lock" ] && ! ( exec 6<"$CP.lock" && flock -n 6 ); then KN_LOCK=$((KN_LOCK + 1)); KB_LOCK=$((KB_LOCK + SZ)); continue; fi
    CWEIGH=$((CWEIGH + SZ)); printf '%s\t%s\t%s\t%s\n' "$LU" "$SZ" "$KP" "$E"
  done < "$1" > "$2"
}
# Is the hot store's disk short of room as the cap starts: at or over its fill line as fill_now reads it, under the placement
# floor, or with less free than the $1 MiB a waiting job asks? An unreadable df reads as short.
disk_short(){ df -Pk -- "$H" 2>/dev/null | awk -v fill="$FILL_CAP" -v floor_mb="$FLOOR_MB" -v waiter="${1:-0}" '
  NR==2 && $3 ~ /^[0-9]+$/ && $4 ~ /^-?[0-9]+$/ && (t = $3 + $4) > 0 {
    p = $3 * 100 / t; p = p == int(p) ? p : int(p) + 1; e = fill
    if (floor_mb > 0) { e = int((t - floor_mb * 1024) * 100 / t); if (e < 1) e = 1; if (e > fill) e = fill }
    roomy = !((fill > 0 && p >= e) || $4 < floor_mb * 1024 || $4 < waiter * 1024) }
  END { exit roomy }'; }
# Evict idle cache entries least recently used first: $1 cap until what the cap weighs is within it (CWEIGH: with CAP_ALL the
# whole cache; else only what a pass could take, for bytes it may not take cannot be brought under by taking others'); $1 fill while the hot store
# is under pressure (fill_now: its fill line, the placement floor or a waiting job). The live-job keep is per repo whenever
# cm_scan binds a live attempt's worktree to its mirror (a spilled room is linked at its hot/jobs path), for a job binds
# only its own repo's cache: under fill every entry of a repo with a live job stays (CM_LIVE); under cap only entries of
# that repo used since its oldest live job started less an hour (CM_LIVE_SINCE) stay, so a long-running job of one repo
# neither freezes other repos' caches nor holds its own repo's older stale entries. Unbound live jobs still keep via
# node-wide LIVE_SINCE.
cache_evict(){
  local MODE=$1 PFX="  " LU SZ KP E CP LK RC LIVE_SINCE= FLOOR= ROWS_IN="${2:-$CROWS}"
  if [ "$MODE" = floor ]; then FLOOR=1; MODE=fill; fi
  [ "$MODE" != fill ] || PFX="fill: cache "
  cache_live "$MODE"
  KN_KEEP=0; KB_KEEP=0; KN_LIVE=0; KB_LIVE=0; KN_IDLE=0; KB_IDLE=0; KN_LOCK=0; KB_LOCK=0; KN_REPO=0; KB_REPO=0; KN_HELD=0; KB_HELD=0
  CWEIGH=$CTOT
  if [ "$MODE" = cap ] && [ "$CAP_ALL" != 1 ]; then cache_weigh "$ROWS_IN" "$CROWS.may"; ROWS_IN="$CROWS.may"; fi
  while IFS="$TAB" read -r LU SZ KP E; do
    if [ "$MODE" = cap ]; then [ "$CWEIGH" -le "$CCAP" ] && break; elif [ -n "$FLOOR" ]; then under_floor || break; else pressure || break; fi
    CP="$C/$E"
    [ -e "$CP" ] || [ -L "$CP" ] || continue
    ! taken "$CP" && ! taken "${CP%/*}" || continue
    [ ! -L "$CP" ] && [ ! -L "${CP%/*}" ] || continue  # its folder moved to the overflow volume in this pass
    ! cache_keeps || continue
    LK="$CP.lock"; RC=0
    if [ -f "$LK" ] && [ ! -L "$LK" ]; then
      ( exec 6<"$LK" || exit 1; flock -n 6 || exit 75; rm_inside "$C" "$E" ) || RC=$?
    else rm_inside "$C" "$E" || RC=$?; fi
    if [ "$RC" = 75 ]; then KN_LOCK=$((KN_LOCK + 1)); KB_LOCK=$((KB_LOCK + SZ)); [ "$CAP_ALL" = 1 ] || CWEIGH=$((CWEIGH - SZ))
    elif gone "$CP"; then
      CWEIGH=$((CWEIGH - SZ)); CTOT=$((CTOT - SZ)); FREED_ALL=$((FREED_ALL + SZ)); CACHE_B=$((CACHE_B + SZ)); CACHE_N=$((CACHE_N + 1))
      took "$STEP" "$SZ" "$CP" "$BECAUSE"
      echo "  evicted $CP ($((SZ >> 20))M)"
      [ "$MODE" = cap ] || read -r P EFF GAP_KIB RAM_KIB <<< "$(fill_now)"
    else echo "  FAILED to evict $CP: still present (modeled total unchanged)"; FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="cache: failed to evict $CP"; fi
  done < "$ROWS_IN"
  [ "$KN_KEEP" = 0 ] || echo "${PFX}kept $KN_KEEP entr(ies) ($((KB_KEEP >> 30))G): .fab-keep protected"
  [ "$KN_REPO" = 0 ] || echo "${PFX}kept $KN_REPO entr(ies) ($((KB_REPO >> 30))G): a live job of its repo runs"
  [ "$KN_LIVE" = 0 ] || echo "${PFX}kept $KN_LIVE entr(ies) ($((KB_LIVE >> 30))G): a live job may use it"
  [ "$KN_IDLE" = 0 ] || echo "${PFX}kept $KN_IDLE entr(ies) ($((KB_IDLE >> 30))G): used within ${IDLE_S}s"
  [ "$KN_HELD" = 0 ] || echo "${PFX}kept $KN_HELD entr(ies) ($((KB_HELD >> 30))G): node.gc_cache_hold names them, used within its hours"
  [ "$KN_LOCK" = 0 ] || echo "${PFX}kept $KN_LOCK entr(ies) ($((KB_LOCK >> 30))G): its lock is held"
}
# Held folders on the overflow volume. A folder node.gc_cache_hold names and used within its hours is what the
# next run of a standing job builds on, so a hot store short of room moves it. It goes whole to $CV/<repo>/<name>
# (_fab_cache_vol), leaving a link at its hot path: the job (whose sandbox binds $CV/<repo>) and what fills the
# folder from outside the job go on by the same name. Cargo names a workspace by the path its links lead to:
# moved, a folder of build output stays warm whole, and one of source trees costs its own crates one more compile
# (measured), so the largest folder goes first and the rest only while room is short. $31: the MiB that volume
# keeps free (placement.disk_overflow_keep_gb/_keeps); empty when it is not lent now, and then none moves. The
# copy is proven file by file, then swapped in under the repo's home lock, only if no live job may use the folder,
# none of its .lock files is held and nothing in it changed since. Until the link stands the source is whole at
# its name, or beside it as .fab-aside.<name> for the moment between two renames; held_recover gives that back.
HELD_KEEP_MB="${31:-}"; case "$HELD_KEEP_MB" in *[!0-9]*) HELD_KEEP_MB=;; esac
CV=$(_fab_cache_vol "$H" "$R" 2>/dev/null) || CV=
HMV_B=0; HMV_N=0
declare -A HELD_USED=()  # folders the swap found in use: cache_evict floor leaves them too
held_part(){ echo "$CV/$1.${2%%/*}.${2#*/}"; }
# What a pass cut short left: a source set aside goes back unless the link stands in its place; half copies and copies already
# given up go; and so does a link whose volume is gone, or no job could make the folder again.
held_recover(){
  local A S
  for A in "$C"/*/.fab-link.*; do [ ! -L "${A%/*}" ] && [ -L "$A" ] && rm_one "$A" && took leftover 0 "$A" "left by a pass that was cut short"; done
  for S in "$C"/*/*; do
    [ ! -L "${S%/*}" ] && [ -L "$S" ] && [ ! -e "$S" ] || continue
    case "$(readlink -- "$S")" in /*/fab-spill/.cache/*) rm_one "$S"; took leftover 0 "$S" "a link to a copy that is gone"; echo "held: dropped the link $S: its copy on the overflow volume is gone";; esac
  done
  for A in "$C"/*/.fab-aside.*; do
    [ ! -L "${A%/*}" ] && [ -d "$A" ] && [ ! -L "$A" ] || continue
    S="${A%/*}/${A##*/.fab-aside.}"
    if [ ! -e "$S" ] && [ ! -L "$S" ]; then 
      if [ "$DRY" = 1 ]; then took moved 0 "${S#"$H/"}" "its move was cut short: it goes back, and may move again in the same pass"
      else mv --no-copy -nT -- "$A" "$S" && echo "held: restored $S after an interrupted move"; fi
    else rm_left "$A"; fi
  done
  [ -n "$CV" ] && [ -d "$CV" ] && [ ! -L "$CV" ] || return 0
  for A in "$CV"/.part.* "$CV"/.gone.*; do [ ! -d "$A" ] || [ -L "$A" ] || rm_left "$A"; done
}
# May a live job use folder $1 (<repo>/<name>)? Either a live job of this repo, or any live job whose repo no mirror names.
held_live(){ local LIVE_SINCE
  cache_live fill
  [ -n "${CM_LIVE[${1%%/*}]:-}" ] || [ -n "$LIVE_SINCE" ]; }
# Is a .lock file of folder $1 held: its own, an optional sibling's ($2.lock, on the hot store), an entry's, or one an entry keeps?
held_locked(){ local K FD
  for K in "$1.lock" ${2:+"$2.lock"} "$1"/*.lock "$1"/*/*.lock; do
    [ -f "$K" ] && [ ! -L "$K" ] || continue
    { exec {FD}<"$K"; } 2>/dev/null || return 0
    flock -n "$FD" || { exec {FD}<&-; return 0; }
    exec {FD}<&-
  done
  return 1; }
# What a copy must have of its source: every name, kind, mode and link text, and each file's size and time, by which a build tool
# tells what is fresh. The bytes are cm_sums's.
held_list(){ ( set -o pipefail; cd -- "$1" && find . \( -type f -printf 'f %m %s %T@ %P\0' \) -o \( -type l -printf 'l %l %P\0' \) -o -printf '%y %m %P\0' | sort -z | sha256sum ) 2>/dev/null; }
vol_kib(){ df -Pk -- "${CV%%/fab-spill/.cache/*}" 2>/dev/null | awk 'NR==2 && $4 ~ /^[0-9]+$/ {print $4}'; }
# Under the repo's home lock: folder $1, whose listing was $2 when it was copied.
held_swap(){
  local S="$C/$1" D="$CV/$1" A="$C/${1%%/*}/.fab-aside.${1#*/}" K="$C/${1%%/*}/.fab-link.${1#*/}"
  [ -d "$S" ] && [ ! -L "$S" ] || { LOCK_WHY="it is no folder now"; return 75; }
  [ "$(cm_print "$S")" = "$2" ] || { LOCK_WHY="it was written during the copy"; return 75; }
  ! held_locked "$S" || { LOCK_WHY="its lock is held"; return 75; }
  ! held_live "$1" || { LOCK_WHY="a live job may use it"; return 75; }
  LOCK_WHY="the swap to its copy failed"
  mkdir -p -- "${D%/*}" && mv --no-copy -nT -- "$(held_part .part "$1")" "$D" && [ ! -e "$(held_part .part "$1")" ] && ln -s -- "$D" "$K" || return 1
  mv --no-copy -nT -- "$S" "$A" && [ ! -e "$S" ] && mv --no-copy -nT -- "$K" "$S" && [ -L "$S" ] && return 0
  [ -e "$S" ] || [ -L "$S" ] || mv --no-copy -nT -- "$A" "$S"
  return 1
}
# Move folder $1, $2 bytes. 0: moved.
held_move(){
  local S="$C/$1" SZ=$2 PART FP A B RC=0
  PART=$(held_part .part "$1")
  [ -z "$(find "$S" ! -user "$ME_U" -print -quit 2>&1)" ] || { echo "fill: held folder $1 stays: it holds what this login does not own or cannot read"; return 1; }
  if [ "$DRY" = 1 ]; then
    goes "$S"; took moved "$SZ" "$S" "to the overflow volume: $BECAUSE"
    CTOT=$((CTOT - SZ)); FREED_ALL=$((FREED_ALL + SZ)); HMV_B=$((HMV_B + SZ)); HMV_N=$((HMV_N + 1)); return 0
  fi
  if ! { mkdir -p -- "$CV" && chmod 700 -- "$CV"; } || ! FP=$(cm_print "$S") || ! cp -a -- "$S" "$PART" || ! sync -f "$PART" ||
     ! A=$(held_list "$S") || ! B=$(held_list "$PART") || [ "$A" != "$B" ] ||
     ! A=$(cm_sums "$S") || ! B=$(cm_sums "$PART") || [ "$A" != "$B" ]; then
    rm_tree "$PART"; echo "fill: held folder $1 stays: its copy to the overflow volume failed or does not read back the same"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="held: the copy of $1 failed"; return 1
  fi
  mkdir -p -- "$R/open-home/${1%%/*}"
  lock_dir "$R/open-home/${1%%/*}" held_swap "$1" "$FP" || RC=$?
  if [ "$RC" != 0 ]; then
    rm_tree "$PART"; [ -L "$S" ] || [ ! -d "$CV/$1" ] || rm_tree "$CV/$1"
    echo "fill: held folder $1 stays: $LOCK_WHY"
    case "$RC:$LOCK_WHY" in 75:other*) ;; 75:*) HELD_USED[$1]=1;; esac
    [ "$RC" = 75 ] || { FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="held: the swap of $1 failed"; }
    return 1
  fi
  took moved "$SZ" "$S" "to the overflow volume: $BECAUSE"
  echo "fill: moved held folder $1 ($((SZ >> 20))M) to $CV/$1"
  rm_tree "$C/${1%%/*}/.fab-aside.${1#*/}" || { FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="held: the old copy of $1 is left"; }
  CTOT=$((CTOT - SZ)); FREED_ALL=$((FREED_ALL + SZ)); HMV_B=$((HMV_B + SZ)); HMV_N=$((HMV_N + 1))
}
# While the hot store is short of room: every held folder no live job may use, the largest first, so the fewest move.
held_moves(){
  local SZ LU KP E A AVAIL
  [ "${#HOLD[@]}" -gt 0 ] && [ -n "$CV" ] && [ -n "$HELD_KEEP_MB" ] || return 0
  while IFS="$TAB" read -r SZ LU KP E; do
    pressure || break
    A=${HOLD[${E#*/}]:-}
    [ -n "$A" ] && [ "$LU" -gt $((NOW - A)) ] && [ "$LU" -le "$CUT" ] && [ "$KP" = 0 ] || continue
    [ -d "$C/$E" ] && [ ! -L "$C/$E" ] && ! taken "$C/$E" || continue
    case "$E" in .*|*[!A-Za-z0-9._/-]*) continue;; esac
    [ ! -e "$CV/$E" ] || { echo "fill: held folder $E stays: an older copy is on the overflow volume"; continue; }
    ! held_live "$E" && ! held_locked "$C/$E" || { HELD_USED[$E]=1; echo "fill: held folder $E stays: a live job may use it"; continue; }
    held_trim "$SZ"
    AVAIL=$(vol_kib); [ -n "$AVAIL" ] || { echo "fill: no held folder moved: the overflow volume's free space does not read"; break; }
    if [ $((AVAIL - SZ / 1024)) -lt $((HELD_KEEP_MB * 1024)) ]; then
      echo "fill: held folder $E stays: the overflow volume has $((AVAIL >> 20))G free and keeps $((HELD_KEEP_MB >> 10))G"; continue
    fi
    held_move "$E" "$SZ" && read -r P EFF GAP_KIB RAM_KIB <<< "$(fill_now)"
  done < <(awk -F '\t' '{ split($4, s, "/"); k = s[1] "/" s[2]; B[k] += $2; if ($1 > M[k]) M[k] = $1; if ($3) K[k] = 1 }
    END { for (k in B) printf "%.0f\t%d\t%d\t%s\n", B[k], M[k], K[k], k }' "$CROWS" | sort -t "$TAB" -k1,1nr)
}
# Under the repo's home lock: take the link, then the copy's name, so that no job finds one without the other.
held_give_up(){
  local S="$C/$1" D="$CV/$1" LINKED=
  [ -L "$S" ] && [ "$(readlink -- "$S")" = "$D" ] && LINKED=$S
  ! held_live "$1" || { LOCK_WHY="a live job may use it"; return 75; }
  ! held_locked "$D" "$LINKED" || { LOCK_WHY="its lock is held"; return 75; }
  [ "$DRY" = 0 ] || return 0
  if [ -n "$LINKED" ]; then rm -f -- "$S" || return 1; fi
  mv --no-copy -nT -- "$D" "$(held_part .gone "$1")" && [ ! -e "$D" ]
}
# The overflow side: a folder used within its hours stays. Past them it stays too while the volume keeps $1 bytes free beside its
# keep, then goes, least recently used first; unused for keep_days, on a volume no longer lent, or with no link to it, it goes.
held_trim(){
  local D E S LU SZ KP A AVAIL WHY RC
  [ -d "$C" ] && [ -n "$CV" ] && [ -d "$CV" ] && [ ! -L "$CV" ] || return 0
  while IFS="$TAB" read -r LU SZ KP E; do
    D="$CV/$E"; S="$C/$E"; WHY=
    [ "$KP" = 0 ] && ! taken "$(held_part .gone "$E")" || continue
    A=${HOLD[${E#*/}]:-$IDLE_S}
    if [ ! -L "$S" ] || [ "$(readlink -- "$S")" != "$D" ]; then WHY="nothing links to it"
    elif [ "$LU" -gt $((NOW - A)) ]; then continue
    elif [ -z "$HELD_KEEP_MB" ]; then WHY="unused past its hours, and the overflow volume is not lent now"
    elif [ "$LU" -lt "$CUTOFF" ]; then WHY="unused for $DAYS days"
    else
      AVAIL=$(vol_kib); [ -n "$AVAIL" ] || continue
      [ $((AVAIL - $1 / 1024)) -lt $((HELD_KEEP_MB * 1024)) ] || continue
      WHY="unused past its hours, and the overflow volume is short of room"
    fi
    RC=0
    if [ "$DRY" = 1 ] && [ ! -d "$R/open-home/${E%%/*}" ]; then held_give_up "$E" || RC=$?  # no home, so no job holds its lock
    else
      [ "$DRY" = 1 ] || mkdir -p -- "$R/open-home/${E%%/*}"
      lock_dir "$R/open-home/${E%%/*}" held_give_up "$E" || RC=$?
    fi
    if [ "$RC" = 75 ]; then echo "held: kept $D: $LOCK_WHY"
    elif [ "$RC" = 0 ] && rm_tree "$(held_part .gone "$E")"; then took overflow "$SZ" "$D" "$WHY"; echo "held: removed $D ($((SZ >> 20))M): $WHY"
    else FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="held: failed to remove $D"; fi
  done < <(for D in "$CV"/*/*; do
    [ -d "$D" ] && [ ! -L "$D" ] || continue
    find "$D" -xdev -printf '%y\t%T@\t%A@\t%s\t%f\n' 2>/dev/null | awk -F '\t' -v e="${D#"$CV"/}" '
      { t = $2 + 0; if ($1 == "f" && $3 + 0 > t) t = $3 + 0; if (t > m) m = t; if ($1 != "d") b += $4; if ($5 == ".fab-keep") k = 1 }
      END { if (NR) printf "%d\t%.0f\t%d\t%s\n", m, b, k, e }'
  done | sort -t "$TAB" -k1,1n)
}
[ ! -d "$C" ] || [ -L "$C" ] || held_recover
mark held
if [ "$CACHE_CAP_GB" -gt 0 ] && [ -d "$C" ] && [ ! -L "$C" ]; then
  cache_rows
  if [ "$CTOT" -le "$CCAP" ]; then echo "cache-cap: $((CTOT >> 30))G within ${CACHE_CAP_GB}G"
  else
    echo "cache-cap: $((CTOT >> 30))G > ${CACHE_CAP_GB}G: idle entries of the largest projects first"
    STEP=cap; BECAUSE="cache-cap: $((CTOT >> 30))G over ${CACHE_CAP_GB}G"
    # Reuse the entry scratch file. Weight all repos of a project together, preserving LRU for ties.
    # Fill and floor still read the original global LRU; all three go through the same guards.
    ( set -o pipefail
      awk -F '\t' '{ split($4, path, "/"); p = path[1]; sub(/-rep_.*/, "", p) }
        NR == FNR { bytes[p] += $2; next }
        { printf "%.0f\t%s\n", bytes[p], $0 }' "$CROWS" "$CROWS" |
        sort -s -t "$TAB" -k1,1nr | cut -f2-
    ) > "$ENT" || { echo "gc: 1 reap(s) FAILED: cache order"; exit 1; }
    # A disk already short of room keeps the old rule: what the cap left would be made up by the fill step, from warm builds.
    CAP_ALL=$HOT_IN_RAM; ! disk_short "${11:-0}" || CAP_ALL=1
    cache_evict cap "$ENT"
    if [ "$CTOT" -le "$CCAP" ]; then
      echo "cache-cap: now $((CTOT >> 30))G within ${CACHE_CAP_GB}G"
    else
      CLIVE=$((KB_REPO + KB_LIVE))
      CACT=$((CLIVE + KB_LOCK + KB_IDLE))
      CWHO=
      [ "$CLIVE" -le 0 ] || CWHO="live jobs hold $((CLIVE >> 30))G"
      [ "$KB_LOCK" -le 0 ] || CWHO="${CWHO:+$CWHO, }locked $((KB_LOCK >> 30))G"
      [ "$KB_IDLE" -le 0 ] || CWHO="${CWHO:+$CWHO, }used lately $((KB_IDLE >> 30))G"
      [ "$KB_HELD" -le 0 ] || CWHO="${CWHO:+$CWHO, }gc_cache_hold holds $((KB_HELD >> 30))G"
      [ "$KB_KEEP" -le 0 ] || CWHO="${CWHO:+$CWHO, }.fab-keep holds $((KB_KEEP >> 30))G"
      if [ "$CAP_ALL" != 1 ] && [ "$CWEIGH" -le "$CCAP" ]; then
        CNOW="now "; CNONE=
        [ "$CACHE_N" != 0 ] || { CNOW=; CNONE=", nothing taken"; }
        echo "cache-cap: $CNOW$((CTOT >> 30))G over ${CACHE_CAP_GB}G, but the $((CWEIGH >> 30))G a pass could take is within it$CNONE${CWHO:+: $CWHO}"
      else
        [ "$CACT" -le 0 ] || [ $((CTOT - CACT)) -gt "$CCAP" ] || CWHO="$CWHO, without them within"
        echo "cache-cap: now $((CTOT >> 30))G STILL OVER ${CACHE_CAP_GB}G${CWHO:+: $CWHO}"
      fi
    fi
  fi
fi
# Prepared JavaScript packages (crate::pkg_base): <hot>/base/<repo>/npm-<key>, its .lock beside, touched by each
# job that reads it and held shared while it does. Over a tenth of the store's disk the longest unread go first,
# down to those read within the hour: each branch's lock file has one of its own, and one that is missed is made
# again. A fill cut short leaves a .new- folder, which goes after a day.
base_cap(){ local B="$H/base" now cap tot=0 at b d f
  [ -d "$B" ] && [ ! -L "$B" ] || return 0
  printf -v now '%(%s)T' -1
  cap=$(df -Pk -- "$B" 2>/dev/null | awk 'NR == 2 && $2 ~ /^[0-9]+$/ { printf "%.0f", $2 * 102 }'); [ -n "$cap" ] || return 0
  for d in "$B"/*/npm-*.new-*; do
    [ -d "$d" ] && [ ! -L "$d" ] && [ $((now - $(stat -c %Y -- "$d" 2>/dev/null || echo "$now"))) -ge 86400 ] && rm_tree "$d" && took bases 0 "$d" "left by a fill that was cut short"
  done
  declare -A SZ=()
  for d in "$B"/*/npm-*; do
    case "$d" in *.lock|*.new-*) continue;; esac
    [ -d "$d" ] && [ ! -L "$d" ] && [ -f "$d.lock" ] && [ ! -L "$d.lock" ] || continue
    b=; [ ! -f "$d/size" ] || read -r -n 20 b < "$d/size"  # as its maker measured it (_pkg_seal): a base is never written again
    case "$b" in ''|*[!0-9]*) b=$(du -sxB1 -- "$d" 2>/dev/null); b=${b%%[!0-9]*};; esac
    SZ[$d]=${b:-0}; tot=$((tot + ${b:-0}))
  done
  while IFS=' ' read -r at d; do
    [ "$tot" -gt "$cap" ] && [ $((now - at)) -ge 3600 ] || break
    # A reader may have come and gone since the sort. Only reap the age we measured, under the lock.
    ( exec {f}<"$d.lock" && flock -xn "$f" && [ "$(stat -c %Y -- "$d.lock")" = "$at" ] && [ -d "$d" ] && [ ! -L "$d" ] && rm_tree "$d" ) || continue
    took bases "${SZ[$d]}" "$d" "bases over their cap, not read for an hour"; tot=$((tot - ${SZ[$d]}))
  done < <(for d in "${!SZ[@]}"; do printf '%s %s\n' "$(stat -c %Y -- "$d.lock")" "$d"; done | sort -n)
  echo "bases: $((tot >> 30))G of $((cap >> 30))G"
}
base_cap
BL="$R/hot/blobs"; BB=0; BN=0; BLOB_LEFT=()
BLOB_IS=(-type f -regextype posix-extended -regex '.*/[0-9a-f]{2}/[0-9a-f]{64}(\.x)?')
# Count what a find that removed blobs printed ($2, "<links> <bytes>" a file) and say it when it failed ($1, its exit).
blob_count(){
  local N B E WHY
  read -r N B E <<< "$(printf '%s\n' "$2" | awk '$1 ~ /^[0-9]+$/ && $2 ~ /^[0-9]+$/ && NF == 2 { n++; if ($1 == 1) b += $2; next }
    NF { e++ } END { printf "%d %.0f %d\n", n, b, e }')"
  BN=$((BN + N)); BB=$((BB + B)); FREED_ALL=$((FREED_ALL + B))
  [ "$N" = 0 ] || took "$STEP" "$B" "$N input blob(s)" "$BECAUSE"
  if [ "$1" != 0 ] || [ "$E" -gt 0 ]; then
    WHY=$(printf '%s\n' "$2" | awk 'NF != 2 || $1 !~ /^[0-9]+$/ { print; exit }')
    echo "class blobs: FAILED (find exit $1: ${WHY:0:200})"
    FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="blobs: ${WHY:0:200}"
  fi
}
mark cache
if [ "$DRY" = 0 ] && [ -d "$BL" ] && [ ! -L "$BL" ]; then
  [ "$(stat -c %a -- "$BL" 2>/dev/null)" = 700 ] || chmod 0700 -- "$BL" 2>/dev/null || true
  find "$BL" -xdev -user "$ME_U" -type d -perm /077 -exec chmod 0700 -- {} + 2>/dev/null || true
fi
IN="$R/hot/input"
if [ "$DRY" = 0 ] && [ -d "$IN" ] && [ ! -L "$IN" ]; then
  [ "$(stat -c %a -- "$IN" 2>/dev/null)" = 700 ] || chmod 0700 -- "$IN" 2>/dev/null || true
  find "$IN" -xdev -user "$ME_U" -type f -perm /077 -exec chmod go-rwx -- {} + 2>/dev/null || true
fi
JB="$H/jobs"
if [ "$DRY" = 0 ] && [ -d "$JB" ] && [ ! -L "$JB" ]; then
  [ "$(stat -c %a -- "$JB" 2>/dev/null)" = 700 ] || chmod 0700 -- "$JB" 2>/dev/null || true
  find "$JB" -xdev -mindepth 2 -maxdepth 2 -user "$ME_U" -name input -type d -perm /077 -exec chmod 0700 -- {} + 2>/dev/null || true
fi
SP_DIR="${OV_WV:+${OV_WV#* }/fab-spill}"
if [ "$DRY" = 0 ] && [ -n "$SP_DIR" ] && [ -d "$SP_DIR" ] && [ ! -L "$SP_DIR" ]; then
  find "$SP_DIR" -xdev -mindepth 2 -maxdepth 2 -user "$ME_U" -name input -type d -perm /077 -exec chmod 0700 -- {} + 2>/dev/null || true
fi
if [ -d "$BL" ] && [ ! -L "$BL" ]; then
  STEP=age; BECAUSE="unused for $DAYS days"
  BCUT=$CUTOFF; [ "$CUT" -ge "$BCUT" ] || BCUT=$CUT
  BOUT=$(LC_ALL=C find "$BL" -xdev -mindepth 2 -maxdepth 2 "${BLOB_IS[@]}" ! -newermt "@$BCUT" -delete -printf '%n %s\n' 2>&1)
  blob_count "$?" "$BOUT"
  [ "$DRY" = 0 ] || BLOB_LEFT=(-newermt "@$BCUT")  # what the dry run took by age is not there to be taken for room
fi
WAITER_MB=${11:-0}
WAITER_IDLE_S=${33:-}; case "$WAITER_IDLE_S" in ''|*[!0-9]*) WAITER_IDLE_S=$IDLE_S;; esac
case "$WAITER_MB" in ''|*[!0-9]*) WAITER_MB=0;; esac
# The most KiB a waiting job may be short of and still be helped: half of $CAP_GB; with SLOTS, whose slots outgrow that figure,
# what the slots past GC_IDLE_S (or $WAITER_IDLE_S when the job has waited long) hold now when that is more. 0 is no bound.
SHORT_MAX=$((CAP_GB * 524288))
if [ "$SHORT_MAX" -gt 0 ] && [ "$SLOTS" -gt 0 ] && [ -n "$ROWS" ]; then
  SHORT_CUT=$CUT; [ "$WAITER_IDLE_S" -ge "$IDLE_S" ] || SHORT_CUT=$((NOW - WAITER_IDLE_S))
  SHORT_MAX=$(awk -F '\t' -v cut="$SHORT_CUT" -v m="$SHORT_MAX" '$1 <= cut {s += $2} END {s = int(s / 1024); printf "%.0f\n", (s > m ? s : m)}' "$ROWS")
fi
fill_now(){ df -Pk -- "$H" 2>/dev/null | awk -v fill="$FILL_CAP" -v floor_mb="$FLOOR_MB" -v waiter="$WAITER_MB" -v most="$SHORT_MAX" -v ram="$RAM_MB" -v u0="$RAM_U0" '
  NR==2 && $3 ~ /^[0-9]+$/ && $4 ~ /^-?[0-9]+$/ && (t = $3 + $4) > 0 {
    p = $3 * 100 / t; e = fill
    if (floor_mb > 0) { e = int((t - floor_mb * 1024) * 100 / t); if (e < 1) e = 1; if (e > fill) e = fill }
    gap = waiter * 1024 - $4
    if (waiter == 0 || waiter * 1024 > t || gap < 0 || (most > 0 && gap > most)) gap = 0
    # Concurrent writes since the baseline can take an initially eligible RAM gap past half the cap.
    rgap = ram * 1024 - (u0 - $3)
    if (ram == 0 || rgap < 0 || (most > 0 && rgap > most)) rgap = 0
    printf "%d %d %.0f %.0f\n", (p == int(p) ? p : int(p) + 1), e, gap, rgap; found = 1 }
  END { if (!found) print -1, fill, 0, 0 }'; }
waiter_short(){ [ "$GAP_KIB" -gt 0 ]; }
# Whole slots no job holds and none used past REAP_CUT, least recently used first, while $1 says more is needed.
fill_slots(){
  local MT SZ D
  [ -n "$ROWS" ] && "$1" || return 0
  while IFS="$TAB" read -r MT SZ D; do
    "$1" || break
    [ -d "$D" ] || continue
    SZ=$(du -sbx -- "$D" 2>/dev/null | awk '{print $1}'); SZ=$((${SZ:-0} - ${DRY_UNITS[$D]:-0}))
    reap_target "$MT" "$SZ" "$D" && read -r P EFF GAP_KIB RAM_KIB <<< "$(fill_now)"
  done < "$ROWS.order"
}
pressure(){ [ "$P" -ge "$EFF" ] || [ "$GAP_KIB" -gt 0 ] || [ "$RAM_KIB" -gt 0 ]; }
CM_PCT="${16:-0}"; CM_COLD="${17:-}"; CM_SUB="${18:-}"; CM_NODE="${19:-}"; CM_KEEP_PM="${20:-100}"; CM_MAX_GB="${21:-0}"; CM_MAX_N="${22:-0}"
for CM_V in CM_PCT CM_KEEP_PM CM_MAX_GB CM_MAX_N; do case "${!CM_V}" in ''|*[!0-9]*) printf -v "$CM_V" 0;; esac; done
MD="$R/hot/mirrors"
cm_pct(){ df -Pk -- "$1" 2>/dev/null | awk 'NR==2 && $3 ~ /^[0-9]+$/ && $4 ~ /^[0-9]+$/ && ($3 + $4) > 0 { p = $3 * 100 / ($3 + $4); printf "%d\n", (p == int(p) ? p : int(p) + 1); f = 1 } END { if (!f) print -1 }'; }
if [ -d "$MD" ] && [ ! -L "$MD" ]; then
  for CM_M in "$MD"/*.git; do
    [ -L "$CM_M" ] && [ ! -d "$CM_M" ] || continue
    CM_K=${CM_M##*/}; CM_K=${CM_K%.git}; CM_T=$(readlink -- "$CM_M")
    if ( exec 8>>"$CM_M.lock" && flock -n 8 && [ -L "$CM_M" ] && [ ! -d "$CM_M" ] && rm_one "$CM_M" ); then
      took leftover 0 "$CM_M" "a link to a copy that is gone"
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
        [ "$DRY" = 0 ] || exit 0
        mv -T -- "$CM_M" "$CM_HOT" || exit 1
        echo "cold: restored mirror $CM_K after an interrupted swap"
      elif [ -f "$CM_HOT/HEAD" ] && [ -z "${CM_LIVE[$CM_K]:-}" ]; then
        [ "$DRY" = 1 ] || rm -rf -- "$CM_M" || exit 1
        took leftover 0 "$CM_M" "left by a pass that was cut short"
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
  [ "$DRY" = 0 ] || { goes "$CM_M"; return 0; }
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
        if [ "$CM_MAX_N" -gt 0 ] && [ "$CM_MOVED" -ge "$CM_MAX_N" ]; then echo "cold: this pass's move budget is spent (max_moves_per_run $CM_MAX_N)"; break; fi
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
          took moved "$CM_SZ" "$MD/$CM_K.git" "to the cold tier: the hot store was at or over $CM_PCT%"
        fi
      done < <(sort -n -- "$CM_ROWS")
      rm -f -- "$CM_ROWS"
      echo "cold: moved $CM_MOVED mirror(s), $CM_MOVED_B bytes to $DROOT; hot storage now $CM_P% (line $CM_PCT%)"
    fi
  fi
fi
# <root>/open-home/<repo key>, the home a repo's jobs share (SANDBOX_SH binds it and holds its shared lock for the job's life),
# is emptied once nothing in it was written or read for DAYS, and never within GC_IDLE_S ($28, 1 is
# on). Only under its exclusive lock: no clock and no record of the job is asked whether one runs. What is in it moves to the
# quarantine under that lock and is removed from there; the directory stays, so a job that waits for the lock binds the home
# it opened. What does not read, or carries a time still to come, keeps the home. It moves under the name open-home-part.*, and
# only a home emptied whole takes the name open-home.*, which alone is swept: what a failed move or a pass cut short left
# under the first belongs to the home still, and goes back there under its lock.
home_back(){ local D=$1 T=$2 X  # what $2 holds goes back into home $1; 1 when a part of it cannot
  for X in "$T"/* "$T"/.[!.]* "$T"/..?*; do
    [ -e "$X" ] || [ -L "$X" ] || continue
    mv --no-copy -nT -- "$X" "$D/${X##*/}" 2>/dev/null || :
  done
  rmdir -- "$T" 2>/dev/null && return 0
  for X in "$T"/* "$T"/.[!.]* "$T"/..?*; do
    [ -e "$X" ] || [ -L "$X" ] || continue
    # A name the home holds again was made anew since: this one is old.
    [ -e "$D/${X##*/}" ] || [ -L "$D/${X##*/}" ] || { echo "  kept $T: ${X##*/} does not go back into $D"; return 1; }
  done
  mv --no-copy -nT -- "$T" "$Q/open-home.${T##*/open-home-part.}" 2>/dev/null
}
# Dry: $2 goes back into home $1, but what the home holds anew, which goes for good.
home_half(){ local X B SZ=0 OLD=0
  HOME_HALF[$1]=$2
  for X in "$2"/* "$2"/.[!.]* "$2"/..?*; do
    [ -e "$X" ] || [ -L "$X" ] || continue
    [ -e "$1/${X##*/}" ] || [ -L "$1/${X##*/}" ] || continue
    B=$(du -sb -- "$X" 2>/dev/null | awk '{print $1}'); SZ=$((SZ + ${B:-0})); OLD=1
  done
  [ "$OLD" = 0 ] || { took age "$SZ" "open-home/${1##*/}" "set aside by a pass that was cut short, and made anew since"; HOME_B=$((HOME_B + SZ)); HOME_N=$((HOME_N + 1)); }
}
home_empty(){ local D=$1 T=$2 AT CUT_H E M S N=0 OK=1; local -a AT_D=("$1" ${HOME_HALF[$1]:+"${HOME_HALF[$1]}"})
  [ ! -L "$D" ] && [ -d "$D" ] && [ ! -e "$D/.fab-keep" ] && [ ! -L "$D/.fab-keep" ] || return 1
  AT=$(date +%s) || return 1
  CUT_H=$((AT - DAYS * 86400)); [ $((AT - IDLE_S)) -ge "$CUT_H" ] || CUT_H=$((AT - IDLE_S))
  S=$(find "${AT_D[@]}" -xdev \( -newermt "@$CUT_H" -o ! -type d -newerat "@$CUT_H" \) -print -quit 2>/dev/null) && [ -z "$S" ] || return 1
  ! holds_mount "$D" || return 1
  if [ "$DRY" = 1 ]; then
    [ -n "$(find "${AT_D[@]}" -mindepth 1 -print -quit 2>/dev/null)" ] || return 0
    S=$(du -sbc -- "${AT_D[@]}" 2>/dev/null | awk 'END {print $1}'); HOME_B=$((HOME_B + ${S:-0})); HOME_N=$((HOME_N + 1))
    took age "${S:-0}" "open-home/${D##*/}" "unused for $DAYS days"; return 0
  fi
  for E in "$D"/* "$D"/.[!.]* "$D"/..?*; do
    [ -e "$E" ] || [ -L "$E" ] || continue
    [ "$N" -gt 0 ] || mkdir -m 0700 -- "$T" 2>/dev/null || { FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="open-home: cannot create aside dir $T"; return 1; }
    N=$((N + 1))
    if ! mv --no-copy -nT -- "$E" "$T/${E##*/}" 2>/dev/null; then
      OK=0
      if [ ! -L "$E" ] && [ -d "$E" ] && [ "$(stat -c %u -- "$E" 2>/dev/null)" = "$ME_U" ] && [ ! -w "$E" ]; then
        M=$(stat -c %a -- "$E" 2>/dev/null)
        if [ -n "$M" ] && chmod u+w -- "$E" 2>/dev/null; then
          if mv --no-copy -nT -- "$E" "$T/${E##*/}" 2>/dev/null; then OK=1
          else chmod "$M" -- "$E" 2>/dev/null || :; fi
        fi
      fi
      if [ "$OK" = 0 ]; then
        echo "  left $D: cannot set $E aside"
        home_back "$D" "$T"
        FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="open-home: failed to set $E aside"
        return 1
      fi
    fi
  done
  [ "$N" = 0 ] || mv --no-copy -nT -- "$T" "$Q/open-home.${T##*/open-home-part.}" 2>/dev/null || {
    home_back "$D" "$T"; FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="open-home: failed to set $D aside"; return 1; }
}
Q="$R/gc-quarantine"
if [ "${28:-0}" = 1 ] && [ -d "$R/open-home" ] && [ ! -L "$R/open-home" ]; then
  HOME_B=0; HOME_N=0; HOME_BACK=home_back; [ "$DRY" = 0 ] || HOME_BACK=home_half
  declare -A HOME_HALF=()  # dry: the part of a home that a pass cut short set aside, which goes back before the home is judged
  [ -e "$Q" ] || [ -L "$Q" ] || [ "$DRY" = 1 ] || mkdir -m 0700 -- "$Q" 2>/dev/null
  if { [ "$DRY" = 1 ] && [ ! -e "$Q" ] && [ ! -L "$Q" ]; } ||
     { [ ! -L "$Q" ] && [ -d "$Q" ] && [ "$(stat -c '%u %a' -- "$Q" 2>/dev/null)" = "$ME_U 700" ]; }; then
    for E in "$Q"/open-home-part.*; do
      [ -d "$E" ] && [ ! -L "$E" ] || continue
      D=${E##*/open-home-part.}; D=${D#*.}; D="$R/open-home/${D#*.}"
      lock_dir "$D" "$HOME_BACK" "$D" "$E"
      [ "$?" != 75 ] || echo "  kept $E: $D: $LOCK_WHY"
    done
    for D in "$R"/open-home/*; do
      [ -d "$D" ] && [ ! -L "$D" ] || continue
      lock_dir "$D" home_empty "$D" "$Q/open-home-part.$NOW.$$.${D##*/}"
      [ "$?" != 75 ] || echo "  kept $D: $LOCK_WHY"
    done
    # Also a home an earlier pass emptied whole and was cut short in sweeping: no job can reach it here.
    for D in "$Q"/open-home.*; do
      [ -d "$D" ] && [ ! -L "$D" ] || continue
      SZ=$(du -sb -- "$D" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}
      if rm_tree "$D"; then HOME_B=$((HOME_B + SZ)); HOME_N=$((HOME_N + 1)); echo "  emptied open-home ${D##*/open-home.} ($SZ bytes)"; E=${D##*/open-home.}; E=${E#*.}; took age "$SZ" "open-home/${E#*.}" "unused for $DAYS days"
      else FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="open-home: failed to remove $D"; fi
    done
  fi
  FREED_ALL=$((FREED_ALL + HOME_B))
  echo "class home: freed $HOME_B bytes in $HOME_N tree(s)"
fi
MR_SEEN="$R/state/mirror-refs-counted"; MR_N=0; MR_M=0; MR_ON=0
[ ! -e "$MR_SEEN" ] || [ "$DRY" = 1 ] || MR_ON=1
# Three reads: one can miss a row that stands (fleetd_infra::fs::lock_table_reads).
push_waits(){ local I; I=$(stat -c %i -- "$1") && awk -v i="$I" '$2 == "->" { n = split($7, a, ":"); if (a[n] == i) w = 1 } END { exit !w }' /proc/locks /proc/locks /proc/locks 2>/dev/null; }
mirror_refs(){ # key
  local M="$MD/$1.git" FD TS REF OID K PT NEWEST=1 N=0 RC=0 T B
  local -x GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
  exec {FD}>>"$M.lock" || return 1
  if ! flock -n "$FD"; then exec {FD}>&-; echo "class mirror-refs: kept $1: a push holds it"; return 0; fi
  T=$(mktemp -d) || { exec {FD}>&-; return 1; }
  PT=$(stat -c %Y -- "$M/packed-refs" 2>/dev/null) || PT=$NOW
  touch -d "@$CUTOFF" -- "$T/cut" && (
    set -o pipefail
    { { [ ! -d "$M/refs/fab" ] || find "$M/refs/fab" -type f -printf 'F %T@ refs/fab/%P\n' 2>/dev/null; } &&
      git -C "$M" for-each-ref --format='R %(objectname) %(refname)' refs/fab/; } |
      awk -v pt="$PT" '$1 == "F" { T[$3] = $2; next } { printf "%d %s %s\n", (($3 in T) ? T[$3] : pt), $3, $2 }' | sort -rn
  ) > "$T/list" || { exec {FD}>&-; rm -rf -- "$T"; return 1; }
  while read -r TS REF OID; do
    if [ "$NEWEST" = 1 ]; then NEWEST=0; continue; fi
    [ "$TS" -lt "$CUTOFF" ] || continue
    K=${REF##*/}
    [ ! -e "$H/jobs/$K" ] && [ ! -L "$H/jobs/$K" ] && ! socket_retained "$K" && ! att_live "$K" || continue
    [ ! -e "$L/$K.exit" ] || [ "$L/$K.exit" -ot "$T/cut" ] || continue
    printf 'delete %s %s\n' "$REF" "$OID"
  done < "$T/list" > "$T/old"
  split -l 500 -- "$T/old" "$T/batch." || RC=1
  for B in "$T"/batch.*; do
    [ "$RC" = 0 ] && [ -f "$B" ] || break
    if [ "$MR_ON" = 1 ]; then
      if [ "$N" -gt 0 ] && push_waits "$M.lock"; then echo "class mirror-refs: stopped in $1: a push waits"; break; fi
      git -C "$M" update-ref --stdin < "$B" || { RC=1; break; }
    fi
    N=$((N + $(wc -l < "$B")))
  done
  exec {FD}>&-; rm -rf -- "$T"
  [ "$N" = 0 ] || { MR_N=$((MR_N + N)); MR_M=$((MR_M + 1)); }
  return "$RC"
}
if [ "$DAYS" -gt 0 ] && [ -d "$MD" ] && [ ! -L "$MD" ]; then
  for M in "$MD"/*.git; do
    [ -f "$M/HEAD" ] || continue
    K=${M##*/}; K=${K%.git}
    mirror_refs "$K" || { FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="mirror-refs: the old refs of mirror $K could not be listed or removed"; }
  done
  if [ "$DRY" = 1 ]; then
    [ "$MR_N" = 0 ] || [ ! -e "$MR_SEEN" ] || took refs 0 "$MR_N ref(s) of finished attempts in $MR_M mirror(s)" "older than $DAYS days"
  elif [ "$MR_ON" = 1 ]; then [ "$MR_N" = 0 ] || echo "class mirror-refs: removed $MR_N ref(s) of finished attempts in $MR_M mirror(s)"
  else
    echo "class mirror-refs: $MR_N ref(s) of finished attempts older than ${DAYS}d in $MR_M mirror(s), counted only; the next pass removes them"
    mkdir -p -- "$R/state" && : > "$MR_SEEN" || echo "class mirror-refs: cannot write $MR_SEEN, so no pass removes one"
  fi
fi
# The whole store's size is read only when the pass ends over its fill line or a job waits on the node: it tells a store
# that fills its disk from a disk full of something else. The root's du does not follow a hot store linked out of it
# (<root>/hot -> a tmpfs or another disk), so that store is sized by its own real path, once.
STORE_B=-1
size_store(){ local RR HR HB
  STORE_B=$(du -sb -- "$R" 2>/dev/null | awk '{print $1}'); STORE_B=${STORE_B:-0}
  RR=$(realpath -e -- "$R" 2>/dev/null) || RR=$R
  HR=$(realpath -e -- "$H" 2>/dev/null) || return 0
  [ -d "$HR" ] || return 0
  case "$HR/" in "$RR/"*) return 0;; esac
  HB=$(du -sb -- "$HR/" 2>/dev/null | awk '{print $1}')
  STORE_B=$((STORE_B + ${HB:-0}))
}
# Under pressure an input blob need not wait out keep_days: it is sent again when a job wants it, and a warm slot
# is built again. Unused for GC_IDLE_S and at least two hours, least recently used first, until the pressure is
# gone. A blob a job's input still links frees nothing, so it stays. Each batch's find tests age and links again
# just before it unlinks.
blob_fill(){
  local BCUT=$((NOW - (IDLE_S > 7200 ? IDLE_S : 7200))) SZ F SUM WANT OUT N0=$BN B0=$BB; local -a BATCH=()
  [ -d "$BL" ] && [ ! -L "$BL" ] && [ "$(stat -c %d -- "$BL")" = "$(stat -c %d -- "$H/.")" ] || return 0
  while pressure; do
    # One batch: what a waiting job is short of, at most 1 GiB and 4000 files.
    BATCH=(); SUM=0; WANT=$((1 << 30))
    [ "$P" -ge "$EFF" ] || WANT=$(( (GAP_KIB > RAM_KIB ? GAP_KIB : RAM_KIB) * 1024 ))
    [ "$WANT" -le $((1 << 30)) ] || WANT=$((1 << 30))
    while [ "$SUM" -lt "$WANT" ] && [ "${#BATCH[@]}" -lt 4000 ] && read -r _ SZ F; do BATCH+=("$F"); SUM=$((SUM + SZ)); done
    [ "${#BATCH[@]}" -gt 0 ] || break
    OUT=$(LC_ALL=C find "${BATCH[@]}" -maxdepth 0 -type f -links 1 ! -newermt "@$BCUT" -delete -printf '%n %s\n' 2>&1)
    blob_count "$?" "$OUT"
    read -r P EFF GAP_KIB RAM_KIB <<< "$(fill_now)"
  done < <(LC_ALL=C find "$BL" -xdev -mindepth 2 -maxdepth 2 "${BLOB_IS[@]}" -links 1 ! -newermt "@$BCUT" ${BLOB_LEFT[@]+"${BLOB_LEFT[@]}"} -printf '%T@ %s %p\n' 2>/dev/null | sort -n)
  [ "$BN" = "$N0" ] || echo "fill: took $((BN - N0)) idle input blob(s), least recently used first ($(gib $((BB - B0))))"
}
# Sweep the slots' units not used for $1 seconds, least recently used slot first, until the pressure is gone ($2 as units_of's $4).
fill_sweep(){
  local MT SZ D NEED
  while IFS="$TAB" read -r MT SZ D; do
    pressure || break
    NEED=0
    [ "$P" -ge "$EFF" ] || NEED=$(( (GAP_KIB > RAM_KIB ? GAP_KIB : RAM_KIB) * 1024 ))
    if ! sweep_slot "$D" "$1" "$NEED" "$2"; then
      [ -z "$SW_WHY" ] || echo "fill: sweep left $D ($SW_WHY)"
      continue
    fi
    [ "$SN" -gt 0 ] || continue
    echo "fill: swept $SN $3 older than ${1}s from $D ($((SB >> 30))G)"
    read -r P EFF GAP_KIB RAM_KIB <<< "$(fill_now)"
  done < "$ROWS.order"
}
# Room for one job (the placement floor) beside its keep: what a spilled room needs there goes before a folder past its hours.
held_trim $((FLOOR_MB * 1048576))
mark mirrors
if [ "$FILL_CAP" -gt 0 ]; then
  read -r P EFF GAP_KIB RAM_KIB <<< "$(fill_now)"
  if [ "$P" -lt 0 ]; then echo "fill: UNKNOWN, df of $H unreadable; nothing freed for fill"
  elif pressure; then
    if [ "$P" -ge "$EFF" ]; then
      [ "$EFF" -ge "$FILL_CAP" ] || echo "fill: hot storage $P% >= $EFF%, where free space meets the placement floor $FLOOR_MB MB (under $FILL_CAP%)"
      echo "fill: hot storage $P% >= $EFF%: idle input blobs, cold Cargo children, then unleased slots, least recently used first"
    elif [ "$GAP_KIB" -gt 0 ]; then echo "fill: waiting job short $GAP_KIB KiB of $WAITER_MB MiB"
    else echo "memory: a job waiting on this node's RAM is short $RAM_KIB KiB of the $RAM_MB MiB asked; the hot store is memory-backed: idle input blobs, cold Cargo children, then unleased slots, least recently used first"; fi
    STEP=fill
    if [ "$P" -ge "$EFF" ]; then BECAUSE="hot storage $P% >= $EFF%"; elif [ "$GAP_KIB" -gt 0 ]; then BECAUSE="a waiting job was short $((GAP_KIB >> 10)) MiB of disk"
    else BECAUSE="a waiting job was short $((RAM_KIB >> 10)) MiB of RAM"; fi
    blob_fill
    [ -z "$ROWS" ] || [ "$CHILD_AGE" -eq 0 ] || fill_sweep "$CHILD_AGE" "" "cold unit(s)"
    # Then the incremental data of every slot no job holds, before any whole slot: a build without it only runs longer
    # once, and one without its slot builds from nothing.
    [ -z "$ROWS" ] || fill_sweep "$IDLE_S" incremental "incremental folder(s)"
    fill_slots pressure
    # Then the derived caches, whatever node.gc_cache_cap_gb: an entry idle past GC_IDLE_S, its lock free, no live job
    # of its repo.
    if [ -d "$C" ] && [ ! -L "$C" ] && pressure; then
      cache_rows
      echo "fill: idle cache entries, least recently used first, none of a repo a live job reads"
      cache_evict fill
      # A held folder leaves whole, for the overflow volume, before a slot used within GC_SLOT_IDLE_S goes for good.
      ! pressure || held_moves
    fi
    # Last, whole slots used within GC_SLOT_IDLE_S, still never one used within GC_IDLE_S.
    [ "$SLOT_IDLE_S" -le "$IDLE_S" ] || { REAP_CUT=$CUT; fill_slots pressure; }
    # Then, for a job that has waited GC_WAITER_PATIENCE_S and only for what it is short of, a free slot used within
    # GC_IDLE_S too: on a busy node no slot is older, and the job would wait on slots nobody holds.
    if [ "$WAITER_IDLE_S" -lt "$IDLE_S" ] && waiter_short; then
      echo "fill: the waiting job has waited long: free slots unused for $WAITER_IDLE_S s too"
      REAP_CUT=$((NOW - WAITER_IDLE_S)); fill_slots waiter_short
    fi
    # With less free than the placement floor no job lands at all: a held cache folder goes too, never one used within GC_IDLE_S.
    if [ "${#HOLD[@]}" -gt 0 ] && [ -d "$C" ] && [ ! -L "$C" ] && under_floor; then
      cache_rows
      STEP=floor; BECAUSE="less free than the placement floor $FLOOR_MB MB"
      echo "fill: under the placement floor $FLOOR_MB MB: held cache folders too"
      cache_evict floor
    fi
    echo "fill: hot storage now $P%"
    [ "$GAP_KIB" -eq 0 ] || echo "fill: waiting job still short $GAP_KIB KiB; live, protected or fresh targets kept"
    [ "$RAM_KIB" -eq 0 ] || echo "memory: waiting job still short $RAM_KIB KiB of RAM; live, protected or fresh targets kept"
    if [ "$P" -ge "$EFF" ]; then
      echo "fill: STILL OVER $P% >= $EFF%; live, protected or fresh targets kept; hot base holds $(du -shx -- "$H/" 2>/dev/null | cut -f1):"
      du -shx -- "$H"/*/ 2>/dev/null | sort -rh | sed 's/^/  /'
      size_store
    fi
  else echo "fill: hot storage $P% under $EFF%"; fi
fi
read -r MG_S MG_STEP MG_PACKS MG_LOOSE MG_MEM MG_THR <<< "${34:-}"
mark fill
for V in MG_S MG_STEP MG_PACKS MG_LOOSE MG_MEM MG_THR; do case "${!V}" in ''|*[!0-9]*) MG_S=0;; esac; done
mg_name(){ local N=${1#pack-}; [ "$N" != "$1" ] && [ "${#N}" -ge 40 ] && case "$N" in *[!0-9a-f]*) return 1;; esac; }
mg_run(){ # git's words: with a bound on its memory (what it maps of a pack is not counted) and on its time
  [ "$MG_END" -gt "$SECONDS" ] || return 124
  ( ulimit -d $((MG_MEM * 1024)) && exec timeout -k 10 $((MG_END - SECONDS)) git -C "$M" -c core.fsync=pack,pack-metadata -c core.fsyncMethod=fsync \
      -c pack.windowMemory=$((MG_MEM / 8 / MG_THR))m -c pack.deltaCacheSize=$((MG_MEM / 16))m "$@" )
}
mg_pack(){ # pack-objects' words, its list on stdin: the new pack's name in NEW
  local RC=0
  NEW=$(mg_run pack-objects -q --non-empty --threads="$MG_THR" "$@" "$PD/pack") || RC=$?
  rm -f -- "$PD"/tmp_*  # nobody else writes one: a push has a folder of its own, and .gc.lock is held here
  [ "$RC" = 0 ] || return "$RC"
  NEW=pack-$NEW; mg_name "$NEW" && [ -s "$PD/$NEW.pack" ] && [ -s "$PD/$NEW.idx" ] && sync -d -- "$PD/$NEW.pack" "$PD/$NEW.idx" "$PD"
}
mg_ids(){ git show-index < "$1" || echo unread unread; }
# Is every object id on stdin (the second word of a line) in the new pack?
mg_holds(){ { mg_ids "$PD/$NEW.idx"; echo; cat; } | ( ulimit -d $((MG_MEM * 1024)); awk '!NF { o = 1; next } !o { h[$2]; next } { n++ } !($2 in h) || $2 == "unread" { x = 1; exit } END { exit x || !n }' ); }
mg_drop(){ # the old packs <mirror>/fabd-gc.old names go; 75: a push holds the mirror or waits for it
  local FD N=0 P RC=0
  [ -f "$M/fabd-gc.old" ] || return 0
  exec {FD}>>"$M.lock" || return 1
  if ! flock -w 5 "$FD"; then RC=75
  else
    { read -r NEW && mg_name "$NEW" && [ -s "$PD/$NEW.pack" ] && [ -s "$PD/$NEW.idx" ] && while read -r P; do
        mg_name "$P" && [ "$P" != "$NEW" ] || continue
        [ $((N % 8)) != 7 ] || ! push_waits "$M.lock" || { RC=75; break; }
        rm -f -- "$PD/$P.idx" && rm -f -- "$PD/$P".{pack,rev,bitmap} || RC=1
        N=$((N + 1))
      done; } < "$M/fabd-gc.old"
  fi
  exec {FD}>&-  # before the sync: a push waits 30 s for this lock and no longer
  [ "$RC" != 0 ] || { sync -d -- "$PD" && rm -f -- "$M/fabd-gc.old"; } || RC=1
  return "$RC"
}
mg_step_mb(){ # what a step may read: the budget (node_gc.rs MIRROR_GC), less after one that ran out of time, and half the free space
  local S F
  S=$(cat -- "$M/fabd-gc.stamp" 2>/dev/null); case "$S" in ''|*[!0-9]*) S=$MG_STEP;; esac
  F=$(df -Pk -- "$PD" 2>/dev/null | awk 'NR == 2 { print int($4 / 2048) }'); case "$F" in ''|*[!0-9]*) F=0;; esac
  [ "$S" -le "$MG_STEP" ] || S=$MG_STEP
  [ "$S" -le "$F" ] || S=$F
  echo "$S"
}
mg_loose(){ # loose objects into packs, then git's own prune-packed, which takes only what a pack holds
  local B FD S RC=0
  exec {FD}>>"$M.lock" || return 1
  flock -s -w 5 "$FD" || { exec {FD}>&-; return 75; }
  mg_run prune-packed -q || RC=$?
  S=$(mg_step_mb)
  # An empty file is what a node's crash left of an object: none to pack.
  [ "$RC" != 0 ] || find "$M/objects" -mindepth 2 -maxdepth 2 -type f -size +0 -path '*/objects/[0-9a-f][0-9a-f]/*' -printf '%b %P\n' |
    awk -v m="$((S * 2048))" -v c="$((S * 13 < 50000 ? S * 13 : 50000))" -v o="$MGT/loose." '{ sub("/", "", $2) } $2 !~ /^[0-9a-f]+$/ || length($2) < 40 || $1 > m { next }
      !n || n >= c || b + $1 > m { k++; n = b = 0 } { n++; b += $1; print $2 > (o k) }' || RC=1
  for B in "$MGT"/loose.*; do
    [ "$RC" = 0 ] && [ -f "$B" ] || break
    mg_pack < "$B" || { RC=$?; break; }
    sed 's/^/- /' "$B" | mg_holds || { RC=1; break; }
    MG_DID=$((MG_DID + 1)); mg_run prune-packed -q || RC=$?
  done
  rm -f -- "$MGT"/loose.*; exec {FD}>&-
  return "$RC"
}
mg_packs(){ # the small packs into one, step by step, until each pack left is bigger than all the smaller ones together
  local P S
  while S=$(mg_step_mb); do
    for P in "$PD"/pack-*.idx; do
      P=${P%.idx}; [ -f "$P.pack" ] && [ ! -e "$P.keep" ] && [ ! -e "$P.mtimes" ] && [ ! -e "$P.promisor" ] || continue
      mg_name "${P##*/}" && stat -c "%s ${P##*/}" -- "$P.pack"
    done | sort -n | awk -v m="$((S * 1048576))" '{ s[NR] = $1; p[NR] = $2; if ($1 < t) last = NR; t += $1 }
      END { for (i = 1; i <= last && b + s[i] <= m; i++) b += s[i]; for (j = 1; i > 2 && j < i; j++) print p[j] }' > "$MGT/old"
    [ -s "$MGT/old" ] || return 0
    mg_pack --stdin-packs < <(sed 's/$/.pack/' "$MGT/old") || return
    while read -r P; do mg_ids "$PD/$P.idx"; done < "$MGT/old" | mg_holds || return 1
    { echo "$NEW"; cat -- "$MGT/old"; } > "$M/fabd-gc.old.new" && sync -d -- "$M/fabd-gc.old.new" && mv -f -- "$M/fabd-gc.old.new" "$M/fabd-gc.old" && sync -d -- "$M" || return 1
    MG_DID=$((MG_DID + 1)); mg_drop || return
  done
}
mg_size(){ git -C "$M" count-objects -v 2>/dev/null | awk '{ v[$1] = $2 } END { if (!("size-pack:" in v)) exit 1; print v["packs:"], v["size:"], v["size-pack:"] }'; }
mirror_packs(){ # the mirror $M, $N0 packs, $L0 KiB loose, $P0 KiB packed
  local RC=0 N1 L1 P1 WHY= PD="$M/objects/pack" NEW MGT MG_DID=0 MG_END=$((SECONDS + MG_S)) K=${M##*/}; K=${K%.git}
  local -x LC_ALL=C GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
  if [ "$DRY" = 1 ]; then took packs 0 "$M" "$N0 packs and $((L0 >> 10)) MB of loose objects, to be packed; no object goes"; return 0; fi
  MGT=$(mktemp -d) || return 1
  # The rest of the pass only counts: it may as well be idle.
  renice -n 19 -p "$BASHPID" >/dev/null 2>&1; ! command -v ionice >/dev/null 2>&1 || ionice -c3 -p "$BASHPID" 2>/dev/null
  mg_loose || RC=$?
  # A loose object that does not pack stays for a later pass; the packs need not wait for it.
  case "$RC" in 0|1|128) mg_packs || RC=$?;; esac
  rm -rf -- "$MGT"
  case "$RC" in
    0) ;;
    75) WHY=", stopped: a push goes first";;
    124) WHY=", stopped: node.mirror_gc_s $MG_S is over";;
    137) WHY=", stopped: git was killed, by its time or by the node's memory";;
    *) WHY=", FAILED with $RC"; FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="mirror-packs: mirror $K did not pack; nothing of it is lost";;
  esac
  [ "$RC" != 0 ] || rm -f -- "$M/fabd-gc.stamp"  # whole: the next time takes full steps again
  [ "$MG_DID" -gt 0 ] || [ "$RC" = 0 ] || [ "$RC" = 75 ] || echo $(($(mg_step_mb) / 2 + 1)) > "$M/fabd-gc.stamp"
  read -r N1 L1 P1 < <(mg_size) || return 1
  MG_B=$(((L0 + P0 - L1 - P1) * 1024))
  echo "class mirror-packs: $K $N0 -> $N1 packs, $(((L0 + P0) >> 10)) -> $(((L1 + P1) >> 10)) MB in $((SECONDS - MG_END + MG_S)) s$WHY"
  [ "$MG_B" -gt 0 ] || return 0
  FREED_ALL=$((FREED_ALL + MG_B)); echo "class mirrors: freed $MG_B bytes in 1 tree(s)"
  took packs "$MG_B" "$M" "$N0 packs and $((L0 >> 10)) MB of loose objects packed again; no object went"
}
if [ "$MG_S" -gt 0 ] && [ "$MG_THR" -gt 0 ] && [ "$WAITER_MB" -eq 0 ] && [ "$RAM_MB" -eq 0 ] && [ -d "$MD" ] && [ ! -L "$MD" ]; then
  MG_BIG=
  for M in "$MD"/*.git; do
    [ -f "$M/HEAD" ] && [ ! -L "$M" ] || continue
    if [ "$DRY" = 0 ]; then
      PD="$M/objects/pack"; rm -f -- "$PD"/tmp_*
      # What a push that died left: a live one holds the lock.
      for D in "$M"/objects/tmp_objdir-*; do
        [ ! -d "$D" ] || ( flock -n 8 && rm -rf -- "$M"/objects/tmp_objdir-* ) 8>>"$M.lock"
        break
      done
      mg_drop || continue
    fi
    read -r N0 L0 P0 < <(mg_size) || continue
    [ "$N0" -gt "$MG_PACKS" ] || [ "$L0" -gt $((MG_LOOSE * 1024)) ] || continue
    TRIED=0; [ ! -s "$M/fabd-gc.stamp" ] || [ -z "$(find "$M/fabd-gc.stamp" -newermt "@$((NOW - 86400))" 2>/dev/null)" ] || TRIED=1
    printf -v MG_BIG '%s%s\n' "$MG_BIG" "$TRIED $((L0 + P0)) $N0 $L0 $P0 $M"
  done
  if [ -n "$MG_BIG" ]; then
    read -r _ _ N0 L0 P0 M < <(printf '%s' "$MG_BIG" | sort -k1,1n -k2,2nr)
    mirror_packs || { FAIL=$((FAIL + 1)); [ -n "$FAIL_WHY" ] || FAIL_WHY="mirror-packs: $M does not read"; }
  fi
fi
# A pass a waiting job called sizes the store too, over its fill line or not: what it could not free is what that job waits on.
if [ "$STORE_B" -lt 0 ] && { [ "$WAITER_MB" -gt 0 ] || [ "$RAM_MB" -gt 0 ]; }; then size_store; fi
[ "$BN" = 0 ] || echo "class blobs: freed $BB bytes in $BN tree(s)"
[ -z "$ROWS" ] || echo "class target: freed $TGT_B bytes in $TGT_N tree(s)"
[ "$HMV_N" = 0 ] || echo "class cache_moved: freed $HMV_B bytes in $HMV_N tree(s)"
[ -z "$CROWS" ] || { echo "class cache: freed $CACHE_B bytes in $CACHE_N tree(s)"; rm -f -- "$ENT" "$CROWS" "$CROWS.may"; }
[ -z "$ROWS" ] || rm -f -- "$ROWS" "$ROWS.order"
keep_end(){
  local K=$1 WHEN AT NOW MT DAY
  [ -f "$K" ] && [ ! -L "$K" ] && [ -r "$K" ] || return 0
  printf -v NOW '%(%s)T' -1
  WHEN=$(sed -n 's/^until[[:space:]]\{1,\}\(.*[^[:space:]]\)[[:space:]]*$/\1/p' "$K" 2>/dev/null | tail -n 1)
  if [ -z "$WHEN" ]; then
    MT=$(stat -c %Y -- "$K" 2>/dev/null) || return 0
    AT=$((MT + 7 * 86400)); [ "$AT" -ge $((NOW + 86400)) ] || AT=$((NOW + 86400))
    WHEN=$(date -u -d "@$AT" +%FT%TZ) || return 0
    echo "keep: $K names no end; it holds until $WHEN (write a line 'until <date>' to change that)"
    # Nodes hold keeps made read-only (mode 400): the owner's own write bit is set first.
    [ "$DRY" = 1 ] || { { [ -w "$K" ] || chmod u+w -- "$K"; } && printf '\nuntil %s\n' "$WHEN" >> "$K"; } 2>/dev/null ||
      echo "keep: $K holds: its end could not be written"
    return 0
  fi
  DAY=$WHEN; [[ $WHEN != ????-??-?? ]] || DAY="$WHEN 23:59:59"
  if [[ $WHEN == [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]* ]] && AT=$(date -u -d "$DAY" +%s 2>/dev/null); then
    [ "$AT" -lt "$NOW" ] || return 0
    echo "keep: $K ended $WHEN"
    # Taking the keep is no use of the folder it lay in: that folder's own age stays.
    MT=$(stat -c %Y -- "${K%/*}" 2>/dev/null) || return 0
    took keep 0 "$K" "its end $WHEN is past"; rm_one "$K"
    [ "$DRY" = 1 ] || touch -c -d "@$MT" -- "${K%/*}" 2>/dev/null
  else echo "keep: $K holds, its end does not read ($WHEN)"; fi
}
keep_ends(){
  local ROOT K N
  for ROOT in "$H/target" "$H/target-ram" ${OV_T:+"$OV_T"}; do
    [ -d "$ROOT" ] && [ ! -L "$ROOT" ] || continue
    while IFS= read -r -d '' K; do
      N=${K#"$ROOT/"}; slot_reap "$ROOT/${N%%/*}" keep_end "$K"
    done < <(find "$ROOT" -mindepth 2 -maxdepth 3 -name .fab-keep -print0 2>/dev/null)
  done
  while IFS= read -r -d '' K; do keep_end "$K"; done < <(find "$H/cache" -mindepth 2 -maxdepth 4 -name .fab-keep -print0 2>/dev/null)
  out_root_ok || return 0
  while IFS= read -r -d '' K; do
    out_held_without_keep "${K%/*}" || keep_end "$K"
  done < <(find "$OUTD" -mindepth 2 -maxdepth 2 -name .fab-keep -print0 2>/dev/null)
}
[ "$RULES_WAIT" = 1 ] || keep_ends
if [ "$DRY" = 0 ] && [ -f "$TOOK" ] && [ ! -L "$TOOK" ]; then tail -n 5000 -- "$TOOK" | sed 's/^/gc-took: /' && rm -f -- "$TOOK"; fi
DISK_INFO=$(df -PB1 -- "$H" 2>/dev/null | awk 'NR==2{print "disk_used_bytes=" $3, "disk_size_bytes=" $2}')
echo "gc-sum: freed_bytes=$FREED_ALL store_bytes=${STORE_B:--1} $DISK_INFO"
mark end; echo "gc: seconds by step end:$MARKS"
TIMES=$(mktemp) && { times > "$TIMES"; echo "gc: node cpu $(tr '\n' ' ' < "$TIMES")"; rm -f -- "$TIMES"; }
[ "$FAIL" = 0 ] || { echo "gc: $FAIL reap(s) FAILED: $FAIL_WHY"; exit 1; }
