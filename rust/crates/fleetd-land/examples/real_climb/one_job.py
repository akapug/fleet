#!/usr/bin/env python3
"""The whole climb inside one job: one_job.py FLEET_LAND_BINARY TRUNK_COMMIT RUNGS_JSON [ROOMS] [CORES_A_ROOM]

As a job, on cores of its own (fewer make the seconds worthless):
    fab run --cores 24 --exact WHY --host NODE --strict WHY --ref ENGINE_COMMIT --scratch-gb 60 --wall-min 240 --detach -- bash -c '
        (cd rust && cargo build --offline -p fleetd-gates --bin fleet-land) &&
        exec python3 rust/crates/fleetd-land/examples/real_climb/one_job.py "$CARGO_TARGET_DIR/debug/fleet-land" TRUNK_COMMIT RUNGS_JSON 3 8'

It makes private copies of the repository this checkout is of, sets main back to before the changes, and starts
`fleet-land run` over each with warm rooms on this very box. RUNGS_JSON: a list of {"last" or "from" and "count", "rate",
"at_once", "rooms", "door", "cores", "types", "base", "minutes"}: "last": 30 are the newest 30 or so before TRUNK_COMMIT, from a commit that was main itself.
"door" changes the engine's own settings for a rung, for example {"together": 0, "checks_at_once": 1}; checks_at_once has to
be the number of rooms, or no change ever waits for one. Every rung begins on a main of its own; the rooms stay warm from one
to the next, and each builds main once before the clock runs. TRUNK_COMMIT may be a list that changes.py
wrote with the engine's log; the bad ones in it are not in main's history, so ENGINE_COMMIT has to hold them. No test runs
here: this measures the way in. The engine's own log of each rung goes to climb-out/ (fab run --artifact climb-out). After each rung main is compiled whole, in the engine's room but without it.
"""
import gzip
import json
import os
import runpy
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor

BINARY, TRUNK, RUNGS = os.path.abspath(sys.argv[1]), sys.argv[2], json.loads(sys.argv[3])
ROOMS, CORES = (sys.argv[4:6] + ["2", "8"][len(sys.argv[4:6]):])
SECOND = 3  # so many reds can be asked again at once
HERE = os.path.dirname(os.path.abspath(__file__))
WORK = os.path.join(os.environ.get("FAB_JOB_SCRATCH") or os.environ["TMPDIR"], "climb")
KEEP = os.path.join(os.environ.get("FAB_JOB_DURABLE") or WORK, "climb")
SRC = subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True, text=True).stdout.strip()
WHO = {f"GIT_{a}_{b}": v for a in ("AUTHOR", "COMMITTER") for b, v in (("NAME", "climb"), ("EMAIL", "climb@example.invalid"))}
SCCACHE_DIR = os.path.join(WORK, "sccache")
SCCACHE_UDS = os.path.join(os.environ.get("TMPDIR") or WORK, f"climb-sccache-{os.getpid()}.sock")
ENV = dict(
    os.environ,
    GIT_CONFIG_GLOBAL="/dev/null",
    CLIMB_WORK=WORK,
    CLIMB_SECOND=str(SECOND),
    FAB_CACHE_HOME=WORK,
    SCCACHE_DIR=SCCACHE_DIR,
    SCCACHE_SERVER_UDS=SCCACHE_UDS,
    CARGO_BUILD_JOBS=str(CORES),
    **WHO,
)


def run(*args, **more):
    ran = subprocess.run(args, env=dict(ENV, **more.pop("env", {})), stdout=subprocess.PIPE, text=True, **more)
    if ran.returncode:
        raise SystemExit(f"{args[:4]} ended {ran.returncode}: {ran.stdout[-500:]}")
    return ran.stdout.strip()


def say(*words):
    print(time.strftime("%H:%M:%S"), *words, flush=True)


for folder in (WORK, KEEP, SCCACHE_DIR, os.path.dirname(SCCACHE_UDS)):
    os.makedirs(folder, exist_ok=True)
changes = os.path.join(KEEP, "changes.jsonl")
gitdir = run("git", "-C", SRC, "rev-parse", "--absolute-git-dir")
if os.path.isfile(TRUNK):
    shutil.copy(TRUNK, changes)
    TRUNK = next(r["landed"] for r in map(json.loads, reversed(open(changes).readlines())) if not r.get("bad"))
else:
    with open(changes, "w") as f:
        subprocess.run([sys.executable, os.path.join(HERE, "changes.py"), gitdir, TRUNK, "300"], check=True, stdout=f, env=ENV)
rows = [json.loads(line) for line in open(changes)]
was_main = set(run("git", "--git-dir", gitdir, "rev-list", "--first-parent", "-n", "2000", TRUNK).split())
objects = run("git", "-C", SRC, "rev-parse", "--path-format=absolute", "--git-path", "objects")
deeper = [line.strip() for line in open(objects + "/info/alternates")] if os.path.exists(objects + "/info/alternates") else []


def begins(rung):
    """Its first change and how many. Main can only be set back to a commit that was main."""
    if "from" in rung:
        return rung["from"], rung["count"]
    at = max(i for i, r in enumerate(rows) if r["landed_on"] in was_main and i <= len(rows) - rung["last"])
    return at, len(rows) - at


shipped = json.load(open(os.path.join(SRC, "rust/crates/fleetd-store/src/settings/shipped_fleet.json")))


def find(doc, key):
    if isinstance(doc, dict):
        if key in doc:
            return doc[key]
        for value in doc.values():
            if (got := find(value, key)) is not None:
                return got
    return None


# Match the live landing door's single workspace check rather than shipped_fleet.json's two-pass ships.args check.
LIVE_TYPES = [
    "sh",
    "-c",
    "cd rust && export CARGO_INCREMENTAL=1 && exec cargo check --offline --locked --workspace --all-targets --keep-going --message-format short",
]
# What was a danger has been read in its time: history landed it. No hook stands before a private copy.
project = json.loads((find(shipped, "land.next.projects") or {})["default"][0].split("=", 1)[1])
project.update(name="copy", trunk="main", types=LIVE_TYPES, dangers={}, guard=None, tests=[], job=[], jobs={})
# The look at names and secrets as it was asked before it had a script of its own: a main of the past does not hold that script.
LEAK = 'l=$(mktemp) && cd checks && git diff -z --name-only --diff-filter=d "$1" "$2" >"$l" && xargs -0 -r go run . --only leak --root .. --settings "$PWD/settings.json" --base "$1" --files <"$l"; c=$?; rm -f "$l"; exit $c'
engine = json.load(open(os.path.join(SRC, "rust/crates/fleetd-land/scoreboard.json")))["engine"]
engine["engine"].update(hunts_at_once=1, look_ms=15000)
engine["engine"]["out"]["apart_ms"] = 120000
engine["door"]["check_ms"] = 1800000


def made(n, start, rooms_now, cores, door, types=None):
    """A copy whose main is `start`, and the settings of the process that stands for it."""
    home, copy = os.path.join(KEEP, f"home{n}"), os.path.join(KEEP, f"copy{n}.git")
    land = os.path.join(home, "_global/land")
    os.makedirs(land)
    run("git", "init", "-q", "--bare", copy)
    with open(copy + "/objects/info/alternates", "w") as f:
        f.write("\n".join([objects, *deeper]) + "\n")
    # A main of the past still says that Git joins the lists of the test files itself (merge=union). That brought deleted lines
    # back and turned two climbs red; it is cured on main, and the engine reads it from the main it lands on.
    tells = subprocess.run(["git", "--git-dir", copy, "show", start + ":.gitattributes"], env=ENV, check=True, capture_output=True, text=True).stdout
    index = {"GIT_INDEX_FILE": os.path.join(WORK, f"index-start{n}")}
    run("git", "--git-dir", copy, "read-tree", start, env=index)
    blob = run("git", "--git-dir", copy, "hash-object", "-w", "--stdin", input="".join(row for row in tells.splitlines(True) if "merge=union" not in row))
    run("git", "--git-dir", copy, "update-index", "--cacheinfo", f"100644,{blob},.gitattributes", env=index)
    run("git", "--git-dir", copy, "update-ref", "refs/heads/main", run("git", "--git-dir", copy, "commit-tree", run("git", "--git-dir", copy, "write-tree", env=index), "-p", start, "-m", "the climb begins here"))
    for name in (os.path.join(land, "copy"), os.path.join(WORK, f"rooms-from{n}")):
        run("git", "init", "-q", name)
        with open(os.path.join(name, ".git/objects/info/alternates"), "w") as f:
            f.write(copy + "/objects\n")
    room = os.path.join(SRC, "scripts/land-room")
    rooms = {"start": ["bash", "-c", 'cd "$0" && exec "$@"', os.path.join(WORK, f"rooms-from{n}"), room, "{port}", "{word}", str(rooms_now), str(cores), "first"], "dir": os.path.join(KEEP, f"said{n}"), "runner": "rooms", "again_ms": 5000, "free_ms": 1800000, "silent_ms": 1800000}  # only the rooms answer here
    looks(copy, start)
    with open(os.path.join(land, "copy.json"), "w") as f:
        json.dump({"project": dict(project, url=copy, types=types or project["types"]), "log": os.path.join(land, "copy.jsonl"), "fab": os.path.join(HERE, "fab_here.py"), "door": dict(engine["door"], **door), "rooms": rooms,
                   "engine": engine["engine"], "list_wall_ms": 600000, "tests_a_job": 2000, "tests_jobs": []}, f, indent=1)
    return home, copy, land


room_script = runpy.run_path(os.path.join(SRC, "scripts/land-room"), run_name="read")


def types_in(room, copy, commit, cores, types=None):
    """The whole type check in a room of the engine's, but without the engine: how it ended, and what it said."""
    run("git", "-C", room, "fetch", "-q", copy, commit)
    run("git", "-C", room, "checkout", "-q", "-f", "--detach", commit)
    env = dict(ENV, CARGO_TARGET_DIR=room + ".target", CARGO_BUILD_BUILD_DIR=room + ".target", CARGO_INCREMENTAL="1", CARGO_BUILD_JOBS=str(cores))
    ran = subprocess.run(types or project["types"], cwd=room, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return ran.returncode == 0, [text[:300] for text in ran.stdout.splitlines() if "error" in text][:4]


def looks(copy, start):
    """Asks the look at names and secrets once, of the main where the rung begins: a red here is cheap, one after the rooms is not."""
    room = os.path.join(WORK, "look")
    run("git", "init", "-q", room)
    run("git", "-C", room, "fetch", "-q", copy, start)
    run("git", "-C", room, "checkout", "-q", "-f", "--detach", start)
    if not all(os.path.exists(os.path.join(room, word)) for word in project["secrets"] if word.startswith("scripts/")):
        project["secrets"] = ["sh", "-c", LEAK, "scan", "{parent}", "{commit}"]
    asks = [{"{parent}": start + "^", "{commit}": start}.get(word, word) for word in project["secrets"]]
    ran = subprocess.run(asks, cwd=room, env=ENV, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    if ran.returncode:
        raise SystemExit(f"the look at names and secrets is red where the climb begins: {ran.stdout[-1500:]}")


def build_main(copy, land, rooms_now, cores, types=None):
    """Every room and the second box build main once, at the same moment, before the engine stands: it uses its rooms at once,
    and orders would not reach every room, since it checks several with one."""
    head = run("git", "--git-dir", copy, "rev-parse", "refs/heads/main")
    tree = run("git", "--git-dir", copy, "rev-parse", head + "^{tree}")
    began = time.time()
    check = types or project["types"]
    rooms = [os.path.join(WORK, "land-rooms", str(n)) for n in range(rooms_now)]
    for room in rooms:
        run("git", "init", "-q", room)
        if room_script.get("distrust"):  # a build folder without the note that this leaves is thrown away by the room
            run("git", "-C", room, "fetch", "-q", copy, head)
            run("git", "-C", room, "checkout", "-q", "-f", "--detach", head)
            room_script["distrust"](room, tree)
    with ThreadPoolExecutor(rooms_now + SECOND) as all_of_them:
        # The places that are asked after a red have to be warm as well: asked at the same moment, each takes its own.
        second = [all_of_them.submit(run, sys.executable, os.path.join(HERE, "fab_here.py"), "test", "--repo", os.path.join(land, "copy"), "--ref", head, "--tree", tree, "--wall-min", "60", "--", *check, env={"CARGO_BUILD_JOBS": str(cores)}) for _ in range(SECOND)]
        built = list(all_of_them.map(lambda room: types_in(room, copy, head, cores, check), rooms))
        [one.result() for one in second]
    if not all(good for good, _ in built):
        raise SystemExit(f"main does not build where the climb begins: {built}")
    say(f"{rooms_now} rooms and the second box have built main after {time.time() - began:.0f} s")


def first_order(copy, land):
    """One order on the whole workspace goes the engine's own way before the clock runs."""
    bare = lambda *a, **m: run("git", "--git-dir", copy, *a, **m)
    head = bare("rev-parse", "refs/heads/main")
    began = time.time()
    index = {"GIT_INDEX_FILE": os.path.join(WORK, "index")}
    was = subprocess.run(["git", "--git-dir", copy, "show", head + ":rust/Cargo.toml"], check=True, capture_output=True, text=True).stdout
    bare("read-tree", head, env=index)
    bare("update-index", "--cacheinfo", "100644," + bare("hash-object", "-w", "--stdin", input="# The climb's first order.\n" + was) + ",rust/Cargo.toml", env=index)
    tip = bare("commit-tree", bare("write-tree", env=index), "-p", head, "-m", "the way in is warm")
    orders = os.path.join(land, "copy.orders")
    os.makedirs(orders, exist_ok=True)
    path = os.path.join(orders, "0-warm")
    with open(path + ".new", "w") as f:
        json.dump({"enter": {"project": "copy", "asked": {"from": copy, "branch": "warm", "tip": tip, "base": head, "author": "past", "author_family": "past"}}}, f)
    os.rename(path + ".new", path + ".order")
    while not os.path.exists(path + ".said"):
        if time.time() - began > 5400 or stands.poll() is not None:
            raise SystemExit("the first order had no answer")
        time.sleep(1)
    said = json.load(open(path + ".said"))
    say(f"warm after {time.time() - began:.0f} s:", said)
    if not said["done"]:
        raise SystemExit("the first order did not go in")


def compiles(copy, commit, cores, types=None):
    began = time.time()
    good, errors = types_in(os.path.join(WORK, "land-rooms/0"), copy, commit, cores, types)
    say(f"MAIN {commit[:11]} compiles whole: {good} in {time.time() - began:.0f} s", *errors)


say(f"{os.uname().nodename}, {ROOMS} rooms of {CORES} cores, FAB_CORES {os.environ.get('FAB_CORES')}, records {KEEP}")
for n, rung in enumerate(RUNGS):
    at, count = begins(rung)
    rooms_now = int(rung.get("rooms", ROOMS))
    cores = int(rung.get("cores", CORES))
    types = rung.get("types", LIVE_TYPES)
    home, copy, land = made(n, rows[at]["landed_on"], rooms_now, cores, rung.get("door", {}), types)
    say(f"RUNG {n}, {rooms_now} rooms of {cores} cores, {rung.get('door', 'the door as shipped')}: {count} changes from #{at} on {rows[at]['landed_on'][:11]} at {rung['rate']} an hour")
    build_main(copy, land, rooms_now, cores, types)
    with open(os.path.join(KEEP, f"engine{n}.txt"), "w") as said:
        stands = subprocess.Popen([BINARY, "--home", home, "run", "copy"], env=dict(ENV, CARGO_BUILD_JOBS=str(cores)), stdout=said, stderr=said)
    first_order(copy, land)
    subprocess.run([sys.executable, os.path.join(HERE, "climb.py"), home, "copy", changes, str(at), str(count), str(rung["rate"]), os.path.join(KEEP, f"rung{n}.json"), str(rung.get("at_once", 1)), rung.get("base", "wait"), str(rung.get("minutes", 0))], env=ENV, check=False)
    stands.terminate()
    stands.wait()
    os.makedirs(os.path.join(SRC, "climb-out"), exist_ok=True)
    with open(os.path.join(land, "copy.jsonl"), "rb") as whole, gzip.open(os.path.join(SRC, "climb-out", f"rung{n}.jsonl.gz"), "wb") as kept:
        shutil.copyfileobj(whole, kept)
    # Every commit that was made and checked, with its parent and whose it is: who was green in a group and did not go in with it.
    checked = {json.loads(row)["event"]["answered"]["place"]["commit"] for row in open(os.path.join(land, "copy.jsonl")) if '"answered"' in row}
    with open(os.path.join(SRC, "climb-out", f"rung{n}-commits.txt"), "w") as f:
        subprocess.run(["git", "-C", os.path.join(land, "copy"), "log", "--stdin", "--first-parent", "--format=%H %P%n%B%x00"], input="\n".join([*checked, "^" + rows[at]["landed_on"]]), env=ENV, stdout=f, text=True)
    time.sleep(15)
    print(subprocess.run(["grep", "-avE", "^[0-9:]+Z (landed|waited)", os.path.join(KEEP, f"engine{n}.txt")], capture_output=True, text=True).stdout[-3000:], flush=True)
    compiles(copy, run("git", "--git-dir", copy, "rev-parse", "refs/heads/main"), cores * rooms_now, types)
say("records stay in", KEEP)
