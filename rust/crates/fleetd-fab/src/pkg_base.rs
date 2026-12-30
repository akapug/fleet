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
//!   project whose workspace packages have such scripts gets no base. Any change of the input misses until a fill.
//! - A base is a mount in the job, which can be emptied and not removed. A job that ended because of that is no
//!   verdict on it: the node says so (_pkg_end) and fabd runs it once more with packages of its own.
//! - A container of a job sees the folder under that mount, which is empty: a project turns this on only where none
//!   of its containers mounts the checkout.
//! - One for each install input jobs bring, a branch's too: engine/shared_fill.rs asks for it, one at a time on a
//!   node and none with under 20 GiB free there; node gc (node_gc_remote.sh base_cap) holds all of them to a tenth
//!   of the disk.
//! - Off by default: `ci.shared_packages`.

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
  PKG=
  case "$_PKW" in use|fill) ;; *) return 0;; esac
  [ -n "$_BOXED" ] && [ -n "$RKEY" ] && [ "$WDIR" = "$SCRATCH/wt" ] && [ ! -L "$SCRATCH" ] && [ -z "${_PATHSET:-}" ] && [ -z "${FAB_CHECKOUT_MOUNT:-}" ] && [ -z "$LAB" ] && [ ! -e "$WDIR/node_modules" ] && [ -f "$WDIR/pnpm-lock.yaml" ] || return 0
  k=$(_pkg_key 2>"$SCRATCH/pkg-why") || { echo "fabd-node: this checkout gets no prepared packages: $(tail -n 1 -- "$SCRATCH/pkg-why" | cut -c1-200)"; return 0; }
  B=$_NR/hot/base/$RKEY/npm-$k
  # The fill sees no file of the checkout: its tree holds what an install reads, and nothing else of the project stays.
  if [ "$_PKW" = fill ]; then
    [ -d "$B" ] || _pkg_room || { PKG=none; return 0; }
    find "$WDIR" -mindepth 1 -delete 2>/dev/null; [ -z "$(ls -A -- "$WDIR")" ] || return 0
    PKG=$B; _SPARES=0; export FAB_PKG_VIEW=1; return 0
  fi
  if ! _lay_hold "$B/t" "$B.lock"; then echo "fabd-node: no prepared packages here for this lock file (npm-$k); this job installs its own"; return 0; fi
  # pnpm sets the mode of every bin on each install, which copies the whole file up into the layer (workerd and esbuild alone:
  # 150 MiB a job): in memory where 2 GiB are free, so that it wears no drive.
  if mkdir -- "$WDIR/node_modules" && { [ ! -d "$B/w" ] || cp -a -- "$B/w/." "$WDIR/"; } && _lay_make "$WDIR/node_modules" 2097152; then
    PKG=$B; touch -c -- "$B.lock"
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
_pkg_end() {  # $1 the job's exit code, nothing of it running any more: what its layer says it did with the packages it was lent
  local y="$LAU/.modules.yaml" why=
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
  printf '3\n' > "$_LOG/$ATT.targetramfull"
}
_pkg_room() {  # no base is put on a node's disk that has under 20 GiB free
  local a; a=$(df -Pk -- "$_NR/hot" 2>/dev/null | awk 'NR == 2 { print $4 }')
  case "$a" in ''|*[!0-9]*) return 1;; esac
  [ "$a" -ge 20971520 ]
}
# The one command of a fill: `set -- "${_PKG_ARGV[@]}"`. Its store and its package manager are its own, never a cache a job writes.
_pkg_argv() {
  _PKG_ARGV=(/usr/bin/env -i "PATH=$_JPATH" "HOME=$SCRATCH/home" "TMPDIR=$SCRATCH/tmp" CI=true COREPACK_ENABLE_DOWNLOAD_PROMPT=0 "COREPACK_HOME=$SCRATCH/pkg-corepack" "XDG_CACHE_HOME=$SCRATCH/pkg-cache" "npm_config_store_dir=$SCRATCH/pkg-store" "pnpm_config_store_dir=$SCRATCH/pkg-store" /bin/bash -c 'cd -- "$1" && exec pnpm install --frozen-lockfile' fab-pkg-fill "$SCRATCH/pkg-tree")
  if [ -z "$PKG" ]; then _PKG_ARGV=(/bin/sh -c 'echo "fabd-node: no packages to prepare from this checkout (no pnpm lock file, or install scripts in a workspace package)"; exit 1')
  elif [ "$PKG" = none ]; then _PKG_ARGV=(/bin/echo "fabd-node: no packages are prepared here: this node's disk has under 20 GB free")
  elif [ -d "$PKG" ]; then _PKG_ARGV=(/bin/echo "fabd-node: the packages of this lock file are prepared here already"); fi
}
_pkg_seal() {  # after a fill that went well, its job and its processes gone: the base is named last, whole
  local n d
  [ "$_PKW" = fill ] && [ -n "$PKG" ] && [ "$RC" = 0 ] && [ ! -e "$_LOG/$ATT.kill-intent" ] && [ ! -d "$PKG" ] && _pkg_room && [ ! -L "$SCRATCH/pkg-tree" ] && [ -d "$SCRATCH/pkg-tree/node_modules" ] && [ ! -L "$SCRATCH/pkg-tree/node_modules" ] || return 0
  n=$PKG.new-$ATT
  mkdir -p -m 700 -- "$n/w" || return 0
  while IFS= read -r -d '' d; do
    mkdir -p -- "$n/w/$(dirname -- "$d")" && mv -T -- "$SCRATCH/pkg-tree/$d" "$n/w/$d" || { rm -rf --one-file-system -- "$n"; return 0; }
  done < <(cd -- "$SCRATCH/pkg-tree" && find . -path ./node_modules -prune -o -name node_modules -type d -prune -print0)
  if mv -T -- "$SCRATCH/pkg-tree/node_modules" "$n/t"; then
    # pnpm reads an install made with another store as one to make anew: it names the store every job of this repo has.
    [ ! -f "$n/t/.modules.yaml" ] || [ -L "$n/t/.modules.yaml" ] || sed -i "s|$SCRATCH/pkg-store|$_NR/hot/pnpm-store/$RKEY|g" "$n/t/.modules.yaml"
    # Node gc holds the bases to a size: it reads it here and walks no base for it.
    du -sxB1 -- "$n" 2>/dev/null | { read -r d _; printf '%s\n' "$d"; } > "$n/size"
    # The lock survives eviction. Give a refill its own hour before the folder becomes visible.
    touch -- "$PKG.lock" && mv -T -- "$n" "$PKG" && echo "fabd-node: the packages of this lock file are prepared here now (${PKG##*/}); the next jobs read them"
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
        let script = format!("set -u\n_pkg_open() {{ :; }}; _pkg_argv() {{ _PKG_ARGV=(the-install); }}; _PKW=fill\nset -- bash -c SANDBOX fabd-sandbox root keep hide key net grants true fabd-pkg-fill{block}\necho \"$*\"\nset -- true fabd-pkg-fill{block}\necho ran-unsandboxed\n");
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
_GH_LOCK={}; _NR=$1/node; RKEY=repo; _BOXED=1; LAB=; LAU=; LAW=; LAR=; LAM=0; LAFD=; LAOFD=; FAB_LAYERS=; PROPS=; _LOG=$1; _JPATH=$1/bin:$PATH; UID_=$UID
mkdir -p "$1/bin"; printf '#!/bin/sh\necho v22\n' > "$1/bin/node"; chmod +x "$1/bin/node"
{}
{}
job() {{ ATT=$1; SCRATCH=$_NR/hot/jobs/$1; WDIR=$SCRATCH/wt; LAB=; LAR=; LAFD=; LAOFD=; FAB_LAYERS=
  mkdir -p "$WDIR/pkg"; printf '%s\n' "$2" > "$WDIR/pnpm-lock.yaml"; printf '{{"scripts":{{%s}}}}\n' "${{3:-}}" > "$WDIR/pkg/package.json"; echo "schema $1" > "$WDIR/schema"; git -C "$WDIR" init -q && git -C "$WDIR" add -A; }}
installs() {{ mkdir -p "$SCRATCH/pkg-tree/node_modules/.pnpm/x/node_modules/x" "$SCRATCH/pkg-tree/node_modules/dep" "$SCRATCH/pkg-tree/pkg/node_modules"; echo "$1" > "$SCRATCH/pkg-tree/node_modules/dep/index.js"; ln -s ../../node_modules/dep "$SCRATCH/pkg-tree/pkg/node_modules/dep"; }}
df() {{ printf 'h\nx 100 0 %s\n' "$free"; }}
_PKW=fill; RC=0; job full lock-a; free=20971519; _pkg_open; _pkg_argv; echo "no-room=$("${{_PKG_ARGV[@]}}" | grep -c 'under 20 GB free')"; free=20971520
RC=1; job bad lock-a; _pkg_open; installs broken; _pkg_seal; echo "after-a-failed-fill=$(ls "$_NR"/hot/base/repo 2>/dev/null | wc -l)"
# Two fills at once, both past their look for a base: one is named, whole, and the other leaves nothing.
RC=0; job first lock-a; _pkg_open; echo "fill-sees-checkout=$(ls -A "$WDIR" | wc -l)"; first=$PKG; installs original; job second lock-a; _pkg_open; installs original; _pkg_seal & ( ATT=first; SCRATCH=$_NR/hot/jobs/first; PKG=$first; _pkg_seal ) & wait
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
        for line in ["no-room=1", "after-a-failed-fill=0", "size-said=1", "bases=1", "left-over=0", "schema-in-fill-tree=0", "one=patched", "two=original", "base=original", "store-in-base=1", "fill-sees-checkout=0", "own-path-layers=[]", "ran-outside=0", "other-lock-layers=[]", "mute-node-names=", "failed-sort=[]", "own-scripts-layers=[]", "root-script-fill-tree={}"] { assert!(said.lines().any(|l| l == line), "{line} of {said}{}", String::from_utf8_lossy(&out.stderr)); }
        let _ = std::process::Command::new("chmod").args(["-R", "u+rwx", root.to_str().unwrap()]).status();
        let _ = std::fs::remove_dir_all(&root);
    }
}
