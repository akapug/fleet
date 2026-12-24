#!/usr/bin/env python3
"""The job client's part for a climb that runs inside one job: the same words, but the command runs here, in one of a
few places of its own (CLIMB_SECOND, 3). It calls itself the box "second": the engine believes a red only when two boxes say so, and there is one.

fab_here.py test --repo STORE --ref COMMIT --tree TREE [words] -- COMMAND...   |   fab_here.py job log ID
"""
import fcntl
import json
import os
import resource
import signal
import subprocess
import sys
import time
from contextlib import contextmanager

WORK = os.environ["CLIMB_WORK"]
LOGS = os.path.join(WORK, "jobs")


PLACES = int(os.environ.get("CLIMB_SECOND", "3"))


def box(n):
    """What a place calls itself. A change goes out only for reds on two boxes, so where that is tried the places are ACTED boxes."""
    return f"second{n}" if n and os.environ.get("CLIMB_BOXES") else "second"


@contextmanager
def place():
    """A place nobody uses. Real reds do not wait for one another: with one place eight of them stood there for half an hour."""
    while True:
        for n in range(PLACES):
            if box(n) in os.environ.get("FAB_EXCLUDE_HOSTS", "").replace(",", " ").split():
                continue
            room = os.path.join(WORK, f"tests{n}")
            with open(room + ".lock", "w") as lock:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except OSError:
                    continue
                yield room, box(n)
                return
        time.sleep(0.5)


def main():
    os.makedirs(LOGS, exist_ok=True)
    if sys.argv[1:3] == ["job", "log"]:
        sys.stdout.write(open(os.path.join(LOGS, sys.argv[3]), errors="replace").read())
        return 0
    words, command = sys.argv[1:sys.argv.index("--")], sys.argv[sys.argv.index("--") + 1:]
    said = lambda name: words[words.index(name) + 1]
    commit, tree, wall_s = said("--ref"), said("--tree"), int(said("--wall-min")) * 60
    began, job = int(time.time() * 1000), f"here_{time.time_ns()}"
    with place() as (room, node):
        git = lambda *a: subprocess.run(["git", "-C", room, *a], check=True, stdout=subprocess.PIPE).stdout.decode().strip()
        if not os.path.exists(os.path.join(room, ".git")):
            subprocess.run(["git", "init", "-q", room], check=True)
        with open(os.path.join(room, ".git/objects/info/alternates"), "w") as f:
            f.write(os.path.realpath(os.path.join(said("--repo"), ".git/objects")) + "\n")
        git("checkout", "-q", "-f", "--detach", commit)
        git("clean", "-q", "-f", "-d")
        if git("rev-parse", "HEAD^{tree}") != tree:
            raise SystemExit(f"{commit} is not the tree {tree}")
        env = dict(os.environ, CARGO_TARGET_DIR=room + ".target", CARGO_BUILD_BUILD_DIR=room + ".target", CARGO_BUILD_JOBS=os.environ.get("CARGO_BUILD_JOBS") or "8")
        if "--input" in words:  # the names of the tests go as a file
            sent = os.path.abspath(said("--input"))
            env["FAB_INPUT_DIR"] = sent if os.path.isdir(sent) else os.path.dirname(sent)
        with open(os.path.join(LOGS, job), "wb") as out:
            child = subprocess.Popen(command, cwd=room, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=out, start_new_session=True)
            try:
                code = child.wait(wall_s)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                code = child.wait() and 137
    used = resource.getrusage(resource.RUSAGE_CHILDREN)
    print(json.dumps({"job_id": job, "idempotency_key": said("--key") if "--key" in words else "", "node": node, "tree": tree, "terminal": True, "exit_code": code, "failure_class": "" if code == 0 else "test", "state": "SUCCEEDED" if code == 0 else "FAILED",
                      "created_ms": began, "finished_ms": int(time.time() * 1000), "cpu_s": used.ru_utime + used.ru_stime}))
    return code


if __name__ == "__main__":
    sys.exit(main())
