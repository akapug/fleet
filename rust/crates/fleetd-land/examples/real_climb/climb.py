#!/usr/bin/env python3
"""The climb through the landing process itself: past changes of a repository are handed to a standing `fleet-land run`, as
order files, at a chosen speed. climb.py HOME NAME CHANGES FROM COUNT RATE_AN_HOUR OUT

NAME's settings under HOME name a private copy (a folder as url). An author is played as in main.rs beside this file: they
work on main as it was so many changes ago, and come back once with what really landed when they are refused. A clash that
comes from the order of history and one that comes from the engine are counted apart. Main is judged from its own git log.
"""
import json
import os
import subprocess
import sys
import threading
import time

HOME, NAME, CHANGES, FROM, COUNT, RATE, OUT = sys.argv[1:8]
AT_ONCE = int(sys.argv[8]) if len(sys.argv) > 8 else 1  # so many hand in at the same moment, at the same rate over the hour
# "wait": an author waits until the last change that stood on main when they began is in, which keeps history's order and slows
# the asking. "now": they hand in on main as it is, and come back once, after all before them, if they did need one of those.
BASE = sys.argv[9] if len(sys.argv) > 9 else "wait"
MINUTES = float(sys.argv[10]) if len(sys.argv) > 10 else 0  # so long, answered or not; 0 is until all are answered
FROM, COUNT, RATE = int(FROM), int(COUNT), float(RATE)
LAND = os.path.join(HOME, "_global/land")
KEPT = json.load(open(os.path.join(LAND, NAME + ".json")))
COPY, TRUNK = KEPT["project"]["url"], KEPT["project"]["trunk"]
ORDERS = os.path.join(LAND, NAME + ".orders")
ENV = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_AUTHOR_NAME="past", GIT_AUTHOR_EMAIL="past@example.invalid", GIT_COMMITTER_NAME="past", GIT_COMMITTER_EMAIL="past@example.invalid")
# The one word the secrets check answers as, read from the crate that writes it (rust/crates/fleetd-land/src/kinds.rs), so
# this reader cannot keep a phrase the engine retired. kinds.rs is what a build reads, so it cannot be stale; nothing here
# is written down twice. A file that no longer holds it is a hard stop: a climb classifying by a stale phrase is the fault
# this replaces.
HERE = os.path.dirname(os.path.abspath(__file__))
KINDS = os.path.abspath(os.path.join(HERE, "..", "..", "src", "kinds.rs"))
SECRETS_PHRASE = ""
for _line in open(KINDS, encoding="utf-8"):
    if _line.startswith("pub const SECRETS: &str = "):
        SECRETS_PHRASE = _line.split('"')[1]
if not SECRETS_PHRASE:
    raise SystemExit(f"climb.py: {KINDS} holds no `pub const SECRETS: &str = ...`, so the refusals cannot be read by "
                     "their own words; a climb that guesses mislabels every row")
real = [json.loads(line) for line in open(CHANGES)][FROM:FROM + COUNT]
first = real[0]["n"]
heads, told, came, lock = {}, threading.Condition(), {}, threading.Lock()
stood = []  # each offer: whose, asked at, answered at


def git(*args, ok=(0,)):
    ran = subprocess.run(["git", "--git-dir", COPY, *args], env=ENV, capture_output=True, text=True, errors="replace")
    if ran.returncode not in ok:
        raise RuntimeError(f"git {args[0]}: {ran.stderr.strip()[-300:]}")
    return ran.returncode, ran.stdout.strip()


def head():
    return git("rev-parse", "refs/heads/" + TRUNK)[1]


def write(on, base, tip, title, *how):
    """The change base..tip written on another commit: its commit, "" if nothing is left of it, or the paths that clash."""
    code, out = git("merge-tree", *how, "--write-tree", "--name-only", "--no-messages", "--merge-base=" + base, on, tip, ok=(0, 1))
    tree, *paths = out.splitlines()
    if code:
        return None, paths
    if tree == git("rev-parse", on + "^{tree}")[1]:
        return "", []
    return git("commit-tree", tree, "-p", on, "-m", title)[1], []


def order(n, tip, base):
    name = f"{int(time.time() * 1000)}-{n}"
    path = os.path.join(ORDERS, name)
    ask = {"enter": {"project": NAME, "asked": {"from": COPY, "branch": f"past-{n}", "tip": tip, "base": base, "author": "past", "author_family": "past"}}}
    with open(path + ".new", "w") as f:
        json.dump(ask, f)
    os.rename(path + ".new", path + ".order")
    since = time.time()
    while not os.path.exists(path + ".said"):
        if time.time() - since > 7200:
            return {"done": False, "lines": ["no answer in two hours"]}, 7200.0
        # The wait is on the engine's answer; the step only decides how late it is noticed.
        time.sleep(0.05)
    return json.load(open(path + ".said")), time.time() - since


def play(i, r):
    time.sleep(max(0, zero + i // AT_ONCE * AT_ONCE * 3600 / RATE - time.time()))
    n, end = r["n"], {"offers": 0, "said": [], "bad": r.get("bad")}
    try:
        with told:
            told.wait_for(lambda: BASE == "now" or max(r["on"], first - 1) in heads)
            on = heads.get(max(r["on"], first - 1)) or head()
        tip, clash = write(on, r["base"], r["tip"], r["title"])
        for again in (False, True):
            if again or tip is None:
                again = True
                with told:
                    told.wait_for(lambda: len(heads) > n - first and all(k in heads for k in range(first - 1, n)))
                on = head()
                end["again"] = "what landed"
                tip, clash = write(on, r["landed_on"], r["landed"], r["title"])
                if tip is None:
                    # They settle it by hand, as they really did: where both sides stand in one place, theirs as it landed.
                    end["again"] = "by hand"
                    tip, clash = write(on, r["landed_on"], r["landed"], r["title"], "-X", "theirs")
            if not tip:
                end["end"] = "order" if tip is None else "nothing left"
                end["clash"] = clash[:5]
                break
            end["offers"] += 1
            stood.append([n, time.time(), None])
            mine = stood[-1]
            said, end["wait_s"] = order(n, tip, on)
            mine[2] = time.time()
            end["said"].append(said["lines"])
            if said["done"]:
                end["end"] = "landed"
                break
            words = said["lines"][0] if said["lines"] else ""
            # The refusals are read by their own words, which kinds.rs and words.rs own. A phrase written down here goes
            # stale the moment the engine renames it: "secret scan" said one leg of a check that has several, so another
            # leg's refusal read as "fault" here while the engine named it.
            end["end"] = ("clash" if "it conflicts with" in words
                          else "types" if "the type check is red" in words
                          else "read first" if "silent or permanent" in words
                          else "secrets" if SECRETS_PHRASE in words or "secret scan" in words
                          else "fault")
            if end["end"] == "clash":
                end["real_clash"] = git("merge-tree", "--write-tree", r["landed_on"], r["tip"], ok=(0, 1))[0] == 1
            if again or r.get("bad") or end["end"] in ("read first", "fault"):
                break
    except Exception as e:  # noqa: BLE001 - one author's trouble is a row of the table, not the end of the climb
        end["end"], end["said"] = "driver", end["said"] + [str(e)]
    with lock:
        came[n] = end
        print(time.strftime("%H:%M:%S"), f"#{n}", end["end"], f"{end.get('wait_s', 0):.0f}s", r["title"][:80], "" if end["end"] == "landed" else json.dumps(end)[:900], flush=True)
    with told:
        heads[n] = head()
        told.notify_all()


start = heads[first - 1] = head()
zero = time.time()
threads = [threading.Thread(target=play, args=x, daemon=True) for x in enumerate(real)]
[t.start() for t in threads]
[t.join(max(0, zero + MINUTES * 60 - time.time()) if MINUTES else None) for t in threads]
with lock:  # with a limit some have no answer yet: they stand in the table as such
    ends, stood = dict(came), [list(s) for s in stood]
wall = time.time() - zero
line = git("log", "--first-parent", "--format=%H", f"{start}..{TRUNK}")[1].split()


def in_line():
    """The seconds in which more stood at the door than checks can run, and how many went in then."""
    rooms = KEPT["door"].get("checks_at_once") or 1
    marks = sorted([(a, 1, None) for _, a, _ in stood] + [(b or time.time(), -1, n) for n, _, b in stood], key=lambda m: m[0])
    now = most = took = 0
    since = marks[0][0] if marks else 0
    went = 0
    for at_s, step, n in marks:
        if now > rooms:
            took += at_s - since
            went += n is not None and ends.get(n, {}).get("end") == "landed"
        now, since = now + step, at_s
        most = max(most, now)
    return {"most_at_the_door": most, "line_s": round(took), "landed_in_line": went, "landed_an_hour_in_line": round(went / took * 3600, 1) if took else None}


worst = max((e["wait_s"], n) for n, e in ends.items() if "wait_s" in e) if any("wait_s" in e for e in ends.values()) else None
title = {r["n"]: r["title"] for r in real}
waits = sorted(e["wait_s"] for e in ends.values() if e["end"] == "landed")
at = lambda share: round(waits[min(int(len(waits) * share), len(waits) - 1)], 1) if waits else None
kinds = {}
for e in ends.values():
    kinds[e["end"]] = kinds.get(e["end"], 0) + 1
door = [json.loads(row) for row in open(os.path.join(LAND, NAME + ".jsonl"))]
proofs = [e["event"]["answered"] for e in door if "answered" in e["event"] and e["at_ms"] >= zero * 1000]
checks = sorted((p["ended_ms"] - p["started_ms"]) / 1000 for p in proofs if isinstance(p["check"], dict) and "types" in p["check"])
of = lambda share: round(checks[min(int(len(checks) * share), len(checks) - 1)], 1) if checks else None
taken_out = [e["event"]["taken_out"]["change"] for e in door if "taken_out" in e["event"]]
table = {"asked_an_hour": RATE, "base": BASE, "at_once": AT_ONCE, **in_line(), "longest": [round(worst[0]), worst[1], title[worst[1]]] if worst else None,
         "bad": sum(bool(r.get("bad")) for r in real), "bad_ends": {f"#{n} {e['bad']}": e["end"] for n, e in sorted(ends.items()) if e["bad"]}, "bad_left_in": sum(e["end"] == "landed" for e in ends.values() if e["bad"]),
         "good_refused": [f"#{n} {e['end']}: {title[n]}" for n, e in sorted(ends.items()) if not e["bad"] and e["end"] not in ("landed", "nothing left")],
         "offered": len({n for n, _, _ in stood}), "no_answer_yet": {f"#{n}": round(time.time() - a) for n, a, b in stood if not b}, "last_asked_s": round(max(a for _, a, _ in stood) - zero) if stood else None, "taken_out": taken_out, "wait_worst_s": round(waits[-1], 1) if waits else None, "changes": len(real), "from": first, "wall_s": round(wall), "on_main_by_git": len(line), "landed_an_hour": round(len(line) / wall * 3600, 1),
         "wait_half_s": at(0.5), "wait_p95_s": at(0.95), "ends": kinds, "written_again": sum(e.get("again") == "what landed" for e in ends.values()), "settled_by_hand": sum(e.get("again") == "by hand" for e in ends.values()), "came_back_once": sum(e["offers"] > 1 for e in ends.values()),
         "clashes_real_in_history": sum(bool(e.get("real_clash")) for e in ends.values()), "types_checks": len(checks), "check_half_s": of(0.5), "check_p95_s": of(0.95), "check_core_s_half": sorted(p["core_ms"] / 1000 for p in proofs if isinstance(p["check"], dict) and "types" in p["check"])[len(checks) // 2] if checks else None, "core_s_in_log": sum(p["core_ms"] for p in proofs) // 1000, "core_s_a_landing": round(sum(p["core_ms"] for p in proofs) / 1000 / len(waits)) if waits else None, "main": head()}
print("TABLE", json.dumps(table))
json.dump({"table": table, "ends": ends}, open(OUT, "w"), indent=1)
