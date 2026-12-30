#!/usr/bin/env python3
# gate-suite: 120 ^(rust/crates/fleetd-land/(examples/real_climb/|scoreboard\.json$|src/kinds\.rs$)|scripts/land-room$)
"""End-to-end live-parity tests for real_climb/fab_here.py and real_climb/one_job.py.

Verifies the four live-parity invariants against the live landing door:
1. fab_here.py sets CARGO_BUILD_BUILD_DIR=room+".target" alongside CARGO_TARGET_DIR and defaults CARGO_BUILD_JOBS="8".
2. one_job.py keeps the compile cache in RAM under WORK (SCCACHE_DIR + fresh SCCACHE_SERVER_UDS) so nothing writes to NVMe.
3. one_job.py defaults project["types"] to the live single-pass workspace cargo check (no ships.args, no double check),
   while honoring an explicit per-rung "types" override without leaking it to later rungs.
4. one_job.py defaults rooms to 8 cores each regardless of rung room count (never shrinking cores across rooms), while
   honoring explicit per-rung "cores" overrides and forwarding the rung's core count to fab_here.py and fleet-land.
"""
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", "..", "..", ".."))
FAB_HERE = os.path.join(HERE, "fab_here.py")
ONE_JOB = os.path.join(HERE, "one_job.py")

EXPECTED_LIVE_TYPES = [
    "sh",
    "-c",
    "cd rust && export CARGO_INCREMENTAL=1 && exec cargo check --offline --locked --workspace --all-targets --keep-going --message-format short",
]

FAKE_CARGO = """#!/usr/bin/env python3
import json, os, sys

log = os.environ["TEST_CARGO_LOG"]
entry = {
    "cwd": os.getcwd(),
    "argv": sys.argv[1:],
    "env": {
        k: os.environ.get(k)
        for k in (
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_BUILD_JOBS",
            "CARGO_INCREMENTAL",
            "FAB_CACHE_HOME",
            "SCCACHE_DIR",
            "SCCACHE_SERVER_UDS",
        )
    },
}
with open(log, "a", encoding="utf-8") as f:
    f.write(json.dumps(entry) + "\\n")
"""

FAKE_ENGINE = """#!/usr/bin/env python3
import json, os, signal, sys, time

home = sys.argv[sys.argv.index("--home") + 1]
name = sys.argv[sys.argv.index("run") + 1]
land = os.path.join(home, "_global/land")
orders = os.path.join(land, f"{name}.orders")
os.makedirs(orders, exist_ok=True)
open(os.path.join(land, f"{name}.jsonl"), "a", encoding="utf-8").close()

env_log = os.environ["TEST_ENGINE_ENV_LOG"]
with open(env_log, "a", encoding="utf-8") as f:
    f.write(json.dumps({
        "home": os.path.basename(home),
        "env": {
            k: os.environ.get(k)
            for k in ("CARGO_BUILD_JOBS", "FAB_CACHE_HOME", "SCCACHE_DIR", "SCCACHE_SERVER_UDS")
        },
    }) + "\\n")

stop = False
def _stop(_sig, _frame):
    global stop
    stop = True
signal.signal(signal.SIGTERM, _stop)

seen = set()
while not stop:
    for entry in os.scandir(orders):
        if entry.name.endswith(".order") and entry.name not in seen:
            seen.add(entry.name)
            said = os.path.join(orders, entry.name[:-6] + ".said")
            with open(said + ".new", "w", encoding="utf-8") as f:
                json.dump({"done": True, "lines": ["landed"]}, f)
            os.rename(said + ".new", said)
    time.sleep(0.05)
"""


def _git(repo, *args):
    return subprocess.run(
        ["git", "-C", repo, *args],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=dict(
            os.environ,
            GIT_CONFIG_GLOBAL="/dev/null",
            GIT_AUTHOR_NAME="test",
            GIT_AUTHOR_EMAIL="test@example.invalid",
            GIT_COMMITTER_NAME="test",
            GIT_COMMITTER_EMAIL="test@example.invalid",
        ),
    ).stdout.strip()


def _write_exe(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class RealClimbLiveParityTest(unittest.TestCase):
    def test_fab_here_sets_cargo_build_build_dir_and_defaults_eight_jobs(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = os.path.join(tmp, "repo")
            work = os.path.join(tmp, "work")
            os.makedirs(repo)
            _git(repo, "init", "-q", "-b", "main")
            with open(os.path.join(repo, "README"), "w", encoding="utf-8") as f:
                f.write("hello\n")
            _git(repo, "add", "README")
            _git(repo, "commit", "-q", "-m", "init")
            commit = _git(repo, "rev-parse", "HEAD")
            tree = _git(repo, "rev-parse", "HEAD^{tree}")

            probe = (
                "import json, os; print(json.dumps({k: os.environ.get(k) for k in "
                "('CARGO_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_BUILD_JOBS')}))"
            )

            def run_probe(run_env):
                ran = subprocess.run(
                    [
                        sys.executable,
                        FAB_HERE,
                        "test",
                        "--repo",
                        repo,
                        "--ref",
                        commit,
                        "--tree",
                        tree,
                        "--wall-min",
                        "1",
                        "--",
                        sys.executable,
                        "-c",
                        probe,
                    ],
                    check=True,
                    capture_output=True,
                    text=True,
                    env=run_env,
                )
                meta = json.loads(ran.stdout)
                log = subprocess.run(
                    [sys.executable, FAB_HERE, "job", "log", meta["job_id"]],
                    check=True,
                    capture_output=True,
                    text=True,
                    env=run_env,
                ).stdout.strip()
                return json.loads(log)

            base_env = {k: v for k, v in os.environ.items() if k != "CARGO_BUILD_JOBS"}
            base_env["CLIMB_WORK"] = work
            base_env["CARGO_BUILD_BUILD_DIR"] = "/nvme/stale/other-trees"

            seen = run_probe(base_env)
            want_target = os.path.join(work, "tests0.target")
            self.assertEqual(seen["CARGO_TARGET_DIR"], want_target)
            self.assertEqual(
                seen["CARGO_BUILD_BUILD_DIR"],
                want_target,
                "fab_here.py must set CARGO_BUILD_BUILD_DIR=room+'.target' so SANDBOX_SH never redirects to NVMe",
            )
            self.assertEqual(seen["CARGO_BUILD_JOBS"], "8")

            # Explicit CARGO_BUILD_JOBS in caller env is honored.
            seen2 = run_probe(dict(base_env, CARGO_BUILD_JOBS="4"))
            self.assertEqual(seen2["CARGO_BUILD_JOBS"], "4")

    def test_one_job_ram_sccache_live_single_types_and_eight_cores(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = os.path.join(tmp, "repo")
            scratch = os.path.join(tmp, "scratch")
            durable = os.path.join(tmp, "durable")
            ram_tmp = os.path.join(tmp, "ramtmp")
            fake_bin = os.path.join(tmp, "bin")
            for d in (repo, scratch, durable, ram_tmp, fake_bin):
                os.makedirs(d)

            cargo_log = os.path.join(tmp, "cargo.jsonl")
            engine_env_log = os.path.join(tmp, "engine_env.jsonl")
            _write_exe(os.path.join(fake_bin, "cargo"), FAKE_CARGO)
            fake_engine = os.path.join(fake_bin, "fleet-land")
            _write_exe(fake_engine, FAKE_ENGINE)

            # Copy real repo config files one_job.py reads from SRC.
            for rel in (
                "rust/crates/fleetd-land/examples/real_climb/project.json",
                "rust/crates/fleetd-land/scoreboard.json",
                "scripts/land-room",
            ):
                dst = os.path.join(repo, rel)
                os.makedirs(os.path.dirname(dst), exist_ok=True)
                shutil.copy2(os.path.join(ROOT, rel), dst)
            _write_exe(os.path.join(repo, "scripts/land-secrets-check"), "#!/bin/sh\nexit 0\n")

            _git(repo, "init", "-q", "-b", "main")
            os.makedirs(os.path.join(repo, "rust"), exist_ok=True)
            with open(os.path.join(repo, ".gitattributes"), "w", encoding="utf-8") as f:
                f.write("")
            with open(os.path.join(repo, "rust/Cargo.toml"), "w", encoding="utf-8") as f:
                f.write("[workspace]\n")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "root")

            with open(os.path.join(repo, "rust/src.txt"), "w", encoding="utf-8") as f:
                f.write("v1\n")
            _git(repo, "add", "rust/src.txt")
            _git(repo, "commit", "-q", "-m", "start")
            c_start = _git(repo, "rev-parse", "HEAD")

            with open(os.path.join(repo, "rust/src.txt"), "w", encoding="utf-8") as f:
                f.write("v2\n")
            _git(repo, "add", "rust/src.txt")
            _git(repo, "commit", "-q", "-m", "change0")
            c_change = _git(repo, "rev-parse", "HEAD")

            changes_path = os.path.join(tmp, "changes.jsonl")
            with open(changes_path, "w", encoding="utf-8") as f:
                f.write(
                    json.dumps(
                        {
                            "n": 0,
                            "base": c_start,
                            "tip": c_change,
                            "landed_on": c_start,
                            "landed": c_change,
                            "files": 1,
                            "on": -1,
                            "title": "change0",
                            "bad": None,
                        }
                    )
                    + "\n"
                )

            custom_types = ["sh", "-c", "cd rust && exec cargo check --offline --custom-rung0"]
            rungs = [
                {"from": 0, "count": 1, "rate": 3600, "rooms": 1, "cores": 6, "types": custom_types},
                {"from": 0, "count": 1, "rate": 3600, "rooms": 3},
            ]

            stale_sccache_dir = "/nvme/stale/sccache"
            stale_sccache_uds = "/tmp/preexisting/sccache.sock"
            env = dict(
                os.environ,
                PATH=fake_bin + os.pathsep + os.environ.get("PATH", ""),
                FAB_JOB_SCRATCH=scratch,
                FAB_JOB_DURABLE=durable,
                TMPDIR=ram_tmp,
                FAB_CORES="24",
                CARGO_BUILD_JOBS="24",
                CARGO_BUILD_BUILD_DIR="/nvme/stale/other-trees",
                SCCACHE_DIR=stale_sccache_dir,
                SCCACHE_SERVER_UDS=stale_sccache_uds,
                TEST_CARGO_LOG=cargo_log,
                TEST_ENGINE_ENV_LOG=engine_env_log,
                # The settle before compiles() is for a real climb's engine log to land; here the fake engine has said all it says.
                CLIMB_SETTLE_S="0",
            )

            ran = subprocess.run(
                [sys.executable, ONE_JOB, fake_engine, changes_path, json.dumps(rungs)],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                timeout=90,
            )
            self.assertEqual(ran.returncode, 0, f"one_job.py failed:\nstdout:\n{ran.stdout}\nstderr:\n{ran.stderr}")

            work = os.path.join(scratch, "climb")
            keep = os.path.join(durable, "climb")
            want_sccache_dir = os.path.join(work, "sccache")
            self.assertTrue(os.path.isdir(want_sccache_dir), f"expected RAM sccache dir at {want_sccache_dir}")

            # Inspect generated copy.json for Rung 0 (explicit overrides) and Rung 1 (defaults).
            with open(os.path.join(keep, "home0/_global/land/copy.json"), encoding="utf-8") as f:
                cfg0 = json.load(f)
            with open(os.path.join(keep, "home1/_global/land/copy.json"), encoding="utf-8") as f:
                cfg1 = json.load(f)

            self.assertEqual(cfg0["project"]["types"], custom_types)
            self.assertEqual(cfg0["rooms"]["start"][-3:], ["1", "6", "first"])

            self.assertEqual(cfg1["project"]["types"], EXPECTED_LIVE_TYPES)
            self.assertNotIn("ships.args", cfg1["project"]["types"][-1])
            self.assertEqual(cfg1["project"]["types"][-1].count("cargo check"), 1)
            self.assertEqual(
                cfg1["rooms"]["start"][-3:],
                ["3", "8", "first"],
                "default room cores must be 8 even when rung asks for 3 rooms",
            )

            # Inspect fleet-land engine env for both rungs.
            with open(engine_env_log, encoding="utf-8") as f:
                engine_envs = [json.loads(line) for line in f]
            by_home = {row["home"]: row["env"] for row in engine_envs}
            self.assertEqual(by_home["home0"]["CARGO_BUILD_JOBS"], "6")
            self.assertEqual(by_home["home1"]["CARGO_BUILD_JOBS"], "8")
            for home_name in ("home0", "home1"):
                self.assertEqual(by_home[home_name]["SCCACHE_DIR"], want_sccache_dir)
                uds = by_home[home_name]["SCCACHE_SERVER_UDS"]
                self.assertTrue(uds and uds != stale_sccache_uds, f"stale UDS leaked: {uds!r}")
                self.assertLess(len(uds), 108)

            # Inspect every fake cargo invocation recorded during build_main + compiles.
            with open(cargo_log, encoding="utf-8") as f:
                calls = [json.loads(line) for line in f]
            rung0_calls = [c for c in calls if "--custom-rung0" in c["argv"]]
            rung1_calls = [c for c in calls if "--custom-rung0" not in c["argv"]]

            # Rung 0: 1 room + 3 second boxes + 1 compiles = 5 single-pass invocations.
            self.assertEqual(len(rung0_calls), 5, f"unexpected rung0 calls: {rung0_calls}")
            # Rung 1: 3 rooms + 3 second boxes + 1 compiles = 7 single-pass invocations (not 14 from 2-pass ships.args!).
            self.assertEqual(len(rung1_calls), 7, f"unexpected rung1 calls: {rung1_calls}")

            want_inc = "1"
            want_live_argv = [
                "check",
                "--offline",
                "--locked",
                "--workspace",
                "--all-targets",
                "--keep-going",
                "--message-format",
                "short",
            ]
            for c in calls:
                cenv = c["env"]
                self.assertEqual(cenv["SCCACHE_DIR"], want_sccache_dir)
                self.assertTrue(cenv["SCCACHE_SERVER_UDS"] and cenv["SCCACHE_SERVER_UDS"] != stale_sccache_uds)
                self.assertEqual(cenv["CARGO_BUILD_BUILD_DIR"], cenv["CARGO_TARGET_DIR"])
                self.assertTrue(
                    cenv["CARGO_TARGET_DIR"].startswith(work + os.sep),
                    f"target dir escaped WORK: {cenv['CARGO_TARGET_DIR']}",
                )

            # Rung 0 build_main calls (first 4) use 6 cores; compiles (last 1) uses 1*6=6.
            for c in rung0_calls:
                self.assertEqual(c["env"]["CARGO_BUILD_JOBS"], "6")

            # Rung 1 build_main calls (first 6: 3 rooms + 3 second boxes) use 8 cores and live single-pass argv.
            for c in rung1_calls:
                self.assertEqual(c["argv"], want_live_argv)
                self.assertEqual(c["env"]["CARGO_INCREMENTAL"], want_inc)
            for c in rung1_calls[:-1]:
                self.assertEqual(
                    c["env"]["CARGO_BUILD_JOBS"],
                    "8",
                    f"rung1 room/second box must use 8 cores, got {c['env']['CARGO_BUILD_JOBS']} in {c['cwd']}",
                )


if __name__ == "__main__":
    unittest.main()
