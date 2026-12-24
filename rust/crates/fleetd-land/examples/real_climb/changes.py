#!/usr/bin/env python3
"""The real changes of a repository in the order they landed: changes.py GIT_DIR TRUNK COUNT [ENGINE_LOG PLANTED]

One JSON line a change: {"n", "base", "tip", "landed", "landed_on", "files", "on", "title"}. A lane is one change, with the last main it held as
its base ("on": the newest change of this list that its author had, -1 for none). A merge that carried other lanes (a train, a round) is taken apart into them. base..tip is what its author wrote;
landed_on..landed is what really went in, with the author's or the lander's own answer to a conflict.

With the log of the engine that landed them each commit of main is one change, as it stood when its types were checked. Those
that the engine refused for their types in that time stand where they stood ("bad": "real"), and PLANTED more, spread evenly,
get a line that does not compile ("bad": "planted"): real commits, which GIT_DIR keeps only while something names them.
"""
import json
import os
import subprocess
import sys
import tempfile

GIT, TRUNK, COUNT = sys.argv[1], sys.argv[2], int(sys.argv[3])
LOG, PLANTED = (sys.argv[4], int(sys.argv[5])) if len(sys.argv) > 4 else (None, 0)
PLANT_IN = ["chat", "tasks", "console", "store", "hooks"]
WHO = {f"GIT_{a}_{b}": v for a in ("AUTHOR", "COMMITTER") for b, v in (("NAME", "climb"), ("EMAIL", "climb@example.invalid"))}


def git(*args, env=None, **more):
    return subprocess.run(["git", "--git-dir", GIT, *args], check=True, capture_output=True, text=True, errors="replace", env=dict(os.environ, **(env or {})), **more).stdout


parents, title, order = {}, {}, {}
for n, row in enumerate(git("log", "--topo-order", "--reverse", "--format=%H%x09%P%x09%s", TRUNK).splitlines()):
    commit, above, words = row.split("\t", 2)
    parents[commit], title[commit], order[commit] = above.split(), words, n


def reach(start, known):
    """What start holds and known does not."""
    new, open_ = set(), [start]
    while open_:
        c = open_.pop()
        if c in known or c in new:
            continue
        new.add(c)
        open_.extend(parents.get(c, []))
    return new


def changes(line, known):
    """The changes along a first-parent line, oldest first. known grows by all of them."""
    out = []
    for c in line:
        above = parents[c]
        if len(above) == 1:
            if c not in known:
                out.append((above[0], c, above[0], c))
        else:
            for tip in above[1:]:
                out.extend(lane(c, tip, known))
        known.add(c)
    return out


def lane(merge, tip, known):
    new = reach(tip, known)
    if not new:
        return []
    line, c = [], tip
    while c in new:
        line.append(c)
        if not parents[c]:
            break
        c = parents[c][0]
    line.reverse()
    foreign = [c for c in line if any(p in new for p in parents[c][1:])]
    if foreign:
        return changes(line, known)
    base = git("merge-base", parents[merge][0], tip).strip()
    known |= new
    return [(base, tip, parents[merge][0], merge)]


trunk, c = [], git("rev-parse", TRUNK).strip()
while c and len(trunk) < COUNT:
    trunk.append(c)
    c = parents[c][0] if parents[c] else None
trunk.reverse()
bad = {}


def planted(on, n):
    """A change of one line on this commit, which no compiler takes."""
    path = f"rust/crates/fleetd-{PLANT_IN[n % len(PLANT_IN)]}/src/lib.rs"
    with tempfile.TemporaryDirectory() as folder:
        index = {"GIT_INDEX_FILE": os.path.join(folder, "index")}
        git("read-tree", on, env=index)
        text = git("show", f"{on}:{path}") + f'const PLANTED_BY_THE_CLIMB_{n}: u32 = "no number";\n'
        git("update-index", "--cacheinfo", f"100644,{git('hash-object', '-w', '--stdin', input=text).strip()},{path}", env=index)
        return git("commit-tree", git("write-tree", env=index).strip(), "-p", on, "-m", f"planted {n}: {path} does not compile", env=WHO).strip()


def as_landed():
    """Each commit of main as one change, the refused ones after the head they were red on, the planted ones between."""
    asked, red = {}, {}
    for line in open(LOG):
        if '"asked"' not in line and '"refused"' not in line:
            continue
        event = json.loads(line)["event"]
        if "asked" in event:
            asked[event["asked"]["id"]] = event["asked"]
        elif "refused" in event and "red" in event["refused"]["why"]:
            why, name = event["refused"]["why"]["red"], event["refused"]["change"]
            if why["answer"] == "failed" and "types" in why["check"] and name in asked:
                red[asked[name]["tip"]] = (why["place"]["parent"], asked[name]["base"], why["place"]["commit"], name)
    out, every = [], len(trunk) // (PLANTED + 1) if PLANTED else 0
    for i, c in enumerate(trunk):
        above = parents[c]
        out.append((above[0], c, above[0], c) if len(above) == 1 else (git("merge-base", *above[:2]).strip(), above[1], above[0], c))
        for tip, (on, base, merged, name) in red.items():
            if on == c:
                out.append((base, tip, on, merged))
                bad[tip], title[tip] = "real", name
        if every and (i + 1) % every == 0 and len([b for b in bad.values() if b == "planted"]) < PLANTED:
            tip = planted(c, i // every)
            out.append((c, tip, c, tip))
            bad[tip], title[tip] = "planted", f"planted {i // every} in fleetd-{PLANT_IN[i // every % len(PLANT_IN)]}"
    return out


known = reach(c, set()) if c and not LOG else set()
found = as_landed() if LOG else changes(trunk, known)[-COUNT:]
found = [f for f in found if git("diff-tree", "-r", "--name-only", f[0], f[1]).strip()]
place = {}
for n, (_, tip, _, landed) in enumerate(found):
    if tip not in bad:
        place[landed] = place[tip] = n


def held(c, before):
    """The newest change that stands on c's own line."""
    while c is not None and place.get(c, before) >= before:
        c = parents[c][0] if parents.get(c) else None
    return -1 if c is None else place[c]


for n, (base, tip, on, landed) in enumerate(found):
    files = len([p for p in git("diff-tree", "-r", "--name-only", "--no-renames", base, tip).splitlines() if p])
    print(json.dumps({"n": n, "base": base, "tip": tip, "landed_on": on, "landed": landed, "files": files, "on": held(base, n), "title": title[landed if LOG and tip not in bad else tip][:100], "bad": bad.get(tip)}))
