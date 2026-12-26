#!/usr/bin/env python3
"""A ramp that finds what one box really does: ramp.py BOX [--piece check|tests] [--steps 1,4,8] [--word WHO] [--dry]

The same real work, 1, 2, 4, 6, 8 ... at once, until two steps in a row finish under 5 % more pieces an hour or something
breaks; then the best step once more (the two must agree within 10 %) and a soak there, to see whether heat slows the box.
The table says of each step how long one piece took; the last lines say up to how many at once a piece took as long as
alone, and what bent first. One fab job at background priority holds the whole ramp, on this checkout as it stands.
It books its cores and memory on BOX first and gives them back at every end. Not with "--fixed": fab keeps every job off
the CPUs of a fixed booking, its holder's too (12-25: a job in one ran on the box's other CPUs only).

A piece: a warm room (its own checkout and build folder) moves to the next commit of real main and runs the landing's
type check (--piece check), or the Cargo part of the round (--piece tests). Every step does the same pieces from the same
state. Everything the job writes is in its own scratch and is gone at its end.

Stopping (the script ends itself, and cancels only the job whose number it was given): LIMITS below, any swap growth, the
box's own limits in the boxes file, --minutes on the box, --queue minutes in line. Control-C or TERM here cancels the job.
--dry: the same way on the same box, small: 8 cores, 32 GB, steps 1 and 2, one piece each, no soak, 10 minutes.
--limit NAME=VALUE moves a stopping limit, so that each can be seen to stop: --limit cpu=40.
"""
import argparse
import datetime
import json
import os
import shutil
import re
import signal
import statistics
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
THIS = "rust/crates/fleetd-land/examples/real_climb/ramp.py"
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", "..", ".."))
# The boxes and what their owners allow are not this tree's to name: a JSON file of the machine holds them, one object a
# box: most (threads the job holds, all of them from its start: leave out what must run beside it), gb (its memory), scratch (GB of disk), hours ([from, to], Pacific time), and where
# they apply days (weekdays, Monday 0), word (only on the owner's word), ram (work in RAM), written_gb (most written to disk).
BOXES_FILE = os.environ.get("RAMP_BOXES") or os.path.expanduser("~/.fleet/fleet-main/ramp-boxes.json")
STEPS = "1,2,4,6,8,10,12,16,20,24,32,40,48,64"
# What ends a ramp: heat in C, a minute's disk stall in %, GB of memory and of disk left free, and how long a p0 job of
# this project (fab lists no others) or any other but a background one may stand in line for this box.
LIMITS = {"cpu": 90, "stick": 80, "drive": 70, "stall_pct": 40, "mem_gb": 16, "disk_gb": 40, "p0_s": 60, "wait_s": 120}
ROOM_GB = 4
SLOWER = 1.25  # a piece that takes this many times as long as alone: the box bends
COMMAND = {"check": ("rust", ["cargo", "check", "--offline", "--locked", "--workspace", "--all-targets", "--keep-going", "--message-format", "short"], "1"),
           "tests": (".", ["python3", "scripts/land-tests-cargo", "rust", "--all"], "0")}


def now_pt():
    return datetime.datetime.now(datetime.timezone(datetime.timedelta(hours=-8)))


def say(*words):
    print(f"{now_pt():%H:%M:%S}", *words, flush=True)


def read(path, or_else=""):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return or_else


# ---- on the box ----

THREADS = os.sysconf("SC_NPROCESSORS_ONLN")  # os.cpu_count() is the job's grant there: fab sets PYTHON_CPU_COUNT, which Python 3.13 takes for the box


def meminfo():
    return {row.split(":")[0]: int(row.split()[1]) / 1048576 for row in read("/proc/meminfo").splitlines()}


def pressure(kind, line):
    for row in read("/proc/pressure/" + kind).splitlines():
        if row.startswith(line):
            return int(row.rsplit("total=", 1)[1]) / 1e6
    return 0.0


def disks(device):
    """(bytes written, writes, ms writing) of the disk under the work folder; of every whole disk where that is RAM."""
    names = os.listdir("/sys/block") if os.path.isdir("/sys/block") else []
    link = os.path.realpath(f"/sys/dev/block/{os.major(device)}:{os.minor(device)}")
    mine = [n for n in names if f"/{n}/" in link + "/"]
    rows = [r.split() for r in read("/proc/diskstats").splitlines()]
    picked = [r for r in rows if r[2] in (mine or [n for n in names if n.startswith(("nvme", "sd"))])]
    return (sum(int(r[9]) * 512 for r in picked), sum(int(r[7]) for r in picked), sum(int(r[10]) for r in picked))


def temps():
    """The highest of each kind now, in C; a kind without a sensor is missing."""
    kinds = {"coretemp": "cpu", "k10temp": "cpu", "zenpower": "cpu", "spd5118": "stick", "jc42": "stick", "nvme": "drive", "drivetemp": "drive"}
    out, base = {}, "/sys/class/hwmon"
    for h in os.listdir(base) if os.path.isdir(base) else []:
        kind = kinds.get(read(f"{base}/{h}/name").strip())
        for f in os.listdir(f"{base}/{h}") if kind else []:
            if f.startswith("temp") and f.endswith("_input"):
                value = read(f"{base}/{h}/{f}").strip()
                if value.lstrip("-").isdigit():
                    out[kind] = max(out.get(kind, 0), int(value) / 1000)
    return out


def clock_mhz():
    held = [read(f"/sys/devices/system/cpu/cpu{n}/cpufreq/scaling_cur_freq").strip() for n in range(THREADS)]
    held = [int(v) / 1000 for v in held if v] or [float(r.split(":")[1]) for r in read("/proc/cpuinfo").splitlines() if r.startswith("cpu MHz")]
    return sum(held) / len(held) if held else None


def busy_s():
    f = list(map(int, read("/proc/stat").split("\n", 1)[0].split()[1:9]))
    return (sum(f) - f[3] - f[4]) / os.sysconf("SC_CLK_TCK")


def group():
    path = read("/proc/self/cgroup").strip().rsplit("::", 1)[-1]
    return "/sys/fs/cgroup" + path.rstrip("/")


def group_held_gb():
    """The job's own memory that nothing can give back: its programs' and its files in RAM."""
    rows = dict(r.split() for r in read(group() + "/memory.stat").splitlines())
    return (int(rows.get("anon", 0)) + int(rows.get("shmem", 0))) / 1073741824


def group_written_gb():
    """What the job itself wrote to disk, or None where its group does not count it."""
    held = [w.split("=")[1] for w in read(group() + "/io.stat").split() if w.startswith("wbytes=")]
    return sum(map(int, held)) / 1e9 if held else None


def group_cpu_s():
    for row in read(group() + "/cpu.stat").splitlines():
        if row.startswith("usage_usec"):
            return int(row.split()[1]) / 1e6
    return 0.0


def fab_caps():
    """What this job was really given: the box's threads, those it may run on, and its group's own limits."""
    g = group()
    return {"box": os.uname().nodename, "threads": THREADS, "two_a_core": read("/sys/devices/system/cpu/smt/active").strip() == "1", "may_run_on": len(os.sched_getaffinity(0)), "FAB_CORES": os.environ.get("FAB_CORES"),
            "cpu.max": read(g + "/cpu.max").strip(), "cpu.weight": read(g + "/cpu.weight").strip(), "memory.max": read(g + "/memory.max").strip(),
            "memory.high": read(g + "/memory.high").strip(), "mem_total_gb": round(meminfo().get("MemTotal", 0), 1)}


class Guard(threading.Thread):
    """Looks every 5 s; on a breach it says why and ends every piece."""

    def __init__(self, work, o):
        super().__init__(daemon=True)
        self.work, self.o, self.why, self.children, self.lock = work, o, None, set(), threading.Lock()
        self.device = os.stat(work).st_dev
        self.swap = meminfo().get("SwapTotal", 0) - meminfo().get("SwapFree", 0)
        self.written = disks(self.device)[0]
        self.began = time.time()
        self.rows = []

    def look(self):
        m, t = meminfo(), temps()
        return {"at": time.time(), "used_gb": m["MemTotal"] - m["MemAvailable"], "avail_gb": m["MemAvailable"], "total_gb": m["MemTotal"],
                "swap_gb": m.get("SwapTotal", 0) - m.get("SwapFree", 0), "free_gb": shutil.disk_usage(self.work).free / 1e9, "clock": clock_mhz(),
                "io_full_s": pressure("io", "full"), "core_s": group_cpu_s(), "job_gb": group_held_gb(),
                "written_gb": group_written_gb() if group_written_gb() is not None else (disks(self.device)[0] - self.written) / 1e9, **t}

    def breach(self, r):
        o, most = self.o, self.o["limits"]
        before = [x for x in self.rows if x["at"] <= r["at"] - 60]
        if r["avail_gb"] < most["mem_gb"]:
            return f"memory: {r['avail_gb']:.0f} GB free"
        if o.get("job_gb") and r["job_gb"] > o["job_gb"]:
            return f"memory: the job holds {r['job_gb']:.0f} GB, {o['job_gb']} allowed"
        if r["swap_gb"] > self.swap + 0.5:
            return "memory: the box swaps"
        if r["free_gb"] < most["disk_gb"]:
            return f"disk: {r['free_gb']:.0f} GB free"
        if o.get("written_gb") and r["written_gb"] > o["written_gb"]:
            return f"disk: {r['written_gb']:.1f} GB written, {o['written_gb']} allowed"
        for kind in ("cpu", "stick", "drive"):
            if r.get(kind, 0) >= most[kind]:
                return f"heat: {kind} at {r[kind]:.0f} C"
        if before and (r["io_full_s"] - before[-1]["io_full_s"]) / (r["at"] - before[-1]["at"]) * 100 > most["stall_pct"]:
            return f"disk: stalled over {most['stall_pct']:g} % for a minute"
        if r["at"] - self.began > o["minutes"] * 60:
            return f"time: {o['minutes']} minutes"

    def run(self):
        while not self.why:
            r = self.look()
            self.rows.append(r)
            why = self.breach(r)
            if why:
                self.stop(why)
            time.sleep(5)

    def stop(self, why):
        with self.lock:
            self.why = self.why or why
            for pid in self.children:
                try:
                    os.killpg(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        say("STOP:", why)

    def piece(self, argv, cwd, env, out):
        """One command: (exit code, its core-seconds with all it started)."""
        with self.lock:
            if self.why:
                return None, 0.0
            with open(out, "wb") as f:
                child = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=f, stderr=f, start_new_session=True)
            self.children.add(child.pid)
        _, status, used = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        with self.lock:
            self.children.discard(child.pid)
        return child.returncode, used.ru_utime + used.ru_stime


class Room:
    def __init__(self, work, n, source, piece, jobs, guard):
        self.dir, self.n, self.guard = os.path.join(work, f"room{n}"), n, guard
        self.sub, self.argv, incremental = COMMAND[piece]
        subprocess.run(["git", "init", "-q", self.dir], check=True)
        with open(os.path.join(self.dir, ".git/objects/info/alternates"), "w") as f:
            f.write(source + "\n")
        tmp = os.path.join(work, f"tmp{n}")
        os.makedirs(tmp, exist_ok=True)
        self.env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", CARGO_TARGET_DIR=self.dir + ".target", CARGO_BUILD_BUILD_DIR=self.dir + ".target",
                        CARGO_INCREMENTAL=incremental, CARGO_BUILD_JOBS=str(jobs), TMPDIR=tmp)

    def build(self, commit):
        """(exit code, core-seconds) of the piece's command on that commit."""
        subprocess.run(["git", "-C", self.dir, "checkout", "-q", "-f", "--detach", commit], check=True, env=self.env)
        return self.guard.piece(self.argv, os.path.join(self.dir, self.sub), self.env, self.dir + ".out")

    def tail(self):
        return read(self.dir + ".out")[-600:]


def together(rooms, work):
    """work(room) in every room at the same moment; what each gave."""
    out, failed = [None] * len(rooms), []

    def one(i):
        try:
            out[i] = work(rooms[i])
        except Exception as e:  # noqa: BLE001 - a room's trouble ends the ramp with its words, not silently
            failed.append(f"room {rooms[i].n}: {e}")

    threads = [threading.Thread(target=one, args=(i,)) for i in range(len(rooms))]
    [t.start() for t in threads]
    [t.join() for t in threads]
    if failed:
        raise RuntimeError(failed[0])
    return out


def step(n, rooms, commits, guard, device, repeat=False):
    """n rooms, each through the same commits one after another: the row of the table."""
    base, pieces = commits[0], commits[1:]
    together(rooms, lambda r: r.build(base))  # not counted: every step starts from the same state
    if guard.why:
        return None

    def work(room):
        began, done = time.time(), []
        for commit in pieces:
            since = time.time()
            code, core_s = room.build(commit)
            if guard.why:
                break
            done.append((code, core_s, time.time() - since))
            if code:
                say(f"room {room.n}: red {code} at {commit[:11]}:", room.tail())
        return done, time.time() - began

    start, busy, disk, mine = time.time(), busy_s(), disks(device), group_cpu_s()
    stalled = {k: pressure(k, line) for k, line in (("cpu", "some"), ("memory", "some"), ("io", "full"))}
    got = together(rooms, work)
    wall = time.time() - start
    now = disks(device)
    seen = [r for r in guard.rows if r["at"] >= start] or [guard.look()]
    done = [x for d, _ in got for x in d]
    took = sorted(t for _, _, t in done)
    top = lambda k: round(max((r.get(k) or 0 for r in seen), default=0), 1) or None
    clocks = [r["clock"] for r in seen if r["clock"]]
    row = {"n": n, "again": repeat, "pieces": len(done), "of": n * len(pieces), "piece_mid_s": round(statistics.median(took), 1) if took else None, "piece_worst_s": round(took[-1], 1) if took else None, "wall_s": round(wall),
           "an_hour": round(sum(len(d) / s * 3600 for d, s in got if s and len(d) == len(pieces)), 1),
           "core_s_a_piece": round(sum(c for _, c, _ in done) / len(done)) if done else None,
           "cores_box": round((busy_s() - busy) / wall, 1), "cores_job": round((group_cpu_s() - mine) / wall, 1),
           "job_mem_gb": top("job_gb"), "mem_peak_gb": top("used_gb"), "mem_free_least_gb": round(min(r["avail_gb"] for r in seen), 1),
           "stall_cpu_pct": round((pressure("cpu", "some") - stalled["cpu"]) / wall * 100, 1),
           "stall_mem_pct": round((pressure("memory", "some") - stalled["memory"]) / wall * 100, 1),
           "stall_io_full_pct": round((pressure("io", "full") - stalled["io"]) / wall * 100, 1),
           "write_mb_s": round((now[0] - disk[0]) / 1e6 / wall, 1), "write_wait_ms": round((now[2] - disk[2]) / max(1, now[1] - disk[1]), 2),
           "cpu_c": top("cpu"), "stick_c": top("stick"), "drive_c": top("drive"), "mhz": round(sum(clocks) / len(clocks)) if clocks else None,
           "red": sum(c > 0 for c, _, _ in done), "killed": sum(c < 0 for c, _, _ in done)}
    print("ROW", json.dumps(row), flush=True)
    return row


def first_to_go(row, alone, caps):
    """What a step ran out of, by its own sensors."""
    quota, period = (caps["cpu.max"].split() + ["max", "1"])[:2]
    cap = min(caps["may_run_on"], int(quota) / int(period) if quota != "max" else caps["threads"])
    if row["stall_io_full_pct"] > 20:
        return f"the disk ({row['stall_io_full_pct']} % of the time everybody waited for it)"
    if row["stall_mem_pct"] > 10:
        high = caps["memory.high"]
        return f"fab's memory.high of {int(high) / 1073741824:.0f} GB, of the box's {caps['mem_total_gb']:.0f}" if high.isdigit() and int(high) / 1073741824 < caps["mem_total_gb"] else "memory"
    if row["cores_box"] >= 0.9 * cap:
        return "the cores" if cap >= 0.95 * caps["threads"] else f"fab's cap of {cap:.0f} threads, of the box's {caps['threads']}"
    if row["mhz"] and alone["mhz"] and row["mhz"] < 0.85 * alone["mhz"]:
        return f"the clock, from {alone['mhz']} to {row['mhz']} MHz (heat or power; CPU {row['cpu_c']} C)"
    if caps["two_a_core"] and row["cores_box"] > 0.5 * caps["threads"]:
        return f"whole cores: {row['cores_box']} of {caps['threads']} threads busy, and past half of them two share a core"
    return f"UNKNOWN: {row['cores_box']} of {cap:.0f} threads busy, no memory or disk stall"


def verdict(rows, caps):
    """Up to how many at once a piece took as long as alone, and what bent first."""
    steps = sorted((r for r in rows if not r["again"] and r["piece_mid_s"]), key=lambda r: r["n"])
    if not steps:
        return "no step ended: nothing measured"
    alone = steps[0]
    bent = next((r for r in steps if r["piece_mid_s"] > SLOWER * alone["piece_mid_s"]), None)
    held = [r for r in steps if not bent or r["n"] < bent["n"]][-1]
    said = f"{held['n']} at once: {held['piece_mid_s']} s a piece, {alone['piece_mid_s']} s with {alone['n']}"
    if not bent:
        return f"NOT BENT up to {said}; busiest: {first_to_go(held, alone, caps)}"
    return f"HOLDS {said}. BENDS at {bent['n']}: {bent['piece_mid_s']} s. First to go: {first_to_go(bent, alone, caps)}"


def inside(o):
    source = subprocess.run(["git", "rev-parse", "--path-format=absolute", "--git-path", "objects"], check=True, stdout=subprocess.PIPE, text=True).stdout.strip()
    # Landings that changed Rust code, oldest first: the first is where a room stands, each later one is a piece's
    # work. From main itself: this lane's own merge of main is a day of changes in one.
    commits = subprocess.run(["git", "log", "--first-parent", "-n", str(o["pieces"] + 1), "--format=%H", o["main"], "--", ":(top,glob)rust/crates/*/src/**/*.rs"],
                             check=True, stdout=subprocess.PIPE, text=True).stdout.split()[::-1]
    if len(commits) < o["pieces"] + 1:
        raise SystemExit(f"the job's checkout holds only {len(commits)} landings that changed Rust code")
    work = os.path.join("/dev/shm" if o.get("ram") else os.environ.get("FAB_JOB_SCRATCH") or os.environ["TMPDIR"], f"ramp-{os.getpid()}")
    os.makedirs(work)
    signal.signal(signal.SIGTERM, lambda *_: guard.stop("told to stop"))
    guard = Guard(work, o)
    caps, rows, why = fab_caps(), [], None
    print("INFO", json.dumps({"caps": caps, "commits": [c[:11] for c in commits], "temps_seen": sorted(temps())}), flush=True)
    guard.start()
    try:
        # Every room is built from nothing at the same time. A copy of a warm one is no shortcut: Cargo knows vendored
        # crates, and rustc its incremental state, by the folder's whole path, and builds nearly all of it anew.
        n = min(max(o["steps"]), int((shutil.disk_usage(work).free / 1e9 - o["limits"]["disk_gb"]) / ROOM_GB))
        rooms = [Room(work, i, source, o["piece"], o["jobs"], guard) for i in range(max(1, n))]
        for room, (code, _) in zip(rooms, together(rooms, lambda r: r.build(commits[0]))):
            if code and not guard.why:
                raise RuntimeError(f"warming room {room.n} ended {code}: {room.tail()}")
        say(f"{len(rooms)} rooms warm after {time.time() - guard.began:.0f} s")
        best, flat = None, 0
        for n in o["steps"]:
            last = rows[-1] if rows else None
            left = (o["minutes"] - o["soak"]) * 60 - (time.time() - guard.began)
            if guard.why or n > len(rooms) or (last and last["wall_s"] * 2 > left):
                why = guard.why or (f"disk: room for {len(rooms)} build folders only" if n > len(rooms) else f"time: a step of {n} would not fit into the {left:.0f} s left")
                break
            row = step(n, rooms[:n], commits, guard, guard.device)
            if not row:
                break
            rows.append(row)
            if row["killed"] or row["pieces"] < row["of"] or (row["red"] and o["piece"] == "check"):
                why = f"broke at {n}: {row['red']} red, {row['killed']} killed, {row['pieces']} of {row['of']} done"
                break
            flat = flat + 1 if best and row["an_hour"] < best["an_hour"] * 1.05 else 0
            if flat == 2:
                why = f"no gain: {n} at once and the step before finish under 5 % more an hour than {best['n']}"
                break
            if not best or row["an_hour"] > best["an_hour"]:
                best = row
        why = guard.why or why
        if best and not guard.why:
            again = step(best["n"], rooms[:best["n"]], commits, guard, guard.device, repeat=True)
            if again and again["pieces"] == again["of"]:
                rows.append(again)
                apart = abs(again["an_hour"] - best["an_hour"]) / best["an_hour"] * 100
                say(f"GUARD: step {best['n']} run twice gave {best['an_hour']} and {again['an_hour']} an hour, {apart:.1f} % apart: {'agree' if apart <= 10 else 'DO NOT AGREE'} (10 % allowed)")
        if best and o["soak"] and not guard.why:
            until = time.time() + o["soak"] * 60
            start = time.time()
            together(rooms[:best["n"]], lambda r: [r.build(c) for _ in range(99) if time.time() < until and not guard.why for c in commits])
            seen = [r for r in guard.rows if r["at"] >= start]
            for name, part in (("first", [r for r in seen if r["at"] < start + 60]), ("last", [r for r in seen if r["at"] >= until - 60])):
                print("SOAK", name, json.dumps({k: round(sum(r.get(k) or 0 for r in part) / len(part)) for k in ("clock", "cpu")} if part else None), flush=True)
        why = guard.why or why
        out = {"box": caps["box"], "piece": o["piece"], "best": best, "why": why or "every step asked for is done", "verdict": verdict(rows, caps), "written_gb": round((disks(guard.device)[0] - guard.written) / 1e9, 1),
               "core_s": round(group_cpu_s()), "oom_kills": read(group() + "/memory.events").split("oom_kill ")[-1].split("\n")[0], "caps": caps, "rows": rows}
        print("END", json.dumps(out), flush=True)
    finally:
        guard.why = guard.why or "done"
        shutil.rmtree(work, ignore_errors=True)


# ---- on this machine ----

def may_run(box, b, a):
    if a.word or (a.dry and not b.get("word")):
        return
    t = now_pt()
    if b.get("word"):
        raise SystemExit(f"{box} runs only on its owner's word: pass --word 'who said so'")
    if not b["hours"][0] <= t.hour + t.minute / 60 < b["hours"][1] or t.weekday() not in b.get("days", range(7)):
        raise SystemExit(f"{box} is for this only from {b['hours'][0]} to {b['hours'][1]} o'clock PT; it is {t:%a %H:%M} (--word 'who said so' for another time)")


def fab(*words, **more):
    argv = ["fab", *map(str, words)]
    try:
        return subprocess.run(argv, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=more.get("timeout", 120))
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(argv, 255, "", "no answer in time")


ASKED = time.time()


def someone_waits(jobs, job, box, limits):
    """A job of another that this box could take and that stands in line longer than it may, counted from this ramp's start."""
    for j in jobs:
        since = j.get("line_since_ms") or j.get("queued_ms")
        if j["job_id"] == job or j.get("terminal") or j.get("state") == "RUNNING" or not since or j.get("pin_host") not in (None, "", box):
            continue
        reason = str(j.get("reason") or "")
        if box in (j.get("exclude_hosts") or []) or (reason.startswith("finish_hold: holding for ") and not reason.startswith(f"finish_hold: holding for {box}:")):
            continue  # not for this box, or it could run elsewhere now and waits for a faster one by its own reckoning
        waited, p = time.time() - max(since / 1000, ASKED), j.get("priority")
        if (p == "p0" and waited > limits["p0_s"]) or (p != "background" and waited > limits["wait_s"]):
            return f"{j['job_id']} ({p}) waits {waited:.0f} s for a place: {reason[:80]}"


def live():
    try:
        return json.loads(fab("job", "list", "--running").stdout)
    except ValueError:
        return []


def over(job):
    return fab("job", "state", job).stdout.strip() in ("SUCCEEDED", "FAILED", "CANCELLED")


class Told(SystemExit):
    pass


def book(box, b, hours):
    """The box's cores and memory for this ramp's one job: the booking's id. Only the key that holds it may draw from it."""
    key = json.loads(fab("whoami").stdout)["principal"]
    said = fab("book", box, "--hours", hours, "--cores", b["most"], "--mem-gb", b["gb"], "--holder", key, "--purpose", "how many landing checks this box carries at once (ramp.py)", "--started")
    found = re.search(r"\(book=([\w-]+)\)", said.stdout)
    if not found:
        raise SystemExit(f"no booking of {box}: {(said.stdout + said.stderr)[-800:]}")
    say(f"booking {found[1]}: {b['most']} threads and {b['gb']} GB of {box}, {hours} h at most")
    return found[1]


def drive(a):
    with open(BOXES_FILE) as f:
        boxes = json.load(f)
    if a.box not in boxes:
        raise SystemExit(f"{BOXES_FILE} has no box {a.box}; it has {', '.join(sorted(boxes))}")
    b = {**boxes[a.box], **({"most": 8, "gb": 32, "scratch": 40} if a.dry else {}), **{k: v for k, v in (("most", a.most), ("gb", a.gb), ("scratch", a.scratch)) if v}}
    may_run(a.box, b, a)
    if a.needs and not os.path.exists(a.needs):
        raise SystemExit(f"{a.box} is not free: {a.needs} is not there")
    limits = {**LIMITS, **({"disk_gb": 10} if b.get("ram") else {})}
    for name, value in (w.split("=", 1) for w in a.limit):
        if name not in limits:
            raise SystemExit(f"no limit {name}; there are {', '.join(limits)}")
        limits[name] = float(value)
    revs = lambda *words: subprocess.run(["git", "rev-list", *words], cwd=ROOT, env=dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null"), check=True, stdout=subprocess.PIPE, text=True).stdout.split()
    ours = set(revs("HEAD", "-n", "20000"))
    main = next(c for c in revs("--first-parent", "-n", "20000", "main") if c in ours)  # not the merge base: once this lane has landed, that is its own tip
    o = {"piece": a.piece, "main": main, "jobs": 4 if a.dry else 8, "pieces": a.pieces or (1 if a.dry or a.piece == "tests" else 3), "job_gb": b["gb"], "written_gb": b.get("written_gb"), "ram": bool(b.get("ram")),
         "steps": [int(n) for n in (a.steps or ("1,2" if a.dry else STEPS)).split(",")], "soak": (0 if a.dry else 10) if a.soak is None else a.soak, "minutes": a.minutes or (10 if a.dry else 30), "limits": limits}
    held = [j["job_id"] for j in live() if j.get("priority") == "p0" and j.get("pin_host") == a.box]
    if held:
        say(f"NOTE: {len(held)} p0 job(s) held to {a.box} run beside this and count in its step's busy threads: {', '.join(held)}")
    job, booking = None, None

    def cancel(why):
        say("STOP:", why, "| cancelling", job)
        fab("job", "cancel", job, "--reason", "ramp: " + why[:150])

    def told(*_):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        raise Told("told to stop")

    signal.signal(signal.SIGTERM, told)
    signal.signal(signal.SIGINT, told)
    try:
        booking = book(a.box, b, -(-(a.queue + o["minutes"] + 10) // 60))
        sent = fab("test", "--booking", booking, "--priority", "background", "--detach", "--json", "--no-supersede", "--host", a.box, "--strict", "this job measures that box", "--serves", f"session=ramp-{a.box}",
                   "--cores", b["most"], "--exact", "a range gives its idle cores to others while few rooms run", "--memory-gb", b["gb"], "--scratch-gb", b["scratch"], "--wall-min", o["minutes"] + 5, "--", "python3", THIS, "--inside", json.dumps(o), timeout=600)
        try:
            job = json.JSONDecoder().raw_decode(sent.stdout[sent.stdout.index("{"):])[0]["job"]
        except (ValueError, KeyError):
            raise SystemExit(f"fab took no job: {sent.stdout[-800:]} {sent.stderr[-800:]}")
        say(f"job {job} on {a.box}, {now_pt():%H:%M} PT, word: {a.word or 'its hours in the boxes file'}")
        began, runs = time.time(), False
        while not over(job):
            if fab("job", "wait", job, "--timeout", 20, timeout=300).returncode != 124:
                time.sleep(5)
            jobs = live()
            if not runs and any(j["job_id"] == job and j.get("state") == "RUNNING" for j in jobs):
                runs = True
                say(f"it runs, {time.time() - began:.0f} s after the ask")
            why = someone_waits(jobs, job, a.box, limits)
            if a.needs and not os.path.exists(a.needs):
                why = f"{a.needs} is gone: {a.box} is not free any more"
            if not runs and time.time() - began > a.queue * 60:
                why = f"{a.queue} minutes in line and not running"
            if time.time() - began > (a.queue + o["minutes"] + 5) * 60:
                why = "it is past its time and has not ended itself"
            if why:
                cancel(why)
                break
        return report(job)
    except Told:
        if job:
            cancel("told to stop")
            report(job)
        return 1
    finally:
        for _ in range(5 if booking else 0):
            fab("book", a.box, "end", "--id", booking)
            listed = fab("book", "list")
            left = [booking] * (listed.returncode != 0 or booking in listed.stdout) + [job] * (job is not None and not over(job))
            if not left:
                break
            time.sleep(20)
        if booking:
            say("left behind: " + (", ".join(left) or "no booking and no job"))


def report(job):
    """The table and what ended the ramp, from the job's own log."""
    fab("job", "wait", job, "--timeout", 90, timeout=300)
    log = fab("job", "log", job).stdout
    lines = log.splitlines()
    print("\n".join(l for l in lines if l.startswith(("INFO ", "SOAK ")) or re.match(r"\d\d:\d\d:\d\d ", l)))
    rows, caps = [json.loads(l[4:]) for l in lines if l.startswith("ROW ")], [json.loads(l[5:])["caps"] for l in lines if l.startswith("INFO ")]
    end = [json.loads(l[4:]) for l in lines if l.startswith("END ")]
    table(rows)
    say("VERDICT:", verdict(rows, caps[0]) if caps else "it never began")
    say("ENDED BY:", end[0]["why"] if end else "the job was ended before its own last line: fab job log " + job)
    if not end and not rows:
        print(log[-1500:])
    return 0 if end else 1


def table(rows):
    if rows:
        none = lambda k: "no sensor" if k.endswith("_c") else "no reading"
        print("| " + " | ".join(rows[0]) + " |\n|" + " --- |" * len(rows[0]))
        for r in rows:
            print("| " + " | ".join(none(k) if r.get(k) is None else str(r[k]) for k in rows[0]) + " |")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("box", nargs="?", help="a box of " + BOXES_FILE)
    p.add_argument("--piece", choices=sorted(COMMAND), default="check")
    p.add_argument("--steps", help="how many at once, one step each, such as 1,16,32 (else " + STEPS + ")")
    p.add_argument("--pieces", type=int, help="landings each room goes through in a step (else 3)")
    p.add_argument("--word", help="who said this box may run now")
    p.add_argument("--needs", metavar="FILE", help="runs only while FILE is there: whoever takes it away stops the ramp")
    p.add_argument("--minutes", type=int, help="on the box, warming and soak included (else 30)")
    p.add_argument("--soak", type=int, help="minutes at the best step, for the heat (else 10)")
    p.add_argument("--queue", type=int, default=15, help="minutes it may wait for the box (else 15)")
    p.add_argument("--most", type=int, help="threads to book, for the boxes file's")
    p.add_argument("--gb", type=int, help="memory to book, for the boxes file's")
    p.add_argument("--scratch", type=int, help="GB of disk, for the boxes file's")
    p.add_argument("--limit", action="append", default=[], metavar="NAME=VALUE", help="another value for one of " + ", ".join(f"{k}={v}" for k, v in LIMITS.items()))
    p.add_argument("--dry", action="store_true", help="the same, small: 8 cores, 32 GB, steps 1 and 2, no soak, 10 minutes")
    p.add_argument("--inside", help=argparse.SUPPRESS)
    a = p.parse_args()
    if a.inside:
        return inside(json.loads(a.inside))
    if not a.box:
        p.error("which box?")
    return drive(a)


if __name__ == "__main__":
    sys.exit(main())
