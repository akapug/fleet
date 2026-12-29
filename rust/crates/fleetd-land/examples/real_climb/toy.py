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

With "look_s" each change is looked at too: that long acted, from half to one and a half times as long, and red where the change
adds the word PLANTED. "rules": such a share of the changes touch a file that says what a look asks, so that those that wait owe
a new one; "secret": such a share are planted red. The table then counts the looks, those at once, how many one push took at the
most, and "unlooked": what stands on main and was looked at nowhere as it stands, by the log and Git alone. "types_s": the type
check only waits so long. "places": so many jobs run at once beside the rooms. "related": ten of eleven areas are
built into one part more, as in a project whose parts nearly all meet somewhere; else each area is by itself.

MANY PROJECTS: "projects": N stands N engines side by side, each with a home, a copy, rooms and authors of its own, each asked
at "rate". "rates": [..] gives each its own pace instead; 0 leaves that one out and the others keep their number, so their
changes. With "seed" set, project n asks the same changes in every rung: compare a rung with the rung of one project in the
same job. A TABLE line is one project, an ARM line one rung whole.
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
WHO.update(GIT_CONFIG_COUNT="2", GIT_CONFIG_KEY_0="gc.auto", GIT_CONFIG_VALUE_0="0", GIT_CONFIG_KEY_1="maintenance.auto", GIT_CONFIG_VALUE_1="false")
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
LOOK = r"""
import subprocess, sys, time
parent, commit, look_s = sys.argv[1], sys.argv[2], float(sys.argv[3])
time.sleep(look_s * (0.5 + int(commit[:4], 16) / 65535))
adds = subprocess.run(["git", "diff", parent, commit], check=True, capture_output=True, text=True).stdout
sys.exit(any(row.startswith("+") and "PLANTED" in row for row in adds.splitlines()))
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
    check = f"LAYERS, LAYER_S = {LAYERS}, {r['layer_s']}\n" + LAYERED if "layer_s" in r else f"import time\ntime.sleep({r['types_s']})\n" if "types_s" in r else CHECK
    git(copy, "init", "-q", "--bare", copy)
    quiet(copy)
    lines = max(60, 3 * (count // AREAS_ + 1))  # Git joins two changes only where a line stands between them
    free = [(area, line) for area in range(AREAS_) for line in range(0, lines, 3)]
    dice.shuffle(free)
    text = lambda area: [f"K{area}_{n} = {n % 60}\n" for n in range(lines)]
    held = []
    stream, tips, who = [], [], "toy <toy@example.invalid> 1798000000 +0000"
    blob = lambda path, body: f"M 100644 inline {path}\ndata {len(body)}\n{body}\n"
    files = {f"a{n}/m.py": "".join(text(n)) for n in range(AREAS_)} | {"check.py": check, "tests.py": TESTS, "look.py": LOOK}
    stream.append(f"commit refs/heads/main\nmark :1\ncommitter {who}\ndata 4\nseed\n" + "".join(blob(p, b) for p, b in files.items()))
    for n in range(count):
        kind = ("types" if dice.random() < 1 - by_test else "test") if dice.random() < BAD_ else None
        more = ""
        if "look_s" in r:
            if kind is None and dice.random() < r.get("secret", 0.03):
                kind, more = "secret", blob(f"s/{n}", "PLANTED\n")
            elif dice.random() < r.get("rules", 0.09):
                more = blob(f"rules/{n}", f"{n}\n")
        if kind is None and len(held) > 60 and dice.random() < CLASH_:  # the other one is in by then, so this one is refused
            kind, (area, line) = "clash", held.pop(dice.randrange(len(held) - 60))
        else:
            area, line = free.pop()
            held += [(area, line)] if kind is None else []
        now = text(area)
        now[line] = now[line].rstrip() + f"  # {n}\n" if kind in (None, "clash", "secret") else f"K{area}_{line} = = {n}\n" if kind == "types" else f"K{area}_{line} = {100000 + n}\n"
        stream.append(f"commit refs/tips/{n}\nmark :{n + 2}\ncommitter {who}\ndata {len(str(n))}\n{n}\nfrom :1\n" + blob(f"a{area}/m.py", "".join(now)) + more)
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


class Project:
    """One landing engine with a home, a copy, rooms and authors of its own. It shares with its neighbours what the job has: cores, memory and disk."""

    def __init__(self, number, i, r, rate, neighbours):
        self.i, self.r, self.rate, minutes, follow = i, r, rate, r.get("minutes", 15), r.get("follow")
        rooms = follow["highest"] if follow else r.get("rooms", 8)
        came = r.get("asked_at") or [n * 3600 / rate for n in range(round(rate * minutes / 60))]
        # Neighbours at one pace do not ask in the same instant; project 0 asks at the same seconds with or without them.
        self.came = [at + i * 3600 / rate / neighbours for at in came]
        self.folder = os.path.join(WORK, f"rung{number}", f"p{i}")
        land = os.path.join(self.folder, "home/_global/land")
        os.makedirs(land)
        self.copy, self.changes = made(self.folder, len(came), r.get("seed", 1223 + number) + i, r)
        self.seed = git(self.copy, "rev-parse", "refs/heads/main")
        if r.get("push_ms"):
            hook = os.path.join(self.copy, "hooks/pre-receive")
            open(hook, "w").write(f"#!/bin/sh\nexec sleep {r['push_ms'] / 1000}\n")
            os.chmod(hook, 0o755)
        for name in (os.path.join(land, "toy"), os.path.join(self.folder, "rooms-from")):
            subprocess.run(["git", "init", "-q", name], check=True, env=ENV)
            quiet(os.path.join(name, ".git"))
            open(os.path.join(name, ".git/objects/info/alternates"), "w").write(self.copy + "/objects\n")
        engine = json.load(open(os.path.join(SRC, "rust/crates/fleetd-land/scoreboard.json")))["engine"]
        engine["engine"]["behind"].update(cores=6, round_ms=30000)
        engine["engine"]["out"].update(apart_ms=120000, out_an_hour=5000, tests_at=["tests.py"])
        project = {"name": "toy", "url": self.copy, "trunk": "main", "secrets": [], "types": ["python3", "check.py"], "test": ["sh", "-c", "exit 0"], "tests": ["python3", "tests.py"],
                   "parts": ["sh", "-c", 'd=$(git ls-tree -d --name-only "$1"); echo "$d"' + ("; echo top $(echo \"$d\" | awk NR%11)" if r.get("related") else ""), "parts", "{commit}"], "dangers": {}, "job": [], "door_core_ms": 1000, "chosen_core_ms": 1000}
        if "look_s" in r:
            project.update(secrets=["python3", "look.py", "{parent}", "{commit}", str(r["look_s"])], secrets_files=["rules/**"], joined="behind")
        start = ["bash", "-c", 'cd "$0" && exec "$@"', os.path.join(self.folder, "rooms-from"), os.path.join(SRC, "scripts/land-room"), "{port}", "{word}", str(rooms), "1", "first"]
        self.log, self.orders = os.path.join(land, "toy.jsonl"), os.path.join(land, "toy.orders")
        self.settings = os.path.join(land, "toy.json")
        json.dump({"project": project, "log": self.log, "fab": os.path.join(HERE, "fab_here.py"), "door": {**engine["door"], "checks_at_once": rooms, **r.get("door", {})}, "engine": engine["engine"], "compact_log": r.get("compact_log", False), "list_wall_ms": 60000, "tests_a_job": 400, "tests_jobs": [],
                   "rooms": {"start": start, "dir": os.path.join(self.folder, "said"), "runner": "rooms", "follow": follow, "again_ms": 5000, "free_ms": 600000, "silent_ms": 600000}}, open(self.settings, "w"), indent=1)
        os.makedirs(self.orders)
        self.rooms, self.asked, self.ends, self.line, self.size, self.peak, self.wrote, self.n = rooms, {}, {}, [], [], 0, {}, 0

    def start(self):
        self.said_to = open(os.path.join(self.folder, "engine.txt"), "w")
        self.stands = subprocess.Popen([BINARY, "--home", os.path.join(self.folder, "home"), "run", "toy"], env=dict(ENV, CLIMB_WORK=self.folder, CLIMB_SECOND=str(self.r.get("places", 6)), FAB_CACHE_HOME=self.folder), stdout=self.said_to, stderr=self.said_to)

    def hand_in(self, name, tip):
        path = os.path.join(self.orders, name)
        with open(path + ".new", "w") as f:
            json.dump({"enter": {"project": "toy", "asked": {"from": self.copy, "branch": name, "tip": tip, "base": self.seed, "author": "toy", "author_family": "toy"}}}, f)
        os.rename(path + ".new", path + ".order")
        self.asked[name] = time.time()

    def step(self, now):
        while self.n < len(self.changes) and now >= self.came[self.n]:
            self.hand_in(f"c{self.n}", self.changes[self.n][0])
            self.n += 1
        for entry in os.scandir(self.orders):
            name = entry.name[:-5]
            if entry.name.endswith(".said") and name in self.asked and name not in self.ends:
                self.ends[name] = (time.time(), json.load(open(entry.path)))
                os.remove(entry.path)

    def stop(self):
        own = open(f"/proc/{self.stands.pid}/stat").read().rsplit(")", 1)[1].split() if self.stands.poll() is None else ["0"] * 20
        self.died = self.stands.poll()
        self.stands.terminate()
        self.stands.wait()
        self.said_to.close()
        self.own_cpu_s, self.children_cpu_s = round((int(own[11]) + int(own[12])) / 100), round((int(own[13]) + int(own[14])) / 100)

    def table(self, zero, name):
        os.makedirs(OUT, exist_ok=True)
        with open(self.log, "rb") as whole, gzip.open(os.path.join(OUT, f"{name}.jsonl.gz"), "wb") as kept:
            shutil.copyfileobj(whole, kept)
        shutil.copy(self.said_to.name, os.path.join(OUT, f"{name}-engine.txt"))
        r, asked, ends, minutes = self.r, self.asked, self.ends, self.r.get("minutes", 15)
        kind = {f"c{i}": k for i, (_, k) in enumerate(self.changes)}
        good = {name: e for name, e in ends.items() if e[1]["done"]}
        self.waits = waits = sorted(e[0] - asked[name] for name, e in good.items())
        on = collections.Counter()
        for _, e in good.values():
            for words in e["lines"][1:]:
                part = words.split()
                if part[0] == "waited" and part[2] == "ms":
                    on[part[-1]] += int(part[1])
        rows = [json.loads(row) for row in open(self.log)]
        kinds = collections.Counter(next(iter(row["event"])) for row in rows)
        at = {row["event"]["landed"]["change"]: row["at_ms"] for row in rows if "landed" in row["event"]}
        out = {row["event"]["taken_out"]["change"]: row["at_ms"] for row in rows if "taken_out" in row["event"]}
        checks = [row["event"]["answered"] for row in rows if "answered" in row["event"] and "types" in str(row["event"]["answered"]["check"])[:8]]
        bad = {name for name, k in kind.items() if k in ("types", "test")}
        seen = [c for c in out if c in bad]
        refused = {name: e[1]["lines"][0].split("): ", 1)[-1] for name, e in ends.items() if not e[1]["done"]}
        unplanned = {name: words for name, words in refused.items() if not kind[name]}
        minutes_out = sorted((out[c] - at[c]) / 60000 for c in seen if c in at)
        self.looks = looked_at(self.copy, self.seed, rows) if "look_s" in r else {}
        in_time = sum(e[0] - zero <= minutes * 60 for e in good.values())
        self.landed, self.innocent_out, self.bad_still_in = len(good), len([c for c in out if c not in bad]), sorted(c for c in good if c in bad and c not in out)
        print("TABLE", json.dumps({"rung": name, "project": self.i, "asked_an_hour": self.rate, "minutes": minutes, "push_ms_acted": r.get("push_ms", 0), "asked": self.n, "in": len(good), "in_an_hour_while_asked": round(in_time * 60 / minutes), "half_s": share(waits, 0.5), "p90_s": share(waits, 0.9), "p95_s": share(waits, 0.95), "last_in_s": round(max(e[0] for e in good.values()) - zero) if good else None, "worst_s": share(waits, 1),
              "line_by_minute": self.line, "no_answer": self.n - len(ends), "good_refused": len(unplanned), "why": [f"{name}: {words[:300]}" for name, words in list(unplanned.items())[:5]], "clashes": sum(k == "clash" for k in kind.values()), "clashes_refused": sum(kind[name] == "clash" for name in refused), "clash_words": next((words[:200] for name, words in refused.items() if kind[name] == "clash"), None),
              "bad_by_types": sum(k == "types" for k in kind.values()), "of_those_in": sum(kind[c] == "types" for c in good), "bad_by_test_in": sum(kind[c] == "test" for c in good), "bad_out": len(seen), "out_min_half": share(minutes_out, 0.5), "out_min_worst": share(minutes_out, 1), "bad_still_in": self.bad_still_in[:9], "innocent_out": self.innocent_out, "innocent_names": [c for c in out if c not in bad][:9],
              "waited_s_a_landing": {k: round(v / 1000 / max(1, len(good)), 2) for k, v in on.most_common()}, "types_checks": len(checks), "check_s_half": share(sorted((c["ended_ms"] - c["started_ms"]) / 1000 for c in checks), 0.5), "engine_mb_peak": self.peak, "engine_mb_by_minute": self.size, "written": self.wrote, "log_mb": round(os.path.getsize(self.log) / 1e6, 1), "log_rows": dict(kinds.most_common(6)),
              "engine_cpu_s": self.own_cpu_s, "engine_children_cpu_s": self.children_cpu_s, "engine_died": self.died, "secrets_in": sum(kind[c] == "secret" for c in good), "secrets_refused": sum(kind[c] == "secret" for c in refused), **self.looks}), flush=True)


def looked_at(copy, seed, rows):
    """What the log says of the looks and the pushes, and whether main holds what the log says went in, each looked at as it is."""
    looks = [row["event"]["answered"] for row in rows if "answered" in row["event"] and row["event"]["answered"]["check"] == "secrets"]
    landed = {row["event"]["landed"]["place"]["commit"]: row["event"]["landed"]["change"] for row in rows if "landed" in row["event"]}
    landed.pop(seed, None)
    store = os.path.join(os.path.dirname(copy), "home/_global/land/toy/.git")
    pushes = [row["event"]["beat"]["did"] for row in rows if "beat" in row["event"] and row["event"]["beat"]["did"].startswith("push: ") and "main" not in row["event"]["beat"]["did"]]
    main = git(copy, "rev-list", "--first-parent", f"{seed}..main").split()
    adds = lambda place: git(store, "diff-tree", "-r", place["parent"], place["commit"])
    green = collections.defaultdict(list)
    for look in looks:
        if look["answer"] == "passed":
            green[git(store, "log", "-1", "--format=%P", look["place"]["commit"]).split()[-1]].append(look["place"])
    unlooked = []
    for commit in main:
        parent, tip = git(copy, "log", "-1", "--format=%P", commit).split()
        mine, seen = set(adds({"parent": parent, "commit": commit}).splitlines()), set()
        for place in green[tip]:
            # As good as a look at this one: no file that says what is asked differs between what the two stand on.
            if not git(store, "diff", "--name-only", place["parent"], parent, "--", "rules"):
                seen |= set(adds(place).splitlines())
        if not mine <= seen:
            unlooked.append(landed.get(commit, commit))
    marks = sorted([(look["started_ms"], 1) for look in looks] + [(look["ended_ms"], -1) for look in looks])
    now = most = 0
    for _, step in marks:
        most = max(most, now := now + step)
    return {"looks": len(looks), "looks_at_once": most, "pushes": len(pushes), "most_in_one_push": max((int(p.split("changes ")[1].split(",")[0]) for p in pushes), default=0), "on_main": len(main), "main_is_the_log": sorted(main) == sorted(landed), "unlooked": unlooked}


def share(all_, p):
    return round(all_[min(int(len(all_) * p), len(all_) - 1)], 1) if all_ else None


def quiet(gitdir):
    """No git of this trial tidies up behind its back. (ENV says the same to the gits the engine and its rooms start.)"""
    for key, value in (("gc.auto", "0"), ("maintenance.auto", "false")):
        git(gitdir, "config", key, value)


def waited_for_cpu_s():
    """Seconds in which something in this job stood ready and had no core: the box's answer to "were cores short". None: it does not say."""
    try:
        group = open("/proc/self/cgroup").read().strip().rsplit("::", 1)[-1]
        return int(open(f"/sys/fs/cgroup{group}/cpu.pressure").readline().split("total=")[1]) / 1e6
    except (OSError, ValueError, IndexError):
        return None


ARMS = []


def rung(number, r):
    minutes = r.get("minutes", 15)
    rates = r.get("rates") or [r["rate"]] * r.get("projects", 1)
    projects = [Project(number, i, r, rate, len(rates)) for i, rate in enumerate(rates) if rate]
    for p in projects:
        say(f"RUNG {number} project {p.i}: {p.rate} an hour for {minutes} minutes, {len(p.changes)} changes, {sum(k in ('types', 'test') for _, k in p.changes)} planted bad, {sum(k == 'clash' for _, k in p.changes)} planted clashes, {p.rooms} rooms of 1 core, push acted {r.get('push_ms', 0)} ms")
    ran = json.load(open(projects[0].settings))
    print("SETTINGS", json.dumps({"rung": number, "rates": rates, "door": ran["door"], "engine": ran["engine"], "compact_log": ran["compact_log"], "follow": ran["rooms"]["follow"], "cores_of_job": len(os.sched_getaffinity(0))}), flush=True)
    for p in projects:
        p.start()
    zero, next_look, next_mark = time.time() + 20, 0, 60  # the rooms come up
    after, begun, waited = minutes * 60 + r.get("after_s", 300), core_s() or 0, waited_for_cpu_s()
    marks = 0
    while (now := time.time() - zero) < after + r.get("grace_s", 600) and all(p.stands.poll() is None for p in projects) and (any(len(p.ends) < len(p.changes) for p in projects) or now < after):
        for p in projects:
            p.step(now)
        if now >= next_look:
            for p in projects:
                p.peak = max(p.peak, memory(p.stands.pid) or 0)
            next_look += 5
        if now >= next_mark:
            marks, spent = marks + 1, round((core_s() or 0) - begun)
            for p in projects:
                p.line.append(len(p.asked) - len(p.ends))
                p.size.append(memory(p.stands.pid))
                p.wrote = written(p.stands.pid) or p.wrote  # the last it said, should it end
            say(f"minute {marks}: engines {[p.size[-1] for p in projects]} MB, landed {[sum(e[1]['done'] for e in p.ends.values()) for p in projects]}, answered {[len(p.ends) for p in projects]} of {[len(p.asked) for p in projects]}, {[p.line[-1] for p in projects]} stand, {spent} core-s")
            if spent > r.get("core_s_max", 1e9) and any(len(p.changes) > p.n for p in projects):
                say(f"stopped asking after {now:.0f} s: {spent} core-seconds are spent")
                for p in projects:
                    del p.changes[p.n:]
            next_mark += 60
        time.sleep(0.05)
    wall = time.time() - zero
    for p in projects:
        p.stop()
    used, ready = (core_s() or 0) - begun, waited_for_cpu_s()
    for p in projects:
        name = f"toy{number}" if len(rates) == 1 else f"toy{number}-p{p.i}"
        print("".join(row for row in open(p.said_to.name, errors="replace") if " landed" not in row)[-600:], flush=True)
        p.table(zero, name)
    landed = sum(p.landed for p in projects)
    first = next((p for p in projects if p.i == 0), None)
    others = sorted(w for p in projects if p.i for w in p.waits)
    arm = {"rung": number, "projects": len(projects), "rates": rates, "landed": landed, "asked": sum(p.n for p in projects), "innocent_out": sum(p.innocent_out for p in projects), "bad_still_in": sum(len(p.bad_still_in) for p in projects),
           "first_half_s": first and share(first.waits, 0.5), "first_p95_s": first and share(first.waits, 0.95), "others_half_s": share(others, 0.5), "others_p95_s": share(others, 0.95), "others_worst_s": share(others, 1),
           "core_s": round(used), "core_s_a_landing": round(used / max(1, landed), 2), "cores_busy_mean": round(used / (wall + 20), 1), "waited_for_cpu_s": None if ready is None or waited is None else round(ready - waited), "wall_s": round(wall), "engine_mb_peak": [p.peak for p in projects]}
    ARMS.append(arm)
    print("ARM", json.dumps(arm), flush=True)


os.makedirs(WORK, exist_ok=True)
for i, one in enumerate(RUNGS):
    rung(i, one)
print("ARMS", json.dumps(ARMS), flush=True)
