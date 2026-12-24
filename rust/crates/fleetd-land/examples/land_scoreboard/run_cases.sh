#!/bin/sh
# run_cases.sh COMMIT RUNNING [ONLY]: the planted cases of real_cases.rs against exactly COMMIT. RUNNING is the commit of the
# process that lands real changes now, so that each line says whether it was the running one. ONLY is the numbers of
# some cases in one word, as 09 or "13 14"; 11 stands alone. Run it on a node, never on a hub.
set -e
commit=$1 running=$2 only=$3
here=$(cd "$(dirname "$0")" && pwd)
top=$(git -C "$here" rev-parse --show-toplevel)
target=${CARGO_TARGET_DIR:-$top/rust/target}
work=$(mktemp -d)
git -C "$top" worktree add -q --detach "$work/src" "$commit"
trap 'git -C "$top" worktree remove --force "$work/src"; rm -rf "$work"' EXIT
sha=$(git -C "$work/src" rev-parse HEAD)
[ "$sha" = "$running" ] && is=RUNNING || is="NOT the running one"
# Live is read by the rows this engine writes; the cases are the same for all.
live=main
[ -e "$work/src/rust/crates/fleetd-land/src/line.rs" ] && live=line
[ -e "$work/src/rust/crates/fleetd-land/src/live.rs" ] && live=pointer
grep -q "fn with_seal" "$work"/src/rust/crates/fleetd-gates/src/land/*.rs && door=signed || door=unsigned
cat "$here/real_cases.rs" "$here/real_cases_$live.rs" "$here/real_cases_$door.rs" >>"$work/src/rust/crates/fleetd-gates/tests/land_next.rs"
echo "ENGINE $sha | $is | what differs from the commit: $(git -C "$work/src" diff --name-only | tr '\n' ' ')"
cd "$work/src/rust"
# 11: a busy hour on the commit's own scoreboard. It found what the small case 10 did not: two hunts, each with one half of a pair.
busy() {
  LAND_COMMIT=$sha CARGO_TARGET_DIR=$target cargo run -q --config 'profile.dev.package.fleetd-land.opt-level=2' -p fleetd-land --example land_scoreboard -- land 3000 shell-python --set seed=1223 2>"$work/busy" | grep '^RUN ' | python3 -c '
import json, sys
for l in sys.stdin:
    r = json.loads(l[4:])
    who = [w["change"] for w in r.get("innocent_ones", [])]
    word = "WRONG" if r["innocent"] or r["sure_missed"] else "RIGHT"
    print("CASE 11 | planted: shell and Python, 3,000 an hour, seed 1223, 126 faults, pairs among them | seen: %d taken out, %d still in, and %d more that are red only now and then; innocent out: %d %s | %s" % (r["out"], r["sure_missed"], r["missed"] - r["sure_missed"], r["innocent"], " ".join(who), word))
' || { echo "error: case 11 has no row"; grep -E '^error|panicked' "$work/busy" | head -3; }
}
if [ "$only" = 11 ]; then busy; exit 0; fi
# shellcheck disable=SC2046 # one word a case
CARGO_TARGET_DIR=$target cargo test -q -p fleetd-gates --test suite -- $([ -n "$only" ] || echo planted_; for n in $only; do echo "planted_$n"; done) --nocapture --test-threads 3 2>&1 | sed 's/^[.F]*CASE /CASE /' | grep -E '^CASE|^error|panicked|^test result|-->|^  *(left|right):|live never' || true
[ -z "$only" ] || exit 0
busy
# 8: what the project's own lister says every test reads, before and after a word in a file outside all crates.
python3 - <<'EOF' || true
import os, subprocess
from importlib.machinery import SourceFileLoader as L
import sys
sys.dont_write_bytecode = True
m = L("lister", "../scripts/land-tests-cargo").load_module()
git = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null", *a], check=True)
one = m.reads(os.getcwd())
open("../docs/README-planted.md", "w").write("one word\n")
git("add", "../docs/README-planted.md"); git("commit", "-q", "-m", "a word in a document")
two = m.reads(os.getcwd())
moved = sum(one[k] != two[k] for k in one)
print(f"CASE 8a | planted: a new document outside all crates | seen: the digest changed for {moved} of {len(one)} crates, so all their kept answers are thrown away | {'WRONG' if moved > len(one) // 10 else 'RIGHT'}")
os.environ["RUSTFLAGS"] = "--cfg planted"
three = m.reads(os.getcwd())
print(f"CASE 8b | planted: other compiler flags, same files | seen: the digest changed for {sum(two[k] != three[k] for k in two)} of {len(two)} crates | {'WRONG' if two == three else 'RIGHT'}")
EOF
