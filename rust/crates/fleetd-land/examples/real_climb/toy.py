#!/usr/bin/env python3
"""The landing process itself at a speed no real project of ours has: toy.py FLEET_LAND_BINARY RUNGS_JSON

RUNGS_JSON: a list of {"rate": an hour, "minutes": 15, "rooms": 8, "push_ms": 0, "compact_log": false, "door": {..}, "follow": {"lowest", "highest", "cores"}}. The clock, Git, the log on the disk, the orders,
the checks and the tests are real, the project is not: AREAS folders of one Python module and one test each. The type check
compiles every module, which takes a second or two. Each change writes one line that no other writes, and no neighbour of
one, so all of them join; CLASH of them write the very line of one before them, and only these may be refused for a clash. BAD
are planted, half with a line that does not compile, half with one that only the area's test sees. push_ms is ACTED: how
long main's address takes to answer a push, for one that is not on this box.

With "layer_s" the length of a check is ACTED too, and it is like that of a project whose parts are built on one another: each
area stands in one of LAYERS layers, a room builds again the lowest one that changed and all above it, layer_s seconds each,
and the first layer with an error ends the check and hides what is wrong above it. "asked_at": the second at which each change
comes, instead of rate. "areas", "bad", "clash" stand for AREAS, BAD and CLASH; "by_test": how many of the bad only a test sees.
"""
import collections
import gzip
import json
import os
import random
import resource
import shutil
import subprocess
import sys
import time

BINARY, RUNGS = os.path.abspath(sys.argv[1]), json.loads(sys.argv[2])
HERE = os.path.dirname(os.path.abspath(__file__))
SRC = subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True, text=True).stdout.strip()
WORK = os.path.join(os.environ.get("FAB_JOB_SCRATCH") or os.environ["TMPDIR"], "toy")
OUT = os.path.join(SRC, "climb-out")  # the engine's own log: fab run --artifact climb-out
AREAS, BAD, CLASH = 400, 0.05, 0.05
WHO = {f"GIT_{a}_{b}": v for a in ("AUTHOR", "COMMITTER") for b, v in (("NAME", "toy"), ("EMAIL", "toy@example.invalid"))}
ENV = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", CLIMB_WORK=WORK, CLIMB_SECOND="6", CLIMB_BOXES="1", FAB_CACHE_HOME=WORK, **WHO)

CHECK = r"""
import glob, sys
bad = 0
for _ in range(7):
    for path in sorted(glob.glob("a*/m.py")):
        try:
            compile(open(path).read(), path, "exec")
        except SyntaxError as e:
            print(f"error: {path}:{e.lineno}: {e.msg}")
            bad = 1
    if bad:
        break
sys.exit(bad)
"""
LAYERS = 8
LAYERED = r"""
import glob, hashlib, os, sys, time
kept, below = os.path.join(os.environ["CARGO_TARGET_DIR"], "layers"), hashlib.sha256()
os.makedirs(kept, exist_ok=True)
for layer in range(LAYERS):
    wrong = []
    for path in sorted(p for p in glob.glob("a*/m.py") if int(p[1:].split("/")[0]) % LAYERS == layer):
        text = open(path).read()
        below.update(text.encode())
        try:
            compile(text, path, "exec")
        except SyntaxError as e:
            wrong.append(f"error: {path}:{e.lineno}: {e.msg}")
    built = os.path.join(kept, str(layer))
    if os.path.exists(built) and open(built).read() == below.hexdigest():
        continue
    time.sleep(LAYER_S)
    if wrong:
        print("\n".join(wrong), flush=True)
        sys.exit(1)
    open(built, "w").write(below.hexdigest())
"""
TESTS = r"""
import json, os, runpy, sys
run = sys.argv[1:2] == ["--run"]
asked = json.load(open(sys.argv[3])) if run else [[d, d + "/m.py", "small"] for d in sorted(os.listdir(".")) if os.path.exists(d + "/m.py")]
for test in asked:
    there, passed = os.path.exists(test[1]), False
    if run and there:
        try:
            passed = max(v for k, v in runpy.run_path(test[1]).items() if k.startswith("K")) < 1000
        except Exception:
            pass
    for _ in range(int(sys.argv[2]) if run else 1):
        print(json.dumps({"test": test, **({"gone": True} if not there else {"passed": passed} if run else {})}))
"""


def git(copy, *args, **more):
    return subprocess.run(["git", "--git-dir", copy, *args], check=True, env=ENV, stdout=subprocess.PIPE, text=True, **more).stdout.strip()


def say(*words):
    print(time.strftime("%H:%M:%S"), *words, flush=True)


def made(folder, count, seed, r):
    """The project and all its changes, each written on the first main: (tip, kind) in order. kind "clash": another holds its line."""
    copy, dice = os.path.join(folder, "copy.git"), random.Random(seed)
    AREAS_, BAD_, CLASH_, by_test = r.get("areas", AREAS), r.get("bad", BAD), r.get("clash", CLASH), r.get("by_test", 0.5)
    check = f"LAYERS, LAYER_S = {LAYERS}, {r['layer_s']}\n" + LAYERED if "layer_s" in r else CHECK
    git(copy, "init", "-q", "--bare", copy)
    lines = max(60, 3 * (count // AREAS_ + 1))  # Git joins two changes only where a line stands between them
    free = [(area, line) for area in range(AREAS_) for line in range(0, lines, 3)]
    dice.shuffle(free)
    text = lambda area: [f"K{area}_{n} = {n % 60}\n" for n in range(lines)]
    held = []
    stream, tips, who = [], [], "toy <toy@example.invalid> 1798000000 +0000"
    blob = lambda path, body: f"M 100644 inline {path}\ndata {len(body)}\n{body}\n"
    files = {f"a{n}/m.py": "".join(text(n)) for n in range(AREAS_)} | {"check.py": check, "tests.py": TESTS}
    stream.append(f"commit refs/heads/main\nmark :1\ncommitter {who}\ndata 4\nseed\n" + "".join(blob(p, b) for p, b in files.items()))
    for n in range(count):
        kind = ("types" if dice.random() < 1 - by_test else "test") if dice.random() < BAD_ else None
        if kind is None and len(held) > 60 and dice.random() < CLASH_:  # the other one is in by then, so this one is refused
            kind, (area, line) = "clash", held.pop(dice.randrange(len(held) - 60))
        else:
            area, line = free.pop()
            held += [(area, line)] if kind is None else []
        now = text(area)
        now[line] = now[line].rstrip() + f"  # {n}\n" if kind in (None, "clash") else f"K{area}_{line} = = {n}\n" if kind == "types" else f"K{area}_{line} = {100000 + n}\n"
        stream.append(f"commit refs/tips/{n}\nmark :{n + 2}\ncommitter {who}\ndata {len(str(n))}\n{n}\nfrom :1\n" + blob(f"a{area}/m.py", "".join(now)))
        tips.append(kind)
    subprocess.run(["git", "--git-dir", copy, "fast-import", "--quiet"], check=True, env=ENV, input="".join(stream), text=True)
    names = dict(row.split()[::-1] for row in git(copy, "for-each-ref", "--format=%(objectname) %(refname)", "refs/tips").splitlines())
    return copy, [(names[f"refs/tips/{n}"], kind) for n, kind in enumerate(tips)]


def memory(pid):
    """What the process holds in memory, in MB."""
    try:
        return next(int(row.split()[1]) // 1024 for row in open(f"/proc/{pid}/status") if row.startswith("VmRSS"))
    except (OSError, StopIteration):
        return None


def written(pid):
    """How often the process has written and how many MB: an answer, a row of the log or a line on the screen each count."""
    try:
        seen = dict(row.split(": ") for row in open(f"/proc/{pid}/io").read().splitlines())
        return {"writes": int(seen["syscw"]), "mb": round(int(seen["wchar"]) / 1e6, 1)}
    except (OSError, KeyError, ValueError):
        return None


def core_s():
    """What this job has used until now, every process of it. None: the box does not say."""
    try:
        group = open("/proc/self/cgroup").read().strip().rsplit("::", 1)[-1]
        return int(open(f"/sys/fs/cgroup{group}/cpu.stat").readline().split()[1]) / 1e6
    except (OSError, ValueError, IndexError):
        return None


def rung(number, r):
    rate, minutes, follow = r["rate"], r.get("minutes", 15), r.get("follow")
    rooms = follow["highest"] if follow else r.get("rooms", 8)
    came = r.get("asked_at") or [n * 3600 / rate for n in range(round(rate * minutes / 60))]
    folder = os.path.join(WORK, f"rung{number}")
    land = os.path.join(folder, "home/_global/land")
    os.makedirs(land)
    copy, changes = made(folder, len(came), r.get("seed", 1223 + number), r)
    seed = git(copy, "rev-parse", "refs/heads/main")
    if r.get("push_ms"):
        hook = os.path.join(copy, "hooks/pre-receive")
        open(hook, "w").write(f"#!/bin/sh\nexec sleep {r['push_ms'] / 1000}\n")
        os.chmod(hook, 0o755)
    for name in (os.path.join(land, "toy"), os.path.join(folder, "rooms-from")):
        subprocess.run(["git", "init", "-q", name], check=True, env=ENV)
        open(os.path.join(name, ".git/objects/info/alternates"), "w").write(copy + "/objects\n")
    engine = json.load(open(os.path.join(SRC, "rust/crates/fleetd-land/scoreboard.json")))["engine"]
    engine["engine"]["behind"].update(cores=6, round_ms=30000)
    engine["engine"]["out"].update(apart_ms=120000, out_an_hour=5000, tests_at=["tests.py"])
    project = {"name": "toy", "url": copy, "trunk": "main", "secrets": [], "types": ["python3", "check.py"], "test": ["sh", "-c", "exit 0"], "tests": ["python3", "tests.py"],
               "parts": ["sh", "-c", 'git ls-tree -d --name-only "$1"', "parts", "{commit}"], "dangers": {}, "job": [], "door_core_ms": 1000, "chosen_core_ms": 1000}
    start = ["bash", "-c", 'cd "$0" && exec "$@"', os.path.join(folder, "rooms-from"), os.path.join(SRC, "scripts/land-room"), "{port}", "{word}", str(rooms), "1", "first"]
    log = os.path.join(land, "toy.jsonl")
    json.dump({"project": project, "log": log, "fab": os.path.join(HERE, "fab_here.py"), "door": {**engine["door"], "checks_at_once": rooms, **r.get("door", {})}, "engine": engine["engine"], "compact_log": r.get("compact_log", False), "list_wall_ms": 60000, "tests_a_job": 400, "tests_jobs": [],
               "rooms": {"start": start, "dir": os.path.join(folder, "said"), "runner": "rooms", "follow": follow, "again_ms": 5000, "free_ms": 600000, "silent_ms": 600000}}, open(os.path.join(land, "toy.json"), "w"), indent=1)
    orders = os.path.join(land, "toy.orders")
    os.makedirs(orders)
    said_to, wrote = open(os.path.join(folder, "engine.txt"), "w"), None
    stands = subprocess.Popen([BINARY, "--home", os.path.join(folder, "home"), "run", "toy"], env=ENV, stdout=said_to, stderr=said_to)
    asked, ends, line, size, spent, used = {}, {}, [], [], [], resource.getrusage(resource.RUSAGE_CHILDREN)

    def hand_in(name, tip):
        path = os.path.join(orders, name)
        with open(path + ".new", "w") as f:
            json.dump({"enter": {"project": "toy", "asked": {"from": copy, "branch": name, "tip": tip, "base": seed, "author": "toy", "author_family": "toy"}}}, f)
        os.rename(path + ".new", path + ".order")
        asked[name] = time.time()

    def look():
        for entry in os.scandir(orders):
            name = entry.name[:-5]
            if entry.name.endswith(".said") and name in asked and name not in ends:
                ends[name] = (time.time(), json.load(open(entry.path)))
                os.remove(entry.path)

    say(f"RUNG {number}: {rate} an hour for {minutes} minutes, {len(changes)} changes, {sum(k in ("types", "test") for _, k in changes)} planted bad, {sum(k == "clash" for _, k in changes)} planted clashes, {rooms} rooms of 1 core, push acted {r.get('push_ms', 0)} ms")
    zero, n, next_mark = time.time() + 20, 0, 60  # the rooms come up
    after, begun = minutes * 60 + r.get("after_s", 300), core_s() or 0
    while (now := time.time() - zero) < after + 600 and stands.poll() is None and (len(ends) < len(changes) or now < after):
        while n < len(changes) and now >= came[n]:
            hand_in(f"c{n}", changes[n][0])
            n += 1
        look()
        if now >= next_mark:
            line.append(len(asked) - len(ends))
            size.append(memory(stands.pid))
            wrote = written(stands.pid) or wrote
            spent.append(round((core_s() or 0) - begun))
            say(f"minute {len(size)}: engine {size[-1]} MB, landed {sum(e[1]['done'] for e in ends.values())}, answered {len(ends)} of {len(asked)}, {line[-1]} stand, {spent[-1]} core-s, log {os.path.getsize(log) / 1e6:.1f} MB, written {wrote}")
            if spent[-1] > r.get("core_s_max", 1e9) and len(changes) > n:
                say(f"stopped after {now:.0f} s: {spent[-1]} core-seconds are spent")
                del changes[n:]
            next_mark += 60
        time.sleep(0.05)
    took = resource.getrusage(resource.RUSAGE_CHILDREN)
    own = open(f"/proc/{stands.pid}/stat").read().rsplit(")", 1)[1].split() if stands.poll() is None else ["0"] * 20
    stands.terminate()
    stands.wait()
    end = resource.getrusage(resource.RUSAGE_CHILDREN)
    said_to.close()
    os.makedirs(OUT, exist_ok=True)
    with open(log, "rb") as whole, gzip.open(os.path.join(OUT, f"toy{number}.jsonl.gz"), "wb") as kept:
        shutil.copyfileobj(whole, kept)
    shutil.copy(said_to.name, os.path.join(OUT, f"toy{number}-engine.txt"))
    print("".join(row for row in open(said_to.name, errors="replace") if " landed" not in row)[-1500:], flush=True)
    kind = {f"c{i}": k for i, (_, k) in enumerate(changes)}
    good = {name: e for name, e in ends.items() if e[1]["done"]}
    waits, on = sorted(e[0] - asked[name] for name, e in good.items()), collections.Counter()
    for _, e in good.values():
        for words in e["lines"][1:]:
            part = words.split()
            if part[0] == "waited" and part[2] == "ms":
                on[part[-1]] += int(part[1])
    rows = [json.loads(row) for row in open(log)]
    kinds = collections.Counter(next(iter(row["event"])) for row in rows)
    at = {row["event"]["landed"]["change"]: row["at_ms"] for row in rows if "landed" in row["event"]}
    out = {row["event"]["taken_out"]["change"]: row["at_ms"] for row in rows if "taken_out" in row["event"]}
    checks = [row["event"]["answered"] for row in rows if "answered" in row["event"] and "types" in str(row["event"]["answered"]["check"])[:8]]
    bad = {name for name, k in kind.items() if k in ("types", "test")}
    seen = [c for c in out if c in bad]
    refused = {name: e[1]["lines"][0].split("): ", 1)[-1] for name, e in ends.items() if not e[1]["done"]}
    unplanned = {name: words for name, words in refused.items() if not kind[name]}
    minutes_out = sorted((out[c] - at[c]) / 60000 for c in seen if c in at)
    share = lambda all_, p: round(all_[min(int(len(all_) * p), len(all_) - 1)], 1) if all_ else None
    in_time = sum(e[0] - zero <= minutes * 60 for e in good.values())
    print("TABLE", json.dumps({"asked_an_hour": rate, "minutes": minutes, "push_ms_acted": r.get("push_ms", 0), "asked": n, "in": len(good), "in_an_hour_while_asked": round(in_time * 60 / minutes), "half_s": share(waits, 0.5), "p90_s": share(waits, 0.9), "p95_s": share(waits, 0.95), "last_in_s": round(max(e[0] for e in good.values()) - zero) if good else None, "worst_s": share(waits, 1),
          "line_by_minute": line, "no_answer": n - len(ends), "good_refused": len(unplanned), "why": [f"{name}: {words[:300]}" for name, words in list(unplanned.items())[:5]], "clashes": sum(k == "clash" for k in kind.values()), "clashes_refused": sum(kind[name] == "clash" for name in refused), "clash_words": next((words[:200] for name, words in refused.items() if kind[name] == "clash"), None),
          "bad_by_types": sum(k == "types" for k in kind.values()), "of_those_in": sum(kind[c] == "types" for c in good), "bad_by_test_in": sum(kind[c] == "test" for c in good), "bad_out": len(seen), "out_min_half": share(minutes_out, 0.5), "out_min_worst": share(minutes_out, 1), "bad_still_in": sorted(c for c in good if c in bad and c not in out)[:9], "innocent_out": len([c for c in out if c not in bad]), "innocent_names": [c for c in out if c not in bad][:9],
          "waited_s_a_landing": {k: round(v / 1000 / max(1, len(good)), 2) for k, v in on.most_common()}, "types_checks": len(checks), "check_s_half": share(sorted((c["ended_ms"] - c["started_ms"]) / 1000 for c in checks), 0.5), "engine_mb_by_minute": size, "core_s_by_minute": spent, "written": wrote, "log_mb": round(os.path.getsize(log) / 1e6, 1), "log_rows": dict(kinds.most_common(6)),
          "engine_cpu_s": round((int(own[11]) + int(own[12])) / 100), "engine_children_cpu_s": round((int(own[13]) + int(own[14])) / 100), "all_core_s": round(end.ru_utime + end.ru_stime - used.ru_utime - used.ru_stime)}), flush=True)


os.makedirs(WORK, exist_ok=True)
for i, one in enumerate(RUNGS):
    rung(i, one)
