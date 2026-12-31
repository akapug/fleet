//! One prepared folder on a node, read by many jobs at once, and each job's own layer over it. A job over a shared
//! folder writes what it makes itself and nothing else, in memory where the node has it, and that goes at its end.
//!
//! This part knows no build system. Its caller names the base (a folder and the lock file beside it), says where the job
//! sees it, and what of a job's layer the next base takes. What holds for each base:
//! - It is never seen half made: its maker fills a folder no one names yet, and names it last.
//! - No job writes in it: the kernel puts each job's writes in the job's layer (overlayfs, through bubblewrap).
//! - A reader holds its lock shared to its end; who removes one holds it alone. So a new base stands beside the old one, made
//!   of hard links to it and of files put there anew, never of a write in a file both hold.
//! - A layer is one attempt's, under a lock of its own: a probe of the node removes one whose run is gone.
//!
//! Whatever is missing here (a kernel or a bubblewrap without it, memory, a lock, a python3) gives the job today's way.

/// What the run script uses of it. `_GH_LOCK` names the node's lock command.
const RUN_SH: &str = r#"
# LAB the base under this job, LAU the job's layer, LAW overlayfs' own folder beside it, LAR what holds both, LAM 1: in memory.
LAB=; LAU=; LAW=; LAR=; LAM=0; LAFD=; LAOFD=; FAB_LAYERS=
_lay_hold() {  # $1 a base, $2 its lock file
  [ -d "$1" ] && [ ! -L "$1" ] && [ -f "$2" ] && [ ! -L "$2" ] && { exec {LAFD}<"$2"; } 2>/dev/null || { LAFD=; return 1; }
  if "$_GH_LOCK" -sn "$LAFD"; then LAB=$1; return 0; fi
  exec {LAFD}<&-; LAFD=; return 1
}
_lay_ram() {  # a folder of this attempt in memory, where $1 KiB are free of the node's, of what its login may hold, of its memory file system
  # and of the job's own bound, and the layers of all jobs hold under a quarter of the node's memory and an eighth
  # of it stays available past this one. An eighth was the most until one project's three layers of 12 GB filled it
  # and 26 jobs of another built on a drive that had 90 GB of memory available beside it. What others keep on that
  # file system is not theirs: two disks of a virtual machine there, 22 GB, sent every layer of a node to its drive
  # for an hour
  local S="${FABD_SHM_ROOT:-/dev/shm}" k v ma=0 mt=0 a u m c f D
  [ "$1" -gt 0 ] && [ "$(stat -f -c %T -- "$S" 2>/dev/null)" = tmpfs ] || return 1
  while read -r k v _; do case "$k" in MemTotal:) mt=$v;; MemAvailable:) ma=$v; break;; esac; done 2>/dev/null < "${FABD_PROC_ROOT:-/proc}/meminfo"
  a=$(df -Pk -- "$S" 2>/dev/null | awk 'NR == 2 { print $4 }')
  u=$(du -skx -- "$S/fabd-layer-$UID" 2>/dev/null); u=${u%%[!0-9]*}; u=${u:-0}
  case "$mt:$ma:$u:$a" in *[!0-9:]*|:*|*:|*::*) return 1;; esac
  [ $((ma - mt / 8)) -ge "$1" ] && [ "$a" -ge "$1" ] && [ "$u" -lt $((mt / 4)) ] || return 1
  D="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}/user.slice"
  for D in "$D" "$D/user-$UID.slice" "$D/user-$UID.slice/user@$UID.service" "$D/user-$UID.slice/user@$UID.service/fab.slice"; do
    m=; read -r m 2>/dev/null < "$D/memory.max"; case "$m" in ''|*[!0-9]*) continue;; esac
    c=; read -r c 2>/dev/null < "$D/memory.current"; f=$(awk '$1 == "active_file" || $1 == "inactive_file" { s += $2 } END { printf "%d", s }' "$D/memory.stat" 2>/dev/null)
    case "$c:$f" in *[!0-9:]*|:*|*:) return 1;; esac
    [ $(((m - c + f) / 1024)) -ge "$1" ] || return 1
  done
  for k in MemoryHigh MemoryMax; do
    case ",$PROPS," in *",$k="[0-9]*) m=${PROPS##*"$k="}; m=${m%%[!0-9]*}; [ $((m / 1024)) -ge "$1" ] || return 1;; esac
  done
  S=$S/fabd-layer-$UID; mkdir -m 700 -- "$S" 2>/dev/null
  [ -d "$S" ] && [ ! -L "$S" ] && [ -O "$S" ] && { exec {LAOFD}<>"$S/$ATT.lock"; } 2>/dev/null || { LAOFD=; return 1; }
  if "$_GH_LOCK" -xn "$LAOFD" && [ "$S/$ATT.lock" -ef "/proc/self/fd/$LAOFD" ] && mkdir -m 700 -- "$S/$ATT" 2>/dev/null; then LAR=$S/$ATT; return 0; fi
  exec {LAOFD}>&-; LAOFD=; return 1
}
_lay_make() {  # this job's layer over $LAB, seen at $1; in memory with $2 KiB free there (0: never). It is tried once as the job will use it.
  local said
  if _lay_ram "$2"; then LAM=1; else LAM=0; LAR=$SCRATCH/layer; mkdir -m 700 -- "$LAR" 2>/dev/null || { LAR=; return 1; }; fi
  LAU=$LAR/up; LAW=$LAR/work
  if mkdir -- "$LAU" "$LAW" && said=$(bwrap --dev-bind / / --tmpfs /run --overlay-src "$LAB" --overlay "$LAU" "$LAW" /run/layer -- /bin/sh -c ': > /run/layer/.fab-try && rm /run/layer/.fab-try' 2>&1); then
    FAB_LAYERS="${FAB_LAYERS:+$FAB_LAYERS
}$1|$LAB|$LAU|$LAW"; return 0
  fi
  echo "fabd-node: this node lays no folder of a job over a shared one: $(printf '%s' "$said" | tail -n 1 | cut -c1-200)"
  return 1
}
_lay_drop() {  # the layer goes, then the hold on its base. Unlocked by name: a helper of this run with a copy of a descriptor holds nothing.
  if [ -n "$LAR" ]; then chmod -R u+rwx -- "$LAR" 2>/dev/null; rm -rf --one-file-system -- "$LAR" 2>/dev/null; fi
  if [ -n "$LAOFD" ]; then rm -f -- "$LAR.lock"; "$_GH_LOCK" -u "$LAOFD"; exec {LAOFD}>&-; fi
  if [ -n "$LAFD" ]; then "$_GH_LOCK" -u "$LAFD"; exec {LAFD}<&-; fi
  LAB=; LAU=; LAW=; LAR=; LAM=0; LAFD=; LAOFD=; FAB_LAYERS=
}
_lay_fold() {  # the next base in the empty folder $1: $LAB with this job's layer, less what the caller's plan ($2, python; the rest its arguments) leaves out
  local new=$1 plan=$2; shift 2
  nice -n 10 bwrap --dev-bind / / --tmpfs /run --overlay-src "$LAB" --overlay "$LAU" "$LAW" /run/layer -- \
    python3 -I -c "$plan
$_LAY_FOLD_PY" /run/layer "$LAU" "$LAB" "$new" "$@"
}
_LAY_FOLD_PY='
# plan(merged, upper, base, args) gives the folders that go in no new base; the rest is as the job left it.
import os, shutil, stat, sys
merged, upper, base, new = sys.argv[1:5]
drop = set(plan(merged, upper, base, sys.argv[5:])); first = {}; made = []; dirs = []; n = [0, 0, 0]
def one(root, rel):
    src, dst = os.path.join(root, rel), os.path.join(new, rel); st = os.lstat(src)
    if stat.S_ISLNK(st.st_mode): os.symlink(os.readlink(src), dst)
    elif not stat.S_ISREG(st.st_mode): return
    elif not os.path.lexists(os.path.join(upper, rel)): os.link(os.path.join(base, rel), dst); n[0] += 1
    elif st.st_nlink > 1 and st.st_ino in first: os.link(first[st.st_ino], dst)
    else:
        shutil.copy2(src, dst); made.append(dst); n[1] += 1; n[2] += st.st_size
        if st.st_nlink > 1: first[st.st_ino] = dst
def tree(root, start, skip):
    for top, ds, fs in os.walk(os.path.join(root, start)):
        rel = os.path.relpath(top, root); st = os.lstat(top); dst = os.path.join(new, rel)
        os.makedirs(dst, exist_ok=True); dirs.append((dst, st.st_atime_ns, st.st_mtime_ns))
        at = lambda x: x if rel == "." else rel + "/" + x
        links = [x for x in ds if os.path.islink(os.path.join(top, x))]
        ds[:] = [x for x in ds if x not in links and at(x) not in skip]
        for x in fs + links:
            if at(x) not in skip: one(root, at(x))
tree(merged, ".", drop)
for p in made:
    f = os.open(p, os.O_RDONLY); os.fsync(f); os.close(f)
for p, a, m in reversed(dirs): os.utime(p, ns=(a, m))
print(n[0], n[1], n[2])
'
"#;

pub(crate) fn run_sh() -> &'static str { RUN_SH }

/// The node probe's part, beside its answer and never in it: the layers in memory whose run is gone.
pub(crate) fn probe_sh() -> &'static str {
    r#"( S="${FABD_SHM_ROOT:-/dev/shm}/fabd-layer-$UID"; [ -d "$S" ] && [ ! -L "$S" ] && [ -O "$S" ] || exit 0
  for L in "$S"/*.lock; do
    [ -f "$L" ] && [ ! -L "$L" ] && { exec {F}<>"$L"; } 2>/dev/null || continue
    if "$_GH_LOCK" -xn "$F"; then chmod -R u+rwx -- "${L%.lock}" 2>/dev/null; rm -rf --one-file-system -- "${L%.lock}"; rm -f -- "$L"; fi
    exec {F}>&-
  done
) </dev/null >/dev/null 2>&1 &
"#
}
