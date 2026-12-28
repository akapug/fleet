set -u
export LC_ALL=C
ACTION="${1:-}"
shift || true

H=${FAB_HOT_BASE:-$R/hot}; [ -e "$H" ] || H=$R
L="$HOME/fab/logs"
OUTD="$HOME/fab/out"
ME_U=$(id -u 2>/dev/null)
NOW=$(date +%s 2>/dev/null || echo 0)
TAB=$(printf '\t')

out_key_ok() { case "$1" in ''|.|*..*|*/*|*\\*) return 1;; esac; }

out_root_ok() {
  local RR OR
  [ -d "$OUTD" ] && [ ! -L "$OUTD" ] || { OUT_WHY="out root $OUTD is not a real directory"; return 1; }
  RR=$(realpath -e -- "$R" 2>/dev/null) && OR=$(realpath -e -- "$OUTD" 2>/dev/null) || { OUT_WHY="out root $OUTD does not resolve"; return 1; }
  case "$OR/" in "$RR/"?*) return 0;; esac
  OUT_WHY="out root $OUTD resolves to $OR, outside the node root $RR"; return 1
}

holds_mount() {
  local RP TABLE AT
  RP=$(realpath -e -- "$1" 2>/dev/null) && TABLE=$(cat /proc/self/mountinfo 2>/dev/null) && [ -n "$TABLE" ] || return 0
  while read -r _ _ _ _ AT _; do
    printf -v AT '%b' "$AT"
    case "$AT" in "$RP"/*) return 0;; esac
  done <<< "$TABLE"
  return 1
}

socket_retained() {
  local S="$H/jobs/$1/socket-retained"
  [ -e "$S" ] || [ -L "$S" ] || [ -e "$L/$1.socket-retained" ] || [ -L "$L/$1.socket-retained" ]
}

att_live() {
  local P="" M="" CT=""
  case "$1" in ''|.*|*/*) return 1;; esac
  if [ -e "$R/claims/$1" ] && [ ! -e "$L/$1.exit" ]; then
    read -r P < "$L/$1.pid" 2>/dev/null
    case "$P" in ''|*[!0-9]*) P=;; esac
    [ -n "$P" ] && kill -0 "$P" 2>/dev/null && return 0
    if [ -r "$L/$1.mpid" ] && read -r M < "$L/$1.mpid"; then
      case "$M" in ''|*[!0-9]*) return 0;; esac
      if [ -r "/proc/$M/cmdline" ] && tr '\0' '\n' < "/proc/$M/cmdline" 2>/dev/null | grep -Fxq -- "$1"; then return 0; fi
    fi
    if [ -z "$P" ]; then
      CT=$(stat -c %Y -- "$R/claims/$1" 2>/dev/null) || return 0
      case "$CT" in ''|*[!0-9]*) return 0;; esac
      [ "$NOW" -gt 0 ] && [ $((NOW - CT)) -ge "$CGRACE" ] || return 0
    fi
  fi
  [ -e "$L/$1.spec" ] && [ ! -e "$L/$1.exit" ] && [ ! -e "$L/$1.orphaned" ]
}

# Acquire exclusive non-blocking lock on plain directory $1; expose LOCK_FD and LOCK_DI (dev:inode of the locked fd)
# to the callback so post-quarantine claimed_eligible proves the renamed inode matches the held lock.
lock_dir() {
  local D=$1 T FD RC; shift
  LOCK_FD=; LOCK_DI=
  [ ! -L "$D" ] && [ -d "$D" ] || { LOCK_WHY="not a plain directory"; return 75; }
  { exec {FD}<"$D"; } 2>/dev/null || { LOCK_WHY="it does not open"; return 75; }
  T=$(stat -f -c %T -- "/proc/self/fd/$FD" 2>/dev/null)
  case "$T" in ext2/ext3|btrfs|xfs|tmpfs|zfs|f2fs|bcachefs) ;; *)
    exec {FD}<&-; LOCK_WHY="other boxes may not see locks on ${T:-an unread filesystem}"; return 75;; esac
  if flock -xn "$FD" 2>/dev/null && [ ! -L "$D" ] && [ "$D" -ef "/proc/self/fd/$FD" ]; then
    LOCK_DI=$(stat -L -c '%d:%i' -- "/proc/self/fd/$FD" 2>/dev/null)
    if [ -n "$LOCK_DI" ] && [ "$(stat -c '%d:%i' -- "$D" 2>/dev/null)" = "$LOCK_DI" ]; then
      LOCK_FD="$FD"
      "$@"; RC=$?
    else
      LOCK_WHY="inode identity did not match lock fd"; RC=75
    fi
  else
    LOCK_WHY="in use"; RC=75
  fi
  exec {FD}<&-
  LOCK_FD=; LOCK_DI=
  return "$RC"
}

rm_tree() {
  rm -rf --one-file-system -- "$1" 2>/dev/null
  [ -e "$1" ] || [ -L "$1" ] || return 0
  [ -d "$1" ] && [ ! -L "$1" ] || return 1
  if [ -z "$(find "$1" ! -user "$ME_U" -print -quit 2>/dev/null)" ]; then
    find "$1" -xdev -type d -user "$ME_U" ! -perm -u=rwx -exec chmod u+rwx -- {} + 2>/dev/null || true
    rm -rf --one-file-system -- "$1" 2>/dev/null
    [ -e "$1" ] || [ -L "$1" ] || return 0
  fi
  return 1
}

vol_ok() {
  local V="$1" P PR
  VOL_WHY=
  case "$V" in /*) ;; *) VOL_WHY="cold volume path must be absolute"; return 1;; esac
  case "$V" in *..* ) VOL_WHY="cold volume path must not contain .."; return 1;; esac
  [ ! -L "$V" ] && [ -d "$V" ] || { VOL_WHY="cold volume $V is missing or a symlink"; return 1; }
  VR=$(realpath -e -- "$V" 2>/dev/null) || { VOL_WHY="cold volume $V does not resolve"; return 1; }
  for P in "$R" "$HOME" "$H" "${FABD_LOGIN_HOME:-}"; do
    [ -n "$P" ] || continue
    PR=$(realpath -m -- "$P" 2>/dev/null) || continue
    case "$VR/" in "$PR/"*) VOL_WHY="cold volume $VR sits inside $PR"; return 1;; esac
    case "$PR/" in "$VR/"*) VOL_WHY="cold volume $VR holds $PR"; return 1;; esac
  done
  return 0
}

cold_seg_ok() {
  local SEG="$1" EXP="$2" VMOUNT="$3" CREATE="$4"
  if [ "$CREATE" = 1 ] && [ ! -e "$SEG" ] && [ ! -L "$SEG" ]; then
    mkdir -m 0700 -- "$SEG" 2>/dev/null || { PARENT_WHY="cannot create $SEG"; return 1; }
  fi
  [ ! -L "$SEG" ] && [ -d "$SEG" ] &&
    [ "$(stat -c '%u' -- "$SEG" 2>/dev/null)" = "$ME_U" ] &&
    [ "$(realpath -e -- "$SEG" 2>/dev/null)" = "$EXP" ] &&
    [ "$(stat -c '%d %m' -- "$SEG" 2>/dev/null)" = "$VMOUNT" ] || {
      PARENT_WHY="$SEG is not an owned plain directory on the cold volume mount"; return 1
    }
}

# Validate every parent segment ($VR -> $VR/fab-out -> $VR/fab-out/$SRC_HOST) as real non-symlink directories owned by
# $ME_U on the same mount as $VR (creating missing segments with mkdir -m 0700 when CREATE=1). Sets COLD_ROOT, DEST_DEV,
# DEST_MOUNT. Refuses symlinked or cross-mount parents so two volumes cannot resolve to the same final directory.
cold_parent_check() {
  local ROOT_V="$1" ORIGIN="$2" CREATE="${3:-0}" BASE ODIR VMOUNT
  PARENT_WHY=
  out_key_ok "$ORIGIN" || { PARENT_WHY="invalid origin host key"; return 1; }
  [ ! -L "$ROOT_V" ] && [ -d "$ROOT_V" ] || { PARENT_WHY="cold volume is not a plain directory"; return 1; }
  VMOUNT=$(stat -c '%d %m' -- "$ROOT_V" 2>/dev/null) || { PARENT_WHY="cold volume mount unreadable"; return 1; }
  BASE="$ROOT_V/fab-out"
  cold_seg_ok "$BASE" "$ROOT_V/fab-out" "$VMOUNT" "$CREATE" || return 1
  ODIR="$BASE/$ORIGIN"
  cold_seg_ok "$ODIR" "$ROOT_V/fab-out/$ORIGIN" "$VMOUNT" "$CREATE" || return 1
  COLD_ROOT="$ODIR"
  DEST_DEV=$(stat -c '%d' -- "$COLD_ROOT" 2>/dev/null) || { PARENT_WHY="actual destination device unreadable"; return 1; }
  DEST_MOUNT="$VMOUNT"
  return 0
}

df_floor_ok() {
  local P="$1" NEED_KIB="$2" FLOOR_KIB="$3" AVAIL
  AVAIL=$(df -Pk -- "$P" 2>/dev/null | awk 'NR==2 && $4 ~ /^[0-9]+$/ {print $4}')
  [ -n "$AVAIL" ] || { DF_WHY="df of $P unreadable"; return 1; }
  if awk -v a="$AVAIL" -v n="$NEED_KIB" -v f="$FLOOR_KIB" 'BEGIN { exit !(a + 0 >= n + 0 + f + 0) }'; then
    return 0
  fi
  DF_WHY="cold volume $P has $((AVAIL / 1048576))G free, needs $(((NEED_KIB + FLOOR_KIB + 1048575) / 1048576))G (including floor)"
  return 1
}

cm_print() { ( set -o pipefail; find "$1" -printf '%P %s %T@\0' | sort -z | cksum ) 2>/dev/null; }
held_list() { ( set -o pipefail; cd -- "$1" && find . ! -path '.' ! -path './.fab-cold-output' ! -path './.fab-fetched' \( \( -type f -printf 'f %m %s %T@ %P\0' \) -o \( -type l -printf 'l %l %P\0' \) -o -printf '%y %m %P\0' \) | sort -z | sha256sum | awk '{print $1}' ) 2>/dev/null; }
# Regular-file content checksums (excluding cold custody & receipt sidecars).
cm_sums() { ( set -o pipefail; cd -- "$1" && find . -type f ! -path './.fab-cold-output' ! -path './.fab-fetched' -print0 | sort -z | xargs -0 -r sha256sum | sha256sum | awk '{print $1}' ) 2>/dev/null; }
# Fetch-visible tree structure digest: manifest + everything under tree/ (files: lower 3 octal mode digits + size +
# path, symlinks: target + path, dirs: lower 3 octal mode digits + path), excluding root custody/project sidecars
# (.fab-project, .fab-cold-output, .fab-fetched). Matches Rust verify_tar_against_manifest.
tree_meta() {
  ( set -o pipefail; cd -- "$1" &&
    find . \( -path './.fabd-artifacts.json' -o -path './tree' -o -path './tree/*' \) \
      \( \( -type f -printf 'f %m %s %P\0' \) -o \
         \( -type l -printf 'l %l %P\0' \) -o \
         \( -type d -printf 'd %m %P\0' \) -o \
         -printf '%y %m %P\0' \) |
    while IFS= read -r -d '' rec; do
      case "$rec" in
        'f '*|'d '*)
          t=${rec%% *}; r=${rec#* }; m=${r%% *}; rest=${r#* }
          printf '%s %03o %s\0' "$t" "$((8#$m & 0777))" "$rest"
          ;;
        *) printf '%s\0' "$rec" ;;
      esac
    done | sort -z | sha256sum | awk '{print $1}' ) 2>/dev/null
}

no_escaping_links() {
  local ROOT="$1" TR="$1/tree" LP TARGET RESOLV
  [ ! -e "$TR" ] || { [ -d "$TR" ] && [ ! -L "$TR" ]; } || return 1
  local TR_REAL=
  [ -d "$TR" ] && TR_REAL=$(realpath -e -- "$TR" 2>/dev/null) || true
  while IFS= read -r -d '' LP; do
    case "$LP" in "$TR"/*) ;; *) return 1;; esac
    TARGET=$(readlink -- "$LP" 2>/dev/null) || return 1
    case "$TARGET" in /*) return 1;; esac
    [ -n "$TR_REAL" ] || return 1
    RESOLV=$(realpath -m -- "${LP%/*}/$TARGET" 2>/dev/null) || return 1
    case "$RESOLV/" in "$TR_REAL/"*) ;; *) return 1;; esac
  done < <(find "$ROOT" -type l -print0 2>/dev/null)
  return 0
}

out_held_fast() {
  local D="$1" B="${1##*/}"
  [ -L "$D" ] || [ ! -d "$D" ] || ! out_key_ok "$B" ||
    [ -e "$D/.fab-gate-authority" ] || [ -L "$D/.fab-gate-authority" ] ||
    [ -e "$D/.fab-keep" ] || [ -L "$D/.fab-keep" ] ||
    [ -e "$D/.fab-fetched" ] || [ -L "$D/.fab-fetched" ] ||
    socket_retained "$B" || att_live "$B" ||
    { [ -e "$L/$B.spec" ] && [ ! -e "$L/$B.exit" ]; } ||
    holds_mount "$D"
}

manifest_sha() {
  local M="$1/.fabd-artifacts.json" S
  [ -f "$M" ] && [ ! -L "$M" ] && [ -r "$M" ] || return 1
  S=$(sha256sum < "$M" 2>/dev/null) || return 1
  S=${S%% *}
  case "$S" in [0-9a-f]*) [ "${#S}" = 64 ] && printf '%s\n' "$S" && return 0;; esac
  return 1
}

# Affirmative ownership proof for a cold output directory $1 under origin $2 and attempt key $3:
# requires BOTH a regular login-owned .fabd-artifacts.json declaring v=1 and attempt_id=$3, AND a regular login-owned
# .fab-cold-output marker written by fab cold publish naming exact (v1, origin, attempt, manifest_sha256).
write_cold_marker() {
  local DIR="$1" ORIGIN="$2" ATT="$3" MSHA="$4"
  printf 'v1\t%s\t%s\t%s\n' "$ORIGIN" "$ATT" "$MSHA" > "$DIR/.fab-cold-output" && chmod 0600 -- "$DIR/.fab-cold-output"
}

cold_owned() {
  local D="$1" ORIGIN="$2" ATT="$3" M="$1/.fabd-artifacts.json" C="$1/.fab-cold-output" MSHA LINE
  [ ! -L "$D" ] && [ -d "$D" ] && [ "$(stat -c '%u' -- "$D" 2>/dev/null)" = "$ME_U" ] || return 1
  [ ! -L "$M" ] && [ -f "$M" ] && [ "$(stat -c '%u' -- "$M" 2>/dev/null)" = "$ME_U" ] || return 1
  [ ! -L "$C" ] && [ -f "$C" ] && [ "$(stat -c '%u' -- "$C" 2>/dev/null)" = "$ME_U" ] || return 1
  MSHA=$(manifest_sha "$D") || return 1
  grep -Fq "\"attempt_id\":\"$ATT\"" "$M" 2>/dev/null || grep -Fq "\"attempt_id\": \"$ATT\"" "$M" 2>/dev/null || return 1
  LINE=$(cat -- "$C" 2>/dev/null) || return 1
  [ "$LINE" = "v1${TAB}${ORIGIN}${TAB}${ATT}${TAB}${MSHA}" ]
}

# Restored from node_gc_remote.sh:84-98: verify quarantine parent identity + mode, canonical owned directory,
# exact inode match against the held lock fd (LOCK_FD / LOCK_DI), no mount inside, original name gone, and no holds.
claim_parent_current() {
  local parent=${Q%/*}
  [ ! -L "$parent" ] && [ -d "$parent" ] &&
    [ "$(stat -c '%d:%i %u %a' -- "$parent" 2>/dev/null)" = "$QROOT_ID $ME_U 700" ]
}

claimed_base_eligible() {
  local QP
  claim_parent_current || { LEFT="the quarantine identity or permissions changed"; return 1; }
  QP=$(realpath -e -- "$Q" 2>/dev/null)
  if [ -L "$Q" ] || [ ! -d "$Q" ] || [ "$(stat -c %u -- "$Q" 2>/dev/null)" != "$ME_U" ] || [ "$QP" != "$Q" ]; then
    LEFT="the judged path was swapped (not a plain directory the login owns once quarantined)"; return 1
  fi
  if [ -z "${LOCK_FD:-}" ] || [ -z "${LOCK_DI:-}" ] || [ ! "$Q" -ef "/proc/self/fd/$LOCK_FD" ] || [ "$(stat -c '%d:%i' -- "$Q" 2>/dev/null)" != "$LOCK_DI" ]; then
    LEFT="the quarantined entry inode does not match the held lock ($LOCK_DI)"; return 1
  fi
  ! holds_mount "$Q" || { LEFT="a mount inside it, or none that reads"; return 1; }
  if [ -e "$D" ] || [ -L "$D" ] || [ -e "$Q/.fab-keep" ] || [ -L "$Q/.fab-keep" ] ||
     [ -e "$Q/.fab-gate-authority" ] || [ -L "$Q/.fab-gate-authority" ]; then
    LEFT="the claimed directory is no longer eligible"; return 1
  fi
  return 0
}

# Only restore an UNTOUCHED proven quarantine back to $D (never after rm_tree has started, and never if swapped).
restore_proven_quarantine() {
  if claim_parent_current && [ -n "${LOCK_FD:-}" ] && [ -n "${LOCK_DI:-}" ] &&
     [ "$Q" -ef "/proc/self/fd/$LOCK_FD" ] && [ "$(stat -c '%d:%i' -- "$Q" 2>/dev/null)" = "$LOCK_DI" ] &&
     [ ! -e "$D" ] && [ ! -L "$D" ]; then
    mv --no-copy -nT -- "$Q" "$D" 2>/dev/null || true
  fi
}

open_quarantine_root() {
  local QN="$1" EXP_MOUNT="$2"
  QR=; QROOT_ID=; QROOT_WHY=
  [ -e "$QN" ] || [ -L "$QN" ] || mkdir -m 0700 -- "$QN" 2>/dev/null
  if [ -L "$QN" ] || [ ! -d "$QN" ] || [ "$(stat -c '%u %a' -- "$QN" 2>/dev/null)" != "$ME_U 700" ]; then
    QROOT_WHY="quarantine invalid"; return 1
  fi
  QR=$(realpath -e -- "$QN" 2>/dev/null) || { QROOT_WHY="quarantine unresolvable"; return 1; }
  [ "$(stat -c '%d %m' -- "$QR" 2>/dev/null)" = "$EXP_MOUNT" ] || { QROOT_WHY="quarantine on another mount"; return 1; }
  QROOT_ID=$(stat -c '%d:%i' -- "$QR" 2>/dev/null) || { QROOT_WHY="quarantine identity unreadable"; return 1; }
  return 0
}

# Exclusive fresh staging dir under $COLD_ROOT (never pre-deletes any existing path); records PART_DI so
# cleanup_part and rollback_published_final only ever remove the exact proven inode created by this invocation.
make_staging_part() {
  PART=; PART_DI=
  PART=$(mktemp -d -- "$COLD_ROOT/.part.$ATT.XXXXXXXXXX" 2>/dev/null) || {
    echo "cannot create staging dir under $COLD_ROOT" >&2; return 1
  }
  chmod 0700 -- "$PART" 2>/dev/null || true
  PART_DI=$(stat -c '%d:%i %u' -- "$PART" 2>/dev/null)
  if [ -z "$PART_DI" ] || [ -L "$PART" ] || [ ! -d "$PART" ] ||
     [ "$(realpath -e -- "$PART" 2>/dev/null)" != "$PART" ] ||
     [ "$(stat -c '%d %m' -- "$PART" 2>/dev/null)" != "$DEST_MOUNT" ]; then
    PART=; PART_DI=
    echo "staging dir failed identity verification under $COLD_ROOT" >&2
    return 1
  fi
  return 0
}

cleanup_part() {
  [ -n "${PART:-}" ] && [ -n "${PART_DI:-}" ] && [ ! -L "$PART" ] && [ -d "$PART" ] &&
    [ "$(stat -c '%d:%i %u' -- "$PART" 2>/dev/null)" = "$PART_DI" ] &&
    [ "$(realpath -e -- "$PART" 2>/dev/null)" = "$PART" ] &&
    [ "$(stat -c '%d %m' -- "$PART" 2>/dev/null)" = "$DEST_MOUNT" ] || return 0
  rm_tree "$PART" 2>/dev/null || true
}

# Roll back a freshly published $FINAL only when it still matches our exact $PART_DI inode and cold ownership,
# under lock_dir + quarantine_and_remove (never raw rm_tree on an unproven path).
rollback_published_final() {
  [ "${CREATED:-0}" = 1 ] || return 0
  [ ! -L "$FINAL" ] && [ -d "$FINAL" ] &&
    [ "$(stat -c '%d:%i %u' -- "$FINAL" 2>/dev/null)" = "$PART_DI" ] &&
    [ "$(realpath -e -- "$FINAL" 2>/dev/null)" = "$COLD_ROOT/$ATT" ] &&
    [ "$(stat -c '%d %m' -- "$FINAL" 2>/dev/null)" = "$DEST_MOUNT" ] &&
    cold_owned "$FINAL" "$SRC_HOST" "$ATT" || return 0
  local D="$FINAL" QR QROOT_ID QROOT_WHY LOCK_WHY=""
  open_quarantine_root "$VR/fab-out/.gc-quarantine" "$DEST_MOUNT" || return 0
  rollback_claimed_eligible() {
    claimed_base_eligible || return 1
    [ "$(stat -c '%d:%i %u' -- "$Q" 2>/dev/null)" = "$PART_DI" ] || { LEFT="published inode mismatch"; return 1; }
    cold_owned "$Q" "$SRC_HOST" "$ATT" || { LEFT="published cold ownership check failed"; return 1; }
    return 0
  }
  rollback_locked() {
    local Q="$QR/rollback.$ATT.$NOW.$$" SZ LEFT=""
    [ "$(stat -c '%d:%i %u' -- "$D" 2>/dev/null)" = "$PART_DI" ] &&
      cold_owned "$D" "$SRC_HOST" "$ATT" || return 75
    quarantine_and_remove rollback_claimed_eligible
  }
  lock_dir "$D" rollback_locked || true
}

# Shared quarantine -> recheck -> measure -> recheck -> rm_tree sequence under an active lock_dir.
# Uses caller-scoped $D, $Q, $QROOT_ID, $LOCK_FD, $LOCK_DI; sets $SZ and $LOCK_WHY on return.
quarantine_and_remove() {
  local CHECK_FN="$1"
  LEFT=""
  [ ! -e "$Q" ] && [ ! -L "$Q" ] || { LOCK_WHY="quarantine entry exists"; return 1; }
  if ! mv --no-copy -nT -- "$D" "$Q" 2>/dev/null || [ -e "$D" ] || [ -L "$D" ]; then
    LOCK_WHY="quarantine move failed"; return 1
  fi
  if ! "$CHECK_FN"; then
    restore_proven_quarantine
    LOCK_WHY="$LEFT"; return 1
  fi
  SZ=$(du -sb -- "$Q" 2>/dev/null | awk '{print $1}'); SZ=${SZ:-0}
  if ! "$CHECK_FN"; then
    restore_proven_quarantine
    LOCK_WHY="$LEFT"; return 1
  fi
  # Never restore a partial tree back to $D once rm_tree has started.
  if ! rm_tree "$Q"; then
    LOCK_WHY="remove failed; partial tree left in custody at $Q"; return 1
  fi
  return 0
}

case "$ACTION" in
  list)
    AGE_S="${1:-0}"; CGRACE="${2:-3600}"
    case "$AGE_S" in ''|*[!0-9]*) AGE_S=0;; esac
    case "$CGRACE" in ''|*[!0-9]*) CGRACE=3600;; esac
    [ -d "$OUTD" ] || exit 0
    OUT_WHY=
    out_root_ok || { echo "ERR${TAB}$OUT_WHY" >&2; exit 1; }
    CUT=$((NOW - AGE_S))
    for D in "$OUTD"/*; do
      [ -e "$D" ] || [ -L "$D" ] || continue
      out_held_fast "$D" && continue
      B=${D##*/}
      MSHA=$(manifest_sha "$D") || continue
      MT=$(stat -c '%Y' -- "$D" 2>/dev/null) || continue
      case "$MT" in ''|*[!0-9]*) continue;; esac
      [ "$MT" -lt "$CUT" ] || continue
      SZ=$(du -sb -- "$D" 2>/dev/null | awk '{print $1}') || continue
      case "$SZ" in ''|*[!0-9]*) continue;; esac
      DEV=$(stat -c '%d' -- "$D" 2>/dev/null) || continue
      JID=$(sed -n 's/.*"job_id":"\([^"]*\)".*/\1/p' "$D/.fabd-artifacts.json" 2>/dev/null | head -1)
      printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$MT" "$B" "$SZ" "$DEV" "$MSHA" "$JID"
    done | sort -t "$TAB" -k1,1n
    ;;

  room)
    vol_ok "$1" || { echo "$VOL_WHY" >&2; exit 1; }
    df -Pk -- "$VR" 2>/dev/null | awk 'NR==2 && $4 ~ /^[0-9]+$/ {print "ROOM\t" $4}'
    ;;

  foreign)
    SELF="$2"
    vol_ok "$1" || { echo "$VOL_WHY" >&2; exit 1; }
    for D in "$VR"/fab-out/*/*; do
      ODIR=${D%/*}; OB=${ODIR##*/}; B=${D##*/}
      [ "$OB" != "$SELF" ] && [ ! -L "$ODIR" ] && out_key_ok "$OB" && out_key_ok "$B" && cold_owned "$D" "$OB" "$B" || continue
      [ ! -e "$D/.fab-keep" ] && [ ! -e "$D/.fab-gate-authority" ] || continue
      MSHA=$(manifest_sha "$D") && MT=$(stat -c '%Y' -- "$D" 2>/dev/null) || continue
      SZ=$(du -sb -- "$D" 2>/dev/null | awk '{print $1}')
      DEV=$(stat -c '%d' -- "$D" 2>/dev/null) || continue
      case "$SZ" in ''|*[!0-9]*) continue;; esac
      JID=$(sed -n 's/.*"job_id":"\([^"]*\)".*/\1/p' "$D/.fabd-artifacts.json" 2>/dev/null | head -1)
      printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$MT" "$B" "$SZ" "$DEV" "$MSHA" "$JID" "$OB" "$ODIR"
    done | sort -t "$TAB" -k1,1n
    ;;

  copy_local)
    ATT="$1"; VOL="$2"; SRC_HOST="$3"; FLOOR_KIB="$4"; EXP_MSHA="$5"; NEED_KIB="$6"; CGRACE="${7:-3600}"
    OUT_WHY=
    out_root_ok || { echo "$OUT_WHY" >&2; exit 1; }
    out_key_ok "$ATT" && out_key_ok "$SRC_HOST" || { echo "invalid attempt or host key" >&2; exit 1; }
    vol_ok "$VOL" || { echo "$VOL_WHY" >&2; exit 1; }
    cold_parent_check "$VR" "$SRC_HOST" 1 || { echo "$PARENT_WHY" >&2; exit 1; }
    SRC="$OUTD/$ATT"
    [ ! -L "$SRC" ] && [ -d "$SRC" ] || { echo "source output missing or symlink" >&2; exit 1; }
    SRC_DEV=$(stat -c '%d' -- "$SRC" 2>/dev/null) || { echo "source device unreadable" >&2; exit 1; }
    [ "$SRC_DEV" != "$DEST_DEV" ] || { echo "cold destination $COLD_ROOT is on the same device as fast output $SRC" >&2; exit 1; }
    DF_WHY=
    df_floor_ok "$COLD_ROOT" "$NEED_KIB" "$FLOOR_KIB" || { echo "$DF_WHY" >&2; exit 1; }

    FINAL="$COLD_ROOT/$ATT"
    make_staging_part || exit 1
    { exec {SFD}<"$SRC"; } 2>/dev/null || { cleanup_part; echo "cannot open source output" >&2; exit 1; }
    if ! flock -s -w 10 "$SFD" 2>/dev/null || [ ! -d "$SRC" ] || [ -L "$SRC" ] || [ ! "$SRC" -ef "/proc/self/fd/$SFD" ]; then
      exec {SFD}<&-; cleanup_part; echo "source output locked or replaced" >&2; exit 75
    fi
    if out_held_fast "$SRC"; then
      exec {SFD}<&-; cleanup_part; echo "source output became held or received" >&2; exit 75
    fi
    GOT_MSHA=$(manifest_sha "$SRC") || { exec {SFD}<&-; cleanup_part; echo "source manifest unreadable" >&2; exit 1; }
    if [ "$GOT_MSHA" != "$EXP_MSHA" ]; then
      exec {SFD}<&-; cleanup_part; echo "source manifest digest changed" >&2; exit 1
    fi
    if ! no_escaping_links "$SRC"; then
      exec {SFD}<&-; cleanup_part; echo "source output contains escaping symlink" >&2; exit 1
    fi
    SRC_FP=$(cm_print "$SRC") && [ -n "$SRC_FP" ] || { exec {SFD}<&-; cleanup_part; echo "source fingerprint failed" >&2; exit 1; }
    SRC_LIST=$(held_list "$SRC") && [ -n "$SRC_LIST" ] || { exec {SFD}<&-; cleanup_part; echo "source listing failed" >&2; exit 1; }
    SRC_SUMS=$(cm_sums "$SRC") && [ -n "$SRC_SUMS" ] || { exec {SFD}<&-; cleanup_part; echo "source checksums failed" >&2; exit 1; }
    SRC_META=$(tree_meta "$SRC") && [ -n "$SRC_META" ] || { exec {SFD}<&-; cleanup_part; echo "source structure digest failed" >&2; exit 1; }
    if ! cp -a -- "$SRC/." "$PART/" 2>/dev/null; then
      exec {SFD}<&-; cleanup_part; echo "copy to $PART failed" >&2; exit 1
    fi
    exec {SFD}<&-

    if [ -e "$PART/.fab-fetched" ] || [ -L "$PART/.fab-fetched" ]; then
      cleanup_part; echo "staging copy unexpectedly contains .fab-fetched" >&2; exit 1
    fi
    PART_MSHA=$(manifest_sha "$PART") || { cleanup_part; echo "copied manifest unreadable" >&2; exit 1; }
    PART_LIST=$(held_list "$PART") || { cleanup_part; echo "copied listing failed" >&2; exit 1; }
    PART_SUMS=$(cm_sums "$PART") || { cleanup_part; echo "copied checksums failed" >&2; exit 1; }
    PART_META=$(tree_meta "$PART") || { cleanup_part; echo "copied structure digest failed" >&2; exit 1; }
    if [ "$PART_MSHA" != "$EXP_MSHA" ] || [ "$PART_LIST" != "$SRC_LIST" ] || [ "$PART_SUMS" != "$SRC_SUMS" ] || [ "$PART_META" != "$SRC_META" ]; then
      cleanup_part; echo "copy proof mismatch on $PART" >&2; exit 1
    fi
    write_cold_marker "$PART" "$SRC_HOST" "$ATT" "$EXP_MSHA" || { cleanup_part; echo "failed writing cold marker" >&2; exit 1; }
    if ! sync -f -- "$PART" 2>/dev/null; then
      cleanup_part; echo "sync of $PART failed" >&2; exit 1
    fi

    CREATED=0
    if [ -e "$FINAL" ] || [ -L "$FINAL" ]; then
      if cold_owned "$FINAL" "$SRC_HOST" "$ATT" &&
         [ ! -e "$FINAL/.fab-fetched" ] && [ ! -L "$FINAL/.fab-fetched" ] &&
         [ "$(manifest_sha "$FINAL" 2>/dev/null)" = "$EXP_MSHA" ] &&
         [ "$(cm_sums "$FINAL" 2>/dev/null)" = "$SRC_SUMS" ] &&
         [ "$(tree_meta "$FINAL" 2>/dev/null)" = "$SRC_META" ]; then
        cleanup_part
      else
        cleanup_part; echo "existing cold target $FINAL conflicts with verified complete tree" >&2; exit 1
      fi
    else
      if ! mv --no-copy -nT -- "$PART" "$FINAL" 2>/dev/null || [ -e "$PART" ]; then
        cleanup_part; echo "atomic publish to $FINAL failed" >&2; exit 1
      fi
      CREATED=1
      if [ -L "$FINAL" ] || [ ! -d "$FINAL" ] ||
         [ "$(stat -c '%d:%i %u' -- "$FINAL" 2>/dev/null)" != "$PART_DI" ] ||
         [ "$(realpath -e -- "$FINAL" 2>/dev/null)" != "$COLD_ROOT/$ATT" ] ||
         [ "$(stat -c '%d' -- "$FINAL" 2>/dev/null)" != "$DEST_DEV" ] ||
         [ "$(stat -c '%d %m' -- "$FINAL" 2>/dev/null)" != "$DEST_MOUNT" ] ||
         ! cold_owned "$FINAL" "$SRC_HOST" "$ATT"; then
        echo "published destination $FINAL failed parent/device verification" >&2; exit 1
      fi
      if ! sync -f -- "$FINAL" "$COLD_ROOT" 2>/dev/null; then
        rollback_published_final; echo "sync of $FINAL failed" >&2; exit 1
      fi
      if ! df_floor_ok "$COLD_ROOT" 0 "$FLOOR_KIB"; then
        rollback_published_final
        echo "$DF_WHY" >&2; exit 1
      fi
    fi
    printf 'OK\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$DEST_DEV" "$COLD_ROOT" "$EXP_MSHA" "$SRC_SUMS" "$SRC_META" "$SRC_FP" "$CREATED"
    ;;

  fingerprint)
    ATT="$1"; EXP_MSHA="$2"; CGRACE="${3:-3600}"
    OUT_WHY=
    out_root_ok || { echo "$OUT_WHY" >&2; exit 1; }
    out_key_ok "$ATT" || { echo "invalid attempt key" >&2; exit 1; }
    SRC="$OUTD/$ATT"
    [ ! -L "$SRC" ] && [ -d "$SRC" ] || { echo "source output missing or symlink" >&2; exit 1; }
    { exec {SFD}<"$SRC"; } 2>/dev/null || { echo "cannot open source output" >&2; exit 1; }
    if ! flock -s -w 10 "$SFD" 2>/dev/null || [ ! -d "$SRC" ] || [ -L "$SRC" ] || [ ! "$SRC" -ef "/proc/self/fd/$SFD" ]; then
      exec {SFD}<&-; echo "source output locked or replaced" >&2; exit 75
    fi
    if out_held_fast "$SRC"; then
      exec {SFD}<&-; echo "source output is held or received" >&2; exit 75
    fi
    GOT_MSHA=$(manifest_sha "$SRC") || { exec {SFD}<&-; echo "source manifest unreadable" >&2; exit 1; }
    if [ "$GOT_MSHA" != "$EXP_MSHA" ]; then
      exec {SFD}<&-; echo "source manifest digest changed" >&2; exit 1
    fi
    SRC_FP=$(cm_print "$SRC") && [ -n "$SRC_FP" ] || { exec {SFD}<&-; echo "source fingerprint failed" >&2; exit 1; }
    exec {SFD}<&-
    printf 'OK\t%s\n' "$SRC_FP"
    ;;

  unpack_remote)
    ATT="$1"; VOL="$2"; SRC_HOST="$3"; FLOOR_KIB="$4"; EXP_MSHA="$5"; NEED_KIB="$6"; EXP_SUMS="$7"; EXP_META="$8"
    out_key_ok "$ATT" && out_key_ok "$SRC_HOST" || { echo "invalid attempt or host key" >&2; exit 1; }
    vol_ok "$VOL" || { echo "$VOL_WHY" >&2; exit 1; }
    cold_parent_check "$VR" "$SRC_HOST" 1 || { echo "$PARENT_WHY" >&2; exit 1; }
    DF_WHY=
    df_floor_ok "$COLD_ROOT" "$NEED_KIB" "$FLOOR_KIB" || { echo "$DF_WHY" >&2; exit 1; }

    FINAL="$COLD_ROOT/$ATT"
    make_staging_part || exit 1

    if ! tar -xpf - -C "$PART" --no-same-owner 2>/dev/null; then
      cleanup_part; echo "tar unpack into $PART failed" >&2; exit 1
    fi
    if [ -e "$PART/.fab-fetched" ] || [ -L "$PART/.fab-fetched" ]; then
      cleanup_part; echo "unpacked archive contains forbidden .fab-fetched" >&2; exit 1
    fi
    if ! no_escaping_links "$PART"; then
      cleanup_part; echo "unpacked archive contains escaping symlink" >&2; exit 1
    fi
    PART_MSHA=$(manifest_sha "$PART") || { cleanup_part; echo "unpacked manifest missing or invalid" >&2; exit 1; }
    PART_SUMS=$(cm_sums "$PART") || { cleanup_part; echo "unpacked checksums failed" >&2; exit 1; }
    PART_META=$(tree_meta "$PART") || { cleanup_part; echo "unpacked structure digest failed" >&2; exit 1; }
    if [ "$PART_MSHA" != "$EXP_MSHA" ] || [ "$PART_SUMS" != "$EXP_SUMS" ] || [ "$PART_META" != "$EXP_META" ]; then
      cleanup_part; echo "unpacked complete-tree proof mismatch on $PART" >&2; exit 1
    fi
    write_cold_marker "$PART" "$SRC_HOST" "$ATT" "$EXP_MSHA" || { cleanup_part; echo "failed writing cold marker" >&2; exit 1; }
    if ! sync -f -- "$PART" 2>/dev/null; then
      cleanup_part; echo "sync of $PART failed" >&2; exit 1
    fi

    CREATED=0
    if [ -e "$FINAL" ] || [ -L "$FINAL" ]; then
      if cold_owned "$FINAL" "$SRC_HOST" "$ATT" &&
         [ ! -e "$FINAL/.fab-fetched" ] && [ ! -L "$FINAL/.fab-fetched" ] &&
         [ "$(manifest_sha "$FINAL" 2>/dev/null)" = "$EXP_MSHA" ] &&
         [ "$(cm_sums "$FINAL" 2>/dev/null)" = "$EXP_SUMS" ] &&
         [ "$(tree_meta "$FINAL" 2>/dev/null)" = "$EXP_META" ]; then
        cleanup_part
      else
        cleanup_part; echo "existing cold target $FINAL conflicts with verified complete tree" >&2; exit 1
      fi
    else
      if ! mv --no-copy -nT -- "$PART" "$FINAL" 2>/dev/null || [ -e "$PART" ]; then
        cleanup_part; echo "atomic publish to $FINAL failed" >&2; exit 1
      fi
      CREATED=1
      if [ -L "$FINAL" ] || [ ! -d "$FINAL" ] ||
         [ "$(stat -c '%d:%i %u' -- "$FINAL" 2>/dev/null)" != "$PART_DI" ] ||
         [ "$(realpath -e -- "$FINAL" 2>/dev/null)" != "$COLD_ROOT/$ATT" ] ||
         [ "$(stat -c '%d' -- "$FINAL" 2>/dev/null)" != "$DEST_DEV" ] ||
         [ "$(stat -c '%d %m' -- "$FINAL" 2>/dev/null)" != "$DEST_MOUNT" ] ||
         ! cold_owned "$FINAL" "$SRC_HOST" "$ATT"; then
        echo "published destination $FINAL failed parent/device verification" >&2; exit 1
      fi
      if ! sync -f -- "$FINAL" "$COLD_ROOT" 2>/dev/null; then
        rollback_published_final; echo "sync of $FINAL failed" >&2; exit 1
      fi
      if ! df_floor_ok "$COLD_ROOT" 0 "$FLOOR_KIB"; then
        rollback_published_final
        echo "$DF_WHY" >&2; exit 1
      fi
    fi
    printf 'OK\t%s\t%s\t%s\t%s\n' "$DEST_DEV" "$COLD_ROOT" "$EXP_MSHA" "$CREATED"
    ;;

  readback)
    ATT="$1"; VOL="$2"; SRC_HOST="$3"; EXP_MSHA="$4"; EXP_SUMS="$5"; EXP_META="$6"
    out_key_ok "$ATT" && out_key_ok "$SRC_HOST" || { echo "invalid attempt or host key" >&2; exit 1; }
    vol_ok "$VOL" || { echo "$VOL_WHY" >&2; exit 1; }
    cold_parent_check "$VR" "$SRC_HOST" 0 || { echo "$PARENT_WHY" >&2; exit 1; }
    FINAL="$COLD_ROOT/$ATT"
    [ ! -L "$FINAL" ] && [ -d "$FINAL" ] || { echo "cold output missing or symlink" >&2; exit 1; }
    { exec {RFD}<"$FINAL"; } 2>/dev/null || { echo "cannot open cold output" >&2; exit 1; }
    if ! flock -s -w 10 "$RFD" 2>/dev/null || [ ! -d "$FINAL" ] || [ -L "$FINAL" ] || [ ! "$FINAL" -ef "/proc/self/fd/$RFD" ]; then
      exec {RFD}<&-; echo "cold output locked or replaced" >&2; exit 75
    fi
    if ! cold_owned "$FINAL" "$SRC_HOST" "$ATT"; then
      exec {RFD}<&-; echo "cold output failed ownership marker check" >&2; exit 1
    fi
    if [ -e "$FINAL/.fab-fetched" ] || [ -L "$FINAL/.fab-fetched" ]; then
      exec {RFD}<&-; echo "cold output unexpectedly carries .fab-fetched" >&2; exit 1
    fi
    GOT_MSHA=$(manifest_sha "$FINAL") || { exec {RFD}<&-; echo "cold manifest unreadable" >&2; exit 1; }
    GOT_SUMS=$(cm_sums "$FINAL") || { exec {RFD}<&-; echo "cold checksums unreadable" >&2; exit 1; }
    GOT_META=$(tree_meta "$FINAL") || { exec {RFD}<&-; echo "cold structure digest unreadable" >&2; exit 1; }
    exec {RFD}<&-
    if [ "$GOT_MSHA" != "$EXP_MSHA" ] || [ "$GOT_SUMS" != "$EXP_SUMS" ] || [ "$GOT_META" != "$EXP_META" ]; then
      echo "cold read-back complete-tree verification mismatch" >&2; exit 1
    fi
    printf 'OK\n'
    ;;

  retire_fast)
    ATT="$1"; EXP_MSHA="$2"; EXP_FP="$3"; CGRACE="${4:-3600}"
    OUT_WHY=
    out_root_ok || { echo "$OUT_WHY" >&2; exit 1; }
    out_key_ok "$ATT" || { echo "invalid attempt key" >&2; exit 1; }
    D="$OUTD/$ATT"

    retire_claimed_eligible() {
      claimed_base_eligible || return 1
      if socket_retained "$ATT" || att_live "$ATT" || { [ -e "$L/$ATT.spec" ] && [ ! -e "$L/$ATT.exit" ]; } ||
         [ -e "$Q/.fab-fetched" ] || [ -L "$Q/.fab-fetched" ]; then
        LEFT="claimed fast output became held, live, or received"; return 1
      fi
      if [ "$(manifest_sha "$Q" 2>/dev/null)" != "$EXP_MSHA" ] || [ "$(cm_print "$Q" 2>/dev/null)" != "$EXP_FP" ]; then
        LEFT="claimed fast output manifest or tree changed"; return 1
      fi
      return 0
    }

    retire_fast_locked() {
      local QN="$R/gc-quarantine" QR QROOT_ID MOUNT Q SZ GOT_MSHA GOT_FP LEFT=""
      if [ -L "$D" ] || [ ! -d "$D" ]; then LOCK_WHY="no longer a plain directory"; return 75; fi
      if holds_mount "$D"; then LOCK_WHY="mount inside output"; return 75; fi
      if [ -e "$D/.fab-keep" ] || [ -L "$D/.fab-keep" ]; then LOCK_WHY=".fab-keep present"; return 75; fi
      if [ -e "$D/.fab-gate-authority" ] || [ -L "$D/.fab-gate-authority" ]; then LOCK_WHY=".fab-gate-authority present"; return 75; fi
      if socket_retained "$ATT"; then LOCK_WHY="socket-retained"; return 75; fi
      if att_live "$ATT" || { [ -e "$L/$ATT.spec" ] && [ ! -e "$L/$ATT.exit" ]; }; then LOCK_WHY="attempt is live"; return 75; fi
      if [ -e "$D/.fab-fetched" ] || [ -L "$D/.fab-fetched" ]; then LOCK_WHY="submitter receipt present"; return 75; fi
      GOT_MSHA=$(manifest_sha "$D") || { LOCK_WHY="manifest unreadable"; return 75; }
      if [ "$GOT_MSHA" != "$EXP_MSHA" ]; then LOCK_WHY="manifest changed before retire"; return 75; fi
      GOT_FP=$(cm_print "$D") || { LOCK_WHY="fingerprint unreadable"; return 75; }
      if [ "$GOT_FP" != "$EXP_FP" ]; then LOCK_WHY="output tree changed before retire"; return 75; fi

      MOUNT=$(stat -c '%d %m' -- "${D%/*}" 2>/dev/null) || { LOCK_WHY="cannot read mount"; return 1; }
      open_quarantine_root "$QN" "$MOUNT" || { LOCK_WHY="$QROOT_WHY"; return 1; }
      Q="$QR/out-offload.$ATT.$NOW.$$"
      quarantine_and_remove retire_claimed_eligible || return 1
      mkdir -p "$R/state" 2>/dev/null || true
      printf '%s\toffload\t%s\tout/%s\tverified on cold volume\n' "$NOW" "$SZ" "$ATT" >> "$R/state/gc-took" 2>/dev/null || true
      printf 'RETIRED\t%s\n' "$SZ"
    }

    LOCK_WHY=
    RC=0
    lock_dir "$D" retire_fast_locked || RC=$?
    if [ "$RC" = 75 ]; then
      printf 'BUSY\t%s\n' "$LOCK_WHY"
      exit 75
    elif [ "$RC" != 0 ]; then
      echo "retire failed: $LOCK_WHY" >&2
      exit "$RC"
    fi
    ;;

  cleanup_replica)
    ATT="$1"; VOL="$2"; SRC_HOST="$3"
    out_key_ok "$ATT" && out_key_ok "$SRC_HOST" || exit 1
    vol_ok "$VOL" || exit 1
    cold_parent_check "$VR" "$SRC_HOST" 0 || exit 0
    D="$COLD_ROOT/$ATT"
    [ -d "$D" ] && [ ! -L "$D" ] || exit 0
    cold_owned "$D" "$SRC_HOST" "$ATT" || exit 0
    open_quarantine_root "$VR/fab-out/.gc-quarantine" "$DEST_MOUNT" || exit 1
    cleanup_claimed_eligible() {
      claimed_base_eligible || return 1
      cold_owned "$Q" "$SRC_HOST" "$ATT" || { LEFT="cleanup cold ownership check failed"; return 1; }
      return 0
    }
    cleanup_locked() {
      local Q="$QR/cleanup.$ATT.$NOW.$$" SZ LEFT=""
      cold_owned "$D" "$SRC_HOST" "$ATT" || return 75
      quarantine_and_remove cleanup_claimed_eligible
    }
    lock_dir "$D" cleanup_locked || true
    ;;

  reap_cold)
    VOL="$1"; COLD_DAYS="${2:-30}"; FETCH_H="${3:-24}"; IDLE_S="${4:-900}"
    case "$COLD_DAYS" in ''|*[!0-9]*) COLD_DAYS=30;; esac
    case "$FETCH_H" in ''|*[!0-9]*) FETCH_H=24;; esac
    case "$IDLE_S" in ''|*[!0-9]*) IDLE_S=900;; esac
    vol_ok "$VOL" || { echo "$VOL_WHY" >&2; exit 1; }
    VR_MOUNT=$(stat -c '%d %m' -- "$VR" 2>/dev/null) || { echo "cold volume mount unreadable" >&2; exit 1; }
    BASE="$VR/fab-out"
    [ -e "$BASE" ] || [ -L "$BASE" ] || exit 0
    [ ! -L "$BASE" ] && [ -d "$BASE" ] &&
      [ "$(stat -c '%u' -- "$BASE" 2>/dev/null)" = "$ME_U" ] &&
      [ "$(realpath -e -- "$BASE" 2>/dev/null)" = "$VR/fab-out" ] &&
      [ "$(stat -c '%d %m' -- "$BASE" 2>/dev/null)" = "$VR_MOUNT" ] || {
        echo "cold fab-out root invalid, unowned, or symlinked" >&2; exit 1
      }
    COLD_CUT=$((NOW - (COLD_DAYS + 1) * 86400))
    EARLY_CUT=0
    if [ "$FETCH_H" -gt 0 ]; then
      EARLY_S=$((FETCH_H * 3600)); [ "$EARLY_S" -ge "$IDLE_S" ] || EARLY_S=$IDLE_S
      EARLY_CUT=$((NOW - EARLY_S))
    fi

    cold_fetched_time() {
      local M="$1/.fabd-artifacts.json" F="$1/.fab-fetched" T
      [ -f "$M" ] && [ ! -L "$M" ] && [ -f "$F" ] && [ ! -L "$F" ] && [ ! "$F" -ot "$M" ] || return 1
      T=$(stat -c '%Y' -- "$F" 2>/dev/null) || return 1
      case "$T" in ''|*[!0-9]*) return 1;; esac
      printf '%s\n' "$T"
    }
    cold_due() {
      local DIR="$1" MT="$2" T
      [ "$MT" -lt "$COLD_CUT" ] && return 0
      [ "$EARLY_CUT" -gt 0 ] && T=$(cold_fetched_time "$DIR") && [ -n "$T" ] && [ "$T" -lt "$EARLY_CUT" ]
    }
    cold_held() {
      local DIR="$1" KEY="${1##*/}"
      [ -L "$DIR" ] || [ ! -d "$DIR" ] || ! out_key_ok "$KEY" ||
        [ -e "$DIR/.fab-keep" ] || [ -L "$DIR/.fab-keep" ] ||
        [ -e "$DIR/.fab-gate-authority" ] || [ -L "$DIR/.fab-gate-authority" ] ||
        holds_mount "$DIR"
    }

    open_quarantine_root "$BASE/.gc-quarantine" "$VR_MOUNT" || { echo "cold $QROOT_WHY" >&2; exit 1; }

    cold_claimed_eligible() {
      local MT
      claimed_base_eligible || return 1
      cold_owned "$Q" "$OB" "$B" || { LEFT="claimed cold dir failed affirmative ownership check"; return 1; }
      MT=$(stat -c '%Y' -- "$Q" 2>/dev/null) || { LEFT="claimed cold dir mtime unreadable"; return 1; }
      cold_due "$Q" "$MT" || { LEFT="claimed cold dir no longer due"; return 1; }
      return 0
    }

    reap_cold_locked() {
      local D="$1" OB="$2" B="$3" MT Q SZ LEFT=""
      cold_owned "$D" "$OB" "$B" || { LOCK_WHY="unowned or missing manifest"; return 75; }
      ! cold_held "$D" || { LOCK_WHY="held"; return 75; }
      MT=$(stat -c '%Y' -- "$D" 2>/dev/null) || { LOCK_WHY="unreadable"; return 75; }
      cold_due "$D" "$MT" || { LOCK_WHY="no longer due"; return 75; }
      [ "$(stat -c '%d %m' -- "${D%/*}" 2>/dev/null)" = "$VR_MOUNT" ] || { LOCK_WHY="different mount"; return 1; }
      Q="$QR/cold.$B.$NOW.$$"
      quarantine_and_remove cold_claimed_eligible || return 1
      printf 'REAPED\t%s\t%s\n' "$SZ" "$B"
    }

    for ODIR in "$BASE"/*; do
      [ ! -L "$ODIR" ] && [ -d "$ODIR" ] || continue
      OB=${ODIR##*/}
      case "$OB" in .*) continue;; esac
      out_key_ok "$OB" || continue
      [ "$(stat -c '%u' -- "$ODIR" 2>/dev/null)" = "$ME_U" ] &&
        [ "$(realpath -e -- "$ODIR" 2>/dev/null)" = "$BASE/$OB" ] &&
        [ "$(stat -c '%d %m' -- "$ODIR" 2>/dev/null)" = "$VR_MOUNT" ] || continue
      for D in "$ODIR"/*; do
        [ ! -L "$D" ] && [ -d "$D" ] || continue
        B=${D##*/}
        case "$B" in .*) continue;; esac
        cold_owned "$D" "$OB" "$B" || continue
        cold_held "$D" && continue
        MT=$(stat -c '%Y' -- "$D" 2>/dev/null) || continue
        cold_due "$D" "$MT" || continue
        LOCK_WHY=
        RC=0
        lock_dir "$D" reap_cold_locked "$D" "$OB" "$B" || RC=$?
        if [ "$RC" = 75 ]; then
          printf 'KEPT\t%s\t%s\n' "$B" "$LOCK_WHY"
        elif [ "$RC" != 0 ]; then
          printf 'ERR\t%s\t%s\n' "$B" "$LOCK_WHY" >&2
        fi
      done
    done
    ;;

  *)
    echo "unknown cold_outputs action: $ACTION" >&2
    exit 2
    ;;
esac
