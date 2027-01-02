//! A project's installed JavaScript packages as one base per node, read by many jobs at once, each with a layer of
//! its own (crate::layers).
//!
//! - A base is made by fabd's own filler (engine/shared_fill.rs) and by no other job: fab's one install, none of
//!   its submitter's command or environment, a store of its own, in a tree of its own that holds only what an
//!   install reads: the lock file, the package.json files without their scripts, pnpm's settings and patches. So an
//!   outside package's build script, run as the project allows it, can read nothing else of the project, and the
//!   base's name, a hash of that tree, of node's version and of the machine, names the fill's whole input. No other
//!   job fills a base or writes in one.
//! - The root package.json's own install scripts (hooks, a client generated from a schema) are not in the fill:
//!   pnpm runs them at each job's install, over a base that is up to date too, so what they write is that job's. A
//!   project whose workspace packages have such scripts gets no base, and its jobs install as they do without one.
//!   Any change of the input misses until a fill.
//! - A base is a mount in the job, which can be emptied and not removed. A job that ended because of that is no
//!   verdict on it: the node says so (_pkg_end) and fabd runs it once more with packages of its own.
//! - A job that installs nothing lives from a base, so where its node has none its red says nothing: fabd runs it
//!   once more on another.
//! - A container of a job sees the folder under that mount, which is empty: a job with docker gets no base, but
//!   where its project says in `ci.shared_packages` that it wants them: only where none of its containers mounts
//!   the checkout.
//! - One for each install input jobs bring, a branch's too: engine/shared_fill.rs asks for it, one at a time on a
//!   node and none with under 20 GiB free there; node gc (node_gc_remote.sh base_cap) holds all of them to a tenth
//!   of the disk.
//! - The fill installs in memory where the node has room, and its base takes from there what the newest base of the
//!   project does not hold byte for byte; the rest are hard links to that one.
//! - On by default, for every project with a pnpm lock file at its top; `ci.shared_packages` false switches it off.

const RUN_SH: &str = r#"
# The fill's tree at $1: what an install reads of the checkout's commit, the package.json files without their scripts.
# Exit 1: nothing to prepare, or a workspace package has install scripts.
_PKG_TREE_PY='
import json, os, subprocess, sys
src, dst = sys.argv[1:]
want = [":(glob)**/package.json", ":(glob)**/pnpm-lock.yaml", ":(glob)**/pnpm-workspace.yaml", ":(glob)**/.npmrc", ":(glob)**/.pnpmfile.cjs", ":(glob)**/.pnpmfile.mjs", ":(glob)**/*.patch", ":(glob)patches/**"]
names = subprocess.run(["git", "-C", src, "ls-files", "-z", "--"] + want, check=True, capture_output=True, timeout=10).stdout.split(b"\0")
for name in sorted(os.fsdecode(n) for n in names if n):
    at, to = os.path.join(src, name), os.path.join(dst, name)
    if os.path.islink(at) or not os.path.isfile(at): sys.exit(name + " is no plain file")
    data = open(at, "rb").read()
    if os.path.basename(name) == "package.json":
        doc = json.loads(data)
        scripts = doc.pop("scripts", None) or {}
        # pnpm runs those of the root on every install of a job, in its layer; those of a workspace package were not seen to run again.
        if name != "package.json" and any(k in scripts for k in ("preinstall", "install", "postinstall", "preprepare", "prepare", "postprepare")): sys.exit(name + " has install scripts of its own")
        data = json.dumps(doc, sort_keys=True).encode()
    os.makedirs(os.path.dirname(to), exist_ok=True)
    with open(to, "xb") as f: f.write(data)
'
_pkg_key() {  # makes the fill's tree at $SCRATCH/pkg-tree and prints the name of its base
  local t=$SCRATCH/pkg-tree v arch sum
  v=$(PATH=$_JPATH; node -v 2>/dev/null) && [ -n "$v" ] || { echo "node -v says nothing" >&2; return 1; }
  arch=$(uname -m) && [ -n "$arch" ] || { echo "uname -m says nothing" >&2; return 1; }
  [ -f "$WDIR/pnpm-lock.yaml" ] && [ ! -e "$t" ] && mkdir -- "$t" &&
    env -i PATH="$PATH" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 python3 -I -c "$_PKG_TREE_PY" "$WDIR" "$t" || return 1
  # A partial list can give different lock files the same name. Check both pipes before printing any name.
  sum=$(
    set -o pipefail
    cd -- "$t" && {
      printf '%s\n' 'fab-packages 1' "$arch" "$v" &&
        find . -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum
    } | sha256sum
  ) && [[ $sum =~ ^[0-9a-f]{64}[[:space:]] ]] || { echo "cannot read all package inputs" >&2; return 1; }
  printf '%s\n' "${sum:0:16}"
}
# $_PKW: "use" or "fill", fab's word for this job. It sets PKG to the base's path where there is one to read or to make.
_pkg_open() {
  local k B
  PKG=; _PKD=$SCRATCH; _PKG_NONE=  # 1: the checkout has a pnpm lock file, and this job got no packages of it
  case "$_PKW" in use|fill) ;;
    docker) [ "$WDIR" != "$SCRATCH/wt" ] || [ ! -f "$WDIR/pnpm-lock.yaml" ] || echo "fabd-node: this job installs its own packages: it has docker, and a container that mounts the checkout would not see prepared ones"; return 0;;
    *) return 0;; esac
  [ "$WDIR" = "$SCRATCH/wt" ] && [ -f "$WDIR/pnpm-lock.yaml" ] || return 0
  # A room on the node's second drive is a link (SPILL_ROOM_SH): a job reads a base from there as from any room; a fill would have to copy.
  if [ -z "$_BOXED" ]; then k="it runs outside the sandbox"
  elif [ -z "$RKEY" ]; then k="fab knows no repository for it"
  elif [ -n "${_PATHSET:-}" ]; then k="its env sets a PATH of its own"
  elif [ -n "${FAB_CHECKOUT_MOUNT:-}" ]; then k="its project puts each checkout at one path (job.checkout_mount)"
  elif [ -n "$LAB" ]; then k="it builds over its project's shared folder (ci.shared_base)"
  elif [ -e "$WDIR/node_modules" ]; then k="its checkout holds a node_modules of its own"
  elif [ "$_PKW" = fill ] && [ -L "$SCRATCH" ]; then k="its room is on the second drive"
  else k=; fi
  [ -z "$k" ] || { [ "$_PKW" = fill ] || echo "fabd-node: this job gets no prepared packages: $k; one that installs its own does so now"; return 0; }
  k=$(_pkg_key 2>"$SCRATCH/pkg-why") || { echo "fabd-node: this checkout gets no prepared packages: $(tail -n 1 -- "$SCRATCH/pkg-why" | cut -c1-200)"; return 0; }
  # Only a checkout that can use a base can miss one on this node.
  _PKG_NONE=1
  B=$_NR/hot/base/$RKEY/npm-$k
  # The fill sees no file of the checkout: its tree holds what an install reads, and nothing else of the project stays.
  if [ "$_PKW" = fill ]; then
    if [ ! -d "$B" ]; then
      PKG=none
      _pkg_room || { echo "fabd-node: no packages are prepared here: this node's disk has under 20 GB free"; return 0; }
      # Nor where no job could read them: a layer as a job's is tried first over an empty folder, and says what is missing.
      mkdir -- "$SCRATCH/pkg-try" && LAB=$SCRATCH/pkg-try && _lay_make "$LAB" 2097152; k=$?; _lay_drop; [ "$k" = 0 ] || return 0
      # What the install brings, store and all, was 2.3 GB at most. A package's build script runs programs of the tree,
      # so not where the memory file system lets none run.
      if _lay_ram 4194304; then
        if cp -- /bin/true "$LAR/runs" && "$LAR/runs" && mv -- "$SCRATCH/pkg-tree" "$LAR/pkg-tree"; then _PKD=$LAR; else _lay_drop; fi
        [ -d "$_PKD/pkg-tree" ] || return 0
      fi
    fi
    find "$WDIR" -mindepth 1 -delete 2>/dev/null; [ -z "$(ls -A -- "$WDIR")" ] || return 0
    PKG=$B; _SPARES=0; export FAB_PKG_VIEW=$_PKD; return 0
  fi
  if ! _lay_hold "$B/t" "$B.lock"; then echo "fabd-node: no prepared packages here for this lock file (npm-$k); a job that installs its own does so now"; return 0; fi
  # pnpm sets the mode of every bin on each install, which copies the whole file up into the layer (workerd and esbuild alone:
  # 150 MiB a job): in memory where 2 GiB are free, so that it wears no drive.
  if mkdir -- "$WDIR/node_modules" && { [ ! -d "$B/w" ] || cp -a -- "$B/w/." "$WDIR/"; } && _lay_make "$WDIR/node_modules" 2097152; then
    PKG=$B; _PKG_NONE=; touch -c -- "$B.lock"
    echo "fabd-node: this job's packages are the prepared ones (npm-$k), written over in its own layer $([ "$LAM" = 1 ] && echo 'in memory' || echo 'on disk') (ci.shared_packages)"
  else _lay_drop; rmdir -- "$WDIR/node_modules" 2>/dev/null; fi
  return 0
}
# A pipe can hide a failed rename even when nothing was removed. Match the operation's operand, not a nested workspace
# or a mention of node_modules elsewhere on the line. Only the checkout root is a mount; quote its path literally.
_pkg_busy() {
  local line op="(^|[[:space:]:,])(cannot move|cannot remove|rename|rmdir|unlink|busy:)[[:space:]]+['\"‘]?" end="(['\"’:,[:space:]]|$)"
  while IFS= read -r line; do
    [[ $line =~ $op("$WDIR/"|\./)?node_modules/?$end ]] && return 0
  done < <(grep -aE 'EBUSY|resource busy' -- "$_LOG/$ATT.log" 2>/dev/null)
  return 1
}
_pkg_missed() {
  # Match a named dependency, not the checkout's ./file, a bare MODULE_NOT_FOUND or the runner's own
  # lines. A shell's missing command is lacks_tool's only at exit 126/127, and `pnpm run` ends 1: pnpm's own
  # words for that are matched here.
  LC_ALL=C awk '
    /^[[:space:]]*fabd-node:/ { next }
    /ERR_PNPM_RECURSIVE_EXEC_FIRST_FAIL.*Command "[[:alnum:]_@-][[:alnum:]_.@-]*" not found/ ||
    /Local package\.json exists, but node_modules missing/ ||
    /(Cannot find (module|package|type definition file for)|Can\047t resolve|Could not resolve|Failed to resolve (import|entry for package)) ["\047][[:alnum:]_@-]/ { hit=1; exit }
    END { exit !hit }
  ' "$_LOG/$ATT.log" 2>/dev/null
}
_pkg_end() {  # $1 the job's exit code, nothing of it running any more: what its layer says it did with the packages it was lent
  local y="$LAU/.modules.yaml" why=
  # A job that lives from prepared packages, on a node without them: its red is the node's, and fabd asks another one (4). Its log
  # says what it did not find: a red cargo test beside a lock file is its own. Without its checkout there is nothing to read this from.
  if [ -n "$_PKG_NONE" ] && [ "$_PKW" = use ] && [ "$1" != 0 ] && [ ! -e "$_LOG/$ATT.kill-intent" ] && [ ! -e "${_RUN:-$_LOG}/$ATT.targetramfull" ] && [ -f "$WDIR/pnpm-lock.yaml" ] &&
    [ ! -e "$WDIR/node_modules" ] && [ ! -L "$WDIR/node_modules" ] && _pkg_missed; then
    echo "fabd-node: no packages were prepared here for this job and it installed none (exit $1)"; printf '4\n' > "${_RUN:-$_LOG}/$ATT.targetramfull"; return 0
  fi
  [ "$_PKW" = use ] && [ -n "$PKG" ] && [ -n "$LAU" ] && [ ! -e "$_LOG/$ATT.kill-intent" ] || return 0
  # overlayfs marks what a job removed of a base with a character device, and pnpm writes this file on each install. A program that
  # tries the folder first (rename, rimraf) removes nothing: its own words are in the log, or it is not told.
  if [ -c "$y" ]; then why="it removed them, and the folder they were in is a mount, which stays"
  elif _pkg_busy; then why="it would remove or rename node_modules, which is a mount"
  elif [ "$1" = 0 ] && [ ! -f "$y" ]; then
    echo "fabd-node: no install ran in this job: whatever it read in node_modules was there by the prepared packages alone. Where none are prepared it finds none: put the install in its command"
  fi
  [ -n "$why" ] || return 0
  echo "fabd-node: this job took its prepared packages away: $why (exit $1)"
  printf '3\n' > "${_RUN:-$_LOG}/$ATT.targetramfull"
}
_pkg_room() {  # no base is put on a node's disk that has under 20 GiB free
  local a; a=$(df -Pk -- "$_NR/hot" 2>/dev/null | awk 'NR == 2 { print $4 }')
  case "$a" in ''|*[!0-9]*) return 1;; esac
  [ "$a" -ge 20971520 ]
}
# The one command of a fill: `set -- "${_PKG_ARGV[@]}"`. Its store and its package manager are its own, never a cache a job writes.
_pkg_argv() {
  _PKG_ARGV=(/usr/bin/env -i "PATH=$_JPATH" "HOME=$SCRATCH/home" "TMPDIR=$SCRATCH/tmp" CI=true COREPACK_ENABLE_DOWNLOAD_PROMPT=0 "COREPACK_HOME=$_PKD/pkg-corepack" "XDG_CACHE_HOME=$_PKD/pkg-cache" "npm_config_store_dir=$_PKD/pkg-store" "pnpm_config_store_dir=$_PKD/pkg-store" /bin/bash -c 'cd -- "$1" && exec pnpm install --frozen-lockfile' fab-pkg-fill "$_PKD/pkg-tree")
  if [ -z "$PKG" ]; then _PKG_ARGV=(/bin/echo "fabd-node: no packages to prepare from this checkout (no pnpm lock file, or install scripts in a workspace package)")
  elif [ "$PKG" = none ]; then _PKG_ARGV=(/bin/true)
  elif [ -d "$PKG" ]; then _PKG_ARGV=(/bin/echo "fabd-node: the packages of this lock file are prepared here already"); fi
}
_pkg_put() {  # a folder of the fill's tree to its place in the new base, $1 to $2; from memory what differs from $3, that folder in the last base
  if [ "$_PKD" = "$SCRATCH" ]; then mv -T -- "$1" "$2"; else nice -n 10 python3 -I -c "$_PKG_PUT_PY" "$1" "$2" "$3"; fi
}
_PKG_PUT_PY='
import filecmp, os, shutil, stat, sys
src, dst, old = sys.argv[1:]; old = old and os.path.realpath(old); first = {}; dirs = []
def same(p, q):
    try: a, b = os.lstat(p), os.lstat(q)
    except OSError: return False
    return stat.S_ISREG(b.st_mode) and (a.st_mode, a.st_size) == (b.st_mode, b.st_size) and filecmp.cmp(p, q, shallow=False)
def link(p, to):
    try: os.link(p, to); return True
    except OSError: return False
for top, ds, fs in os.walk(src):
    rel = os.path.relpath(top, src); to = os.path.normpath(os.path.join(dst, rel)); st = os.lstat(top); at = os.path.normpath(os.path.join(old, rel))
    in_old = old and os.path.realpath(at) == at  # never through a link that a package laid: it may lead to a file someone writes in
    os.mkdir(to, 0o700); dirs.append((to, st))
    for x in fs + [d for d in ds if os.path.islink(os.path.join(top, d))]:
        p, q = os.path.join(top, x), os.path.join(to, x); s = os.lstat(p); was = os.path.join(at, x)
        if stat.S_ISLNK(s.st_mode): os.symlink(os.readlink(p), q)
        elif stat.S_ISREG(s.st_mode):
            if not (s.st_ino in first and link(first[s.st_ino], q) or in_old and same(p, was) and link(was, q)): shutil.copy2(p, q)
            first.setdefault(s.st_ino, q)
for p, s in reversed(dirs): os.chmod(p, stat.S_IMODE(s.st_mode)); os.utime(p, ns=(s.st_atime_ns, s.st_mtime_ns))
'
_pkg_seal() {  # after a fill that went well, its job and its processes gone: the base is named last, whole
  [ "$_PKW" = fill ] || return 0
  _pkg_name; _lay_drop
}
_pkg_name() {
  local n d o= cg="${FAB_CGROUP_ROOT:-/sys/fs/cgroup}" x fd=
  [ -n "$PKG" ] && [ "$RC" = 0 ] && [ ! -e "$_LOG/$ATT.kill-intent" ] && [ ! -d "$PKG" ] && _pkg_room && [ ! -L "$_PKD/pkg-tree" ] && [ -d "$_PKD/pkg-tree/node_modules" ] && [ ! -L "$_PKD/pkg-tree/node_modules" ] || return 0
  x=${_JC:-${CG:+$cg$CG}}; x=${x:-${_MG:-}}
  [ -n "$x" ] || { echo "fabd-node: no packages were prepared here: this node does not say what the fill left running"; return 0; }
  if [ -e "$x" ]; then grep -qsx 'populated 0' "$x/cgroup.events"
  else [ -z "${UNIT:-}" ] || [ "$(systemctl --user show -p ActiveState --value "$UNIT.scope" 2>/dev/null)" = inactive ]; fi || { echo "fabd-node: no packages were prepared here: the fill left something running"; return 0; }
  n=$PKG.new-$ATT
  mkdir -p -m 700 -- "$n/w" || return 0
  if [ "$_PKD" != "$SCRATCH" ]; then
    # The newest base, held as a reader holds it, so that node gc takes none of it meanwhile.
    for d in "${PKG%/*}"/npm-*/size; do [ -f "$d" ] && { [ -z "$o" ] || [ "$d" -nt "$o/size" ]; } && o=${d%/size}; done
    [ -z "$o" ] || _lay_hold "$o/t" "$o.lock" || o=
  fi
  while IFS= read -r -d '' d; do
    mkdir -p -- "$n/w/$(dirname -- "$d")" && _pkg_put "$_PKD/pkg-tree/$d" "$n/w/$d" "${o:+$o/w/$d}" || { rm -rf --one-file-system -- "$n"; return 0; }
  done < <(cd -- "$_PKD/pkg-tree" && find . -path ./node_modules -prune -o -name node_modules -type d -prune -print0)
  if _pkg_put "$_PKD/pkg-tree/node_modules" "$n/t" "${o:+$o/t}"; then
    # pnpm reads an install made with another store as one to make anew: it names the store every job of this repo has.
    [ ! -f "$n/t/.modules.yaml" ] || [ -L "$n/t/.modules.yaml" ] || sed -i "s|$_PKD/pkg-store|$_NR/hot/pnpm-store/$RKEY|g" "$n/t/.modules.yaml"
    # Node gc holds the bases to a size: it reads it here and walks no base for it.
    du -sxB1 -- "$n" 2>/dev/null | { read -r d _; printf '%s\n' "$d"; } > "$n/size"
    # The lock survives eviction. Hold it alone across refresh and publish so node gc cannot reap a fresh base mid-seal.
    if [ ! -L "$PKG.lock" ] && { exec {fd}>>"$PKG.lock"; } 2>/dev/null; then
      if "$_GH_LOCK" -xn "$fd" && [ ! -d "$PKG" ] && [ ! -L "$PKG" ] && touch -- "$PKG.lock" && mv -T -- "$n" "$PKG"; then
        echo "fabd-node: the packages of this lock file are prepared here now (${PKG##*/}); the next jobs read them"
      fi
      exec {fd}>&-
    fi
  fi
  [ ! -d "$n" ] || rm -rf --one-file-system -- "$n"
}
"#;

pub(crate) fn run_sh() -> &'static str { RUN_SH }

#[cfg(test)]
mod tests {
    use std::process::Command;

    /// Node gc holds the bases to a size and takes none that was read within the hour or that a job reads now.
    // danger: lost-data: the cleaner removes the packages under a running job's feet.
    #[test]
    fn the_cleaner_takes_the_longest_unread_base_and_never_one_a_job_reads() {
        let gc = crate::node_gc::REMOTE_GC_SH;
        let from = gc.find("base_cap(){").unwrap();
        let body = &gc[from..from + gc[from..].find("\nbase_cap\n").unwrap()];
        let root = std::env::temp_dir().join(format!("fab-pkg-gc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let script = format!(r#"set -u
H=$1; DRY=0; rm_tree() {{ rm -rf -- "$1"; }}; took() {{ :; }}
df() {{ printf 'h\nx 100 0 0\n'; }}
{body}
for b in old held noon fresh; do mkdir -p "$H/base/r/npm-$b"; head -c 65536 /dev/zero > "$H/base/r/npm-$b/f"; : > "$H/base/r/npm-$b.lock"; done
touch -d '3 days ago' "$H/base/r/npm-old.lock" "$H/base/r/npm-held.lock"; touch -d '2 hours ago' "$H/base/r/npm-noon.lock"
exec 9<"$H/base/r/npm-held.lock"; {} -s 9
base_cap >/dev/null; echo "left=$(cd "$H/base/r" && ls -d npm-old npm-held npm-noon npm-fresh 2>/dev/null | tr '\n' ' ')"
"#, crate::node_runner::GATE_LOCK_CMD);
        let out = Command::new("bash").args(["-c", &script, "t", root.to_str().unwrap()]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "left=npm-fresh npm-held", "{}", String::from_utf8_lossy(&out.stderr));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The filler's install takes the place of the job's words and never of the sandbox in front of them.
    // danger: secret: a package's build script of a third party runs on the node outside every sandbox.
    #[test]
    fn the_filler_keeps_the_sandbox_in_front_of_its_install() {
        let sh = crate::node_runner::REMOTE_RUN_SH;
        let from = sh.find("\n_pkg_open\n").unwrap();
        let block = &sh[from..from + sh[from..].find("\n_own_not FAB_INCREMENTAL\n").unwrap()];
        let script = format!("set -u\n_pkg_open() {{ :; }}; _pkg_argv() {{ _PKG_ARGV=(the-install); }}; _PKW=fill; _fab_refuse() {{ exit 125; }}\nset -- bash -c SANDBOX fabd-sandbox root keep hide key net grants true fabd-pkg-fill{block}\necho \"$*\"\nset -- true fabd-pkg-fill{block}\necho ran-unsandboxed\n");
        let out = Command::new("bash").args(["-c", &script]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert_eq!(said.lines().next(), Some("bash -c SANDBOX fabd-sandbox root keep hide key net grants the-install"), "{said}");
        assert!(!said.contains("ran-unsandboxed") && out.status.code() == Some(125), "no sandbox, no fill: {said}");
    }

    /// Two jobs at once over one base: what one writes in a package the other never sees, and another lock file has none.
    // danger: lost-data: one job's write in a package reaches another job's test.
    #[test]
    fn two_jobs_read_one_package_base_and_neither_sees_the_others_writes() {
        let root = std::env::temp_dir().join(format!("fab-pkg-base-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let script = format!(r#"set -u
_GH_LOCK={}; _NR=$1/node; RKEY=repo; _BOXED=1; LAB=; LAU=; LAW=; LAR=; LAM=0; LAFD=; LAOFD=; FAB_LAYERS=; PROPS=; _LOG=$1; _JPATH=$1/bin:$PATH; UID_=$UID; _JC=; CG=; _MG=$1/cg; UNIT=
mkdir -p "$1/bin" "$1/cg"; printf '#!/bin/sh\necho v22\n' > "$1/bin/node"; chmod +x "$1/bin/node"; printf 'populated 0\n' > "$1/cg/cgroup.events"
{}
{}
job() {{ ATT=$1; SCRATCH=$_NR/hot/jobs/$1; WDIR=$SCRATCH/wt; LAB=; LAR=; LAFD=; LAOFD=; FAB_LAYERS=
  mkdir -p "$WDIR/pkg"; printf '%s\n' "$2" > "$WDIR/pnpm-lock.yaml"; printf '{{"scripts":{{%s}}}}\n' "${{3:-}}" > "$WDIR/pkg/package.json"; echo "schema $1" > "$WDIR/schema"; git -C "$WDIR" init -q && git -C "$WDIR" add -A; }}
installs() {{ mkdir -p "$SCRATCH/pkg-tree/node_modules/.pnpm/x/node_modules/x" "$SCRATCH/pkg-tree/node_modules/dep" "$SCRATCH/pkg-tree/pkg/node_modules"; echo "$1" > "$SCRATCH/pkg-tree/node_modules/dep/index.js"; ln -s ../../node_modules/dep "$SCRATCH/pkg-tree/pkg/node_modules/dep"; }}
df() {{ printf 'h\nx 100 0 %s\n' "$free"; }}
_PKW=fill; RC=0; job full lock-a; free=20971519; echo "no-room=$(_pkg_open | grep -c 'under 20 GB free')"; free=20971520
RC=1; job bad lock-a; _pkg_open; installs broken; _pkg_seal; echo "after-a-failed-fill=$(ls "$_NR"/hot/base/repo 2>/dev/null | wc -l)"
# Two fills at once, both past their look for a base: one is named, whole, and the other leaves nothing.
RC=0; job first lock-a; _pkg_open; echo "fill-sees-checkout=$(ls -A "$WDIR" | wc -l)"; first=$PKG; installs original; job second lock-a; _pkg_open; installs original; _pkg_seal & ( ATT=first; SCRATCH=$_NR/hot/jobs/first; _PKD=$SCRATCH; PKG=$first; _pkg_seal ) & wait
echo "size-said=$(cat "$_NR"/hot/base/repo/npm-*/size | grep -cE '^[0-9]+$')"; echo "bases=$(ls -d "$_NR"/hot/base/repo/npm-* | grep -vc '\.lock$')"; echo "left-over=$(find "$_NR"/hot/base -name '*.new-*' | wc -l)"; echo "schema-in-fill-tree=$(ls "$SCRATCH"/pkg-tree/schema 2>/dev/null | wc -l)"
_PKW=use
in_layer() {{ IFS='|' read -r d b u w <<< "$FAB_LAYERS"; bwrap --dev-bind / / --overlay-src "$b" --overlay "$u" "$w" "$d" --chdir "$WDIR" -- bash -c "$1"; }}
mkfifo "$1/wrote" "$1/read"
job one lock-a; _pkg_open
( in_layer "echo patched > pkg/node_modules/dep/index.js; echo one=\$(cat node_modules/dep/index.js); timeout 30 sh -c 'echo > $1/wrote'; timeout 30 cat $1/read >/dev/null" ) > "$1/one.out" &
job two lock-a; _pkg_open; timeout 30 cat "$1/wrote" >/dev/null
in_layer 'echo two=$(cat pkg/node_modules/dep/index.js)'; timeout 30 sh -c "echo > $1/read"; wait; cat "$1/one.out"
echo base=$(cat "$_NR"/hot/base/repo/npm-*/t/dep/index.js); echo "store-in-base=$(ls -d "$_NR"/hot/base/repo/npm-*/t/.pnpm/x/node_modules/x | wc -l)"
# A job that brings a PATH of its own gets no base, and nothing of that PATH runs before its sandbox.
mkdir -p "$1/evil"; printf '#!/bin/sh\n: > %s/ran-outside\necho v22\n' "$1" > "$1/evil/node"; chmod +x "$1/evil/node"
job evil lock-a; ( _JPATH=$1/evil:$_JPATH; _PATHSET=1; _pkg_open; echo "own-path-layers=[$FAB_LAYERS]" ); echo "ran-outside=$(ls "$1/ran-outside" 2>/dev/null | wc -l)"
# A room on the second drive is a link, bound in the sandbox at its usual path: its job reads the base too.
job far lock-a; mkdir -p "$1/fab-spill"; mv "$SCRATCH" "$1/fab-spill/far"; ln -s "$1/fab-spill/far" "$SCRATCH"; _pkg_open
IFS='|' read -r d b u w <<< "$FAB_LAYERS"; bwrap --dev-bind / / --tmpfs "$_NR/hot/jobs" --bind "$SCRATCH" "$SCRATCH" --overlay-src "$b" --overlay "$u" "$w" "$d" --chdir "$WDIR" -- bash -c 'echo second-drive=$(cat pkg/node_modules/dep/index.js)'
job three lock-b; _pkg_open; echo "other-lock-layers=[$FAB_LAYERS]"
mkdir -p "$1/mute"; printf '#!/bin/sh\nexit 1\n' > "$1/mute/node"; chmod +x "$1/mute/node"
mute() {{ job "mute$1" "$1"; ( _JPATH=$2/mute:$_JPATH; _PKW=fill; _pkg_open >/dev/null; echo "$PKG" ); }}
echo "mute-node-names=$(mute lock-a "$1")$(mute lock-b "$1")"
# Even a failure after writing output must not let a filler name a base.
( job partial lock-a; sort() {{ command sort "$@"; return 7; }}; _PKW=fill; _pkg_open; echo "failed-sort=[$PKG]" )
job four lock-a '"postinstall":"generate schema"'; _pkg_open; echo "own-scripts-layers=[$FAB_LAYERS]"
# The root's own scripts read the schema in each job's install, so its edit keeps the base's name.
job five lock-a; printf '{{"scripts":{{"prepare":"generate"}}}}\n' > "$WDIR/package.json"; echo "schema changed" > "$WDIR/schema"; git -C "$WDIR" add -A; _pkg_open; echo "root-script-fill-tree=$(cat "$SCRATCH/pkg-tree/package.json")"
"#, crate::node_runner::GATE_LOCK_CMD, crate::layers::run_sh(), super::run_sh());
        // A test's own box may forbid namespaces: there the layer is a copy, with the same words.
        let real = Command::new("bwrap").args(["--dev-bind", "/", "/", "--tmpfs", "/run", "--overlay-src", "/usr", "--tmp-overlay", "/run/layer", "--", "true"]).output().is_ok_and(|o| o.status.success());
        let mut path = std::env::var("PATH").unwrap_or_default();
        if !real {
            std::fs::create_dir_all(root.join("fake")).unwrap();
            std::fs::write(root.join("fake/bwrap"), "#!/bin/bash\nwhile [ \"$1\" != -- ]; do case \"$1\" in --overlay-src) b=$2;; --overlay) d=$4;; --chdir) c=$2;; esac; shift; done; shift\n[ \"$d\" != /run/layer ] || exit 0\ncp -a \"$b/.\" \"$d/\"; cd \"$c\" && \"$@\"\n").unwrap();
            std::fs::set_permissions(root.join("fake/bwrap"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            path = format!("{}:{path}", root.join("fake").display());
        }
        let out = Command::new("bash").args(["-c", &script, "t", root.to_str().unwrap()]).env("FABD_SHM_ROOT", "/nonexistent").env("PATH", path).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        for line in ["no-room=1", "after-a-failed-fill=0", "size-said=1", "bases=1", "left-over=0", "schema-in-fill-tree=0", "one=patched", "two=original", "base=original", "store-in-base=1", "fill-sees-checkout=0", "own-path-layers=[]", "fabd-node: this job gets no prepared packages: its env sets a PATH of its own; one that installs its own does so now", "ran-outside=0", "second-drive=original", "other-lock-layers=[]", "mute-node-names=", "failed-sort=[]", "own-scripts-layers=[]", "root-script-fill-tree={}"] { assert!(said.lines().any(|l| l == line), "{line} of {said}{}", String::from_utf8_lossy(&out.stderr)); }
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx", root.to_str().unwrap()]).status();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A fill in memory: what the newest base holds byte for byte becomes a link to it, the rest a file of its own.
    // danger: lost-data: a new base writes through a link into the one that running jobs read, or takes in a file outside the bases.
    #[test]
    fn a_fill_in_memory_links_to_the_last_base_and_leaves_it_as_it_is() {
        let root = std::env::temp_dir().join(format!("fab-pkg-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let script = format!(r#"set -u
_GH_LOCK={}; _NR=$1/node; RKEY=repo; _LOG=$1; _PKW=fill; RC=0; FAB_CGROUP_ROOT=$1/cg; _JC=; CG=; _MG=$1/cg/x; UNIT=; UID_=$UID
{}
{}
df() {{ printf 'h
x 100 0 20971520
'; }}
mkdir -p "$1/cg/x" "$_NR/hot/base/$RKEY"; printf 'populated 0
' > "$1/cg/x/cgroup.events"; echo same > "$1/outside"
fill() {{ ATT=$1; SCRATCH=$_NR/hot/jobs/$1; PKG=$_NR/hot/base/$RKEY/npm-$1; _PKD=$2/ram/$1; LAR=$_PKD; T=$_PKD/pkg-tree/node_modules
  mkdir -p "$SCRATCH" "$T/dep" "$T/.pnpm" "$_PKD/pkg-tree/app/node_modules" "$_PKD/pkg-store"; echo same > "$T/dep/kept.js"; echo "$1" > "$T/dep/new.js"; ln "$T/dep/kept.js" "$T/.pnpm/twin.js"
  echo "storeDir: $2/ram/x/pkg-store" > "$T/.modules.yaml"; ln -s ../../node_modules/dep "$_PKD/pkg-tree/app/node_modules/dep"; }}
fill one "$1"; ln -s ../../../../../.. "$T/away"; _pkg_seal > /dev/null
A=$_NR/hot/base/$RKEY/npm-one; B=$_NR/hot/base/$RKEY/npm-two; before=$(cd "$A" && find t -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum)
[ "$(readlink -f "$A/t/away")/outside" -ef "$1/outside" ] && echo leads-outside=1
fill two "$1"; mkdir "$T/away"; echo same > "$T/away/outside"; echo "storeDir: $_PKD/pkg-store" > "$T/.modules.yaml"; sleep 1; _pkg_seal > /dev/null
i() {{ stat -c %i "$1"; }}
echo "kept-linked=$([ "$(i "$A/t/dep/kept.js")" = "$(i "$B/t/dep/kept.js")" ] && echo 1)"; echo "twin-linked=$([ "$(i "$B/t/.pnpm/twin.js")" = "$(i "$B/t/dep/kept.js")" ] && echo 1)"
echo "new=$(cat "$A/t/dep/new.js")-$(cat "$B/t/dep/new.js")"; echo "outside-own=$([ "$(i "$1/outside")" != "$(i "$B/t/away/outside")" ] && cat "$B/t/away/outside")"
echo "old-as-it-was=$([ "$before" = "$(cd "$A" && find t -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum)" ] && echo 1)"; echo "store=$(cat "$B/t/.modules.yaml")"
echo "app=$(cat "$B/w/app/node_modules/dep/new.js" 2>/dev/null || readlink "$B/w/app/node_modules/dep")"; echo "memory-left=$(ls "$1/ram" | wc -l)"
"#, crate::node_runner::GATE_LOCK_CMD, crate::layers::run_sh(), super::run_sh());
        let out = Command::new("bash").args(["-c", &script, "t", root.to_str().unwrap()]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        let store = format!("store=storeDir: {}/node/hot/pnpm-store/repo", root.display());
        for line in ["leads-outside=1", "kept-linked=1", "twin-linked=1", "new=one-two", "outside-own=same", "old-as-it-was=1", &store, "app=../../node_modules/dep", "memory-left=0"] {
            assert!(said.lines().any(|l| l == line), "{line} in: {said}{}", String::from_utf8_lossy(&out.stderr));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `_pkg_seal` must hold the base's exclusive lock while refreshing and publishing (never racing GC `rm_tree`),
    /// and must refuse to seal when the fill's cgroup is unknown, still populated, or still active.
    // danger: lost-data: a fill publishes while a postinstall child still mutates it, or mid-GC while `rm_tree` deletes it.
    #[test]
    fn pkg_seal_holds_lock_and_requires_empty_cgroup() {
        let root = std::env::temp_dir().join(format!("fab-pkg-seal-guards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let script = format!(r#"set -u
_GH_LOCK={}; _NR=$1/node; RKEY=repo; _LOG=$1; _PKW=fill; RC=0; FAB_CGROUP_ROOT=$1/cg
_lay_drop() {{ :; }}
{}
df() {{ printf 'h\nx 100 0 20971520\n'; }}
prep() {{
  ATT=$1; SCRATCH=$_NR/hot/jobs/$1; _PKD=$SCRATCH; PKG=$_NR/hot/base/$RKEY/npm-$2
  mkdir -p "$SCRATCH/pkg-tree/node_modules/dep" "$_NR/hot/base/$RKEY" "$1/cg"
  echo ok > "$SCRATCH/pkg-tree/node_modules/dep/index.js"
}}
# 1. Exclusive lock held on $PKG.lock (simulating GC rm_tree): must not publish or touch lock mtime.
prep att_locked locked
: > "$PKG.lock"; touch -d '2 hours ago' "$PKG.lock"; old_mt=$(stat -c %Y -- "$PKG.lock")
mkdir -p "$1/cg/att_locked"; printf 'populated 0\n' > "$1/cg/att_locked/cgroup.events"
_JC=; CG=; _MG=$1/cg/att_locked; UNIT=
exec 9<"$PKG.lock"; "$_GH_LOCK" -xn 9
_pkg_seal
echo "locked-exists=$([ -d "$PKG" ] && echo 1 || echo 0)"
echo "locked-mtime-same=$([ "$(stat -c %Y -- "$PKG.lock")" = "$old_mt" ] && echo 1 || echo 0)"
echo "locked-leftover=$(find "$_NR/hot/base/$RKEY" -name 'npm-locked.new-*' | wc -l)"
exec 9<&-

# 2. Once lock is released and cgroup is populated 0: publishes and refreshes lock mtime.
prep att_ok locked
_JC=; CG=; _MG=$1/cg/att_locked; UNIT=
_pkg_seal >/dev/null
echo "ok-exists=$([ -d "$PKG" ] && echo 1 || echo 0)"
echo "ok-mtime-bumped=$([ "$(stat -c %Y -- "$PKG.lock")" -gt "$old_mt" ] && echo 1 || echo 0)"

# 3. Cgroup still populated (postinstall child left running): must not publish.
prep att_pop pop
mkdir -p "$1/cg/att_pop"; printf 'populated 1\n' > "$1/cg/att_pop/cgroup.events"
_JC=; CG=; _MG=$1/cg/att_pop; UNIT=
said=$(_pkg_seal)
echo "pop-exists=$([ -d "$PKG" ] && echo 1 || echo 0)"
echo "pop-said=$(printf '%s' "$said" | grep -c 'left something running')"

# 4. Unknown cgroup: must not publish.
prep att_nocg nocg
_JC=; CG=; _MG=; UNIT=
said=$(_pkg_seal)
echo "nocg-exists=$([ -d "$PKG" ] && echo 1 || echo 0)"
echo "nocg-said=$(printf '%s' "$said" | grep -c 'does not say what the fill left running')"

# 5. Missing cgroup dir with systemd UNIT still active vs inactive.
mkdir -p "$1/bin"
printf '#!/bin/sh\necho "$FAKE_UNIT_STATE"\n' > "$1/bin/systemctl"
chmod +x "$1/bin/systemctl"
PATH=$1/bin:$PATH
prep att_act act
_JC=; CG=; _MG=$1/cg/gone_act; UNIT=fab-att_act; export FAKE_UNIT_STATE=active
said=$(_pkg_seal)
echo "act-exists=$([ -d "$PKG" ] && echo 1 || echo 0)"
echo "act-said=$(printf '%s' "$said" | grep -c 'left something running')"
prep att_inact inact
_JC=; CG=; _MG=$1/cg/gone_inact; UNIT=fab-att_inact; export FAKE_UNIT_STATE=inactive
_pkg_seal >/dev/null
echo "inact-exists=$([ -d "$PKG" ] && echo 1 || echo 0)"
"#, crate::node_runner::GATE_LOCK_CMD, super::run_sh());
        let out = Command::new("bash").args(["-c", &script, "t", root.to_str().unwrap()]).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        for line in ["locked-exists=0", "locked-mtime-same=1", "locked-leftover=0", "ok-exists=1", "ok-mtime-bumped=1", "pop-exists=0", "pop-said=1", "nocg-exists=0", "nocg-said=1", "act-exists=0", "act-said=1", "inact-exists=1"] {
            assert!(said.lines().any(|l| l == line), "missing {line} in:\n{said}\nstderr:\n{stderr}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
