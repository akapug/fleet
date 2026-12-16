"""The trunk keeper's job body: every module of a suite in a process of its own, then each red module again, alone.

    python3.14 -c "$(cat land/keeper_run.py)" '{"runner": ["-m", "tests"], "timeout_s": 900, "parallel": 0, "modules": [...]}'

land/keeper.py ships this file's text as the job's command, so it runs in any tree the keeper judges, with the stdlib only. It
prints each module's whole output between `keeper-module: BEGIN MOD` and `keeper-module: END MOD rc=RC wall=S`, one module at a
time as each ends, so the job's log keeps every module's raw output whole. A module that was red runs again on its own, nothing
beside it (`keeper-confirm:` blocks), and the last line, `keeper-result: JSON`, is what the keeper reads:
{"python": VERSION, "parallel": N, "isolated_home": BOOL, "run_wall": S, "cpu_s": S, "modules": {MOD: {"rc", "red", "wall", "confirm_rc", "confirm_red"}}}
(`run_wall`: the body's seconds to the end of its first runs, its prebuilds and confirms excluded; `cpu_s`: the CPU seconds
its module processes spent over that same span, `children_cpu`). A red test id is one a
`test-outcome: fail|error|xpass ID` line names (tests/__main__.py, FLEET_TEST_OUTCOMES=1), else one a unittest `FAIL:` or
`ERROR:` header names; a module that exits non-zero naming none is red as the module itself. A module red for a reason that is
not an assertion (its red names the module itself, or unittest's `_FailedTest` stand-in for a module that would not import)
also reports `"diagnostic"`, the last line its output printed: an import error or a crash
leaves no assertion text to read, and the keeper keeps that line in its verdict so the operator sees why, not only that. An
assertion failure reports none (its own output already says what it compared). A red module whose tracebacks end in
exception lines reports them as `"signatures"` (`signatures`: assertions left out), so the keeper reads one code break on
modules of several hosts as one (gen3 dcfcb6566d43, tasks.trunk_keeper.code_signature_hosts). A red test whose failure message names the failing tests inside it (`inner-test: NAME` lines: a Rust target names its
libtest tests, tests/parity/test_rust_workspace.py) reports them as `"inner": {ID: [NAME]}` (and its confirm's as
`"confirm_inner"`), so the keeper's record and its host-flake row name the inner test, not only the target. A red whose
record names no failing test is a broken instrument, never a silent red: a red test whose message says it can name none
(`inner-test-unnamed:`), or a module red naming no test with no line of output, reports `"instrument_fault": true` and a
`"diagnostic"` saying so (12-02: a fleetd-hooks lib red twice on one node, and its log named none of its 289 tests).
A module whose runner
accounted for every planned test (`test-outcomes-complete: N`) reports `"outcomes": true`, and the ids it SKIPPED as
`"skipped": [id]` and actual `"passed": [id]`: accounting or absence of a skip does not prove a raw-red test ran.
A test skipped on one host and red on another is a difference, never a pass (tests/__main__.py), so
the keeper settles a host flake only on a run that executed the red tests (land/keeper.py `judge`).

A body may name the tests to run in a module (`"tests": {MOD: [test id]}`): the runner then runs those ids, not the whole
module, both times. The keeper names them to confirm a red or probe a commit, where the whole module told it nothing more:
11-11 a confirm of tests.door.test_pair's three reds ran its whole module, 6 to 8 minutes, at least six times in one pass.

A module killed at its watchdog (the runner's one-test bound, faulthandler's `Timeout (H:MM:SS)!`, or this body's own
timeout) reports `"watchdog": true`. A body asked `"confirm_watchdog": false` runs no confirm of such a module and reports
`"confirm_skipped": "watchdog"`: the caller owns any further confirmation, so the bound is not spent twice in this body.
Absent, every red is confirmed here. Skipping a confirm supplies no evidence that the module passed.

EVERY RUST BUILD IS MADE BEFORE ANY MODULE'S CLOCK STARTS. Where the tree's runner has `--build-only` (tests/__main__.py
BUILD_ONLY), each module that builds Rust through tests/rustbuild.py, quiet or not, whole or split, runs first as `RUNNER
--build-only MODULE` (its fixtures make and keep each build; no test runs), nothing beside the prebuilds, ONE AT A TIME ON
THE WHOLE GRANT, each bounded by `"prebuild_timeout_s"` (absent: `timeout_s`); only then do the modules run, each under `timeout_s`, and find their builds
kept. `"prebuild_wall"` reports the phase's seconds. The push rung's loop does the same (land/pushhook/piecefork.py, "A RUST
BUILD RUNS FIRST"). 12-03, a keeper job on a 4-core grant: a tree switch dropped the leased target's units and
tests.door.test_release_gate.TheGate compiled fleetd-rs --release inside its own 900 s bound (72 units, 793.9 s) and was
killed at it, rc -9, a red that was the build's, never the test's; the same module passed on another node. A build that
fails or outruns its bound here is made again, and reported, in the module's own run. The builds of one job share its
target and queue on cargo's lock, so prebuilds side by side each cut to a share of the grant (`shared`) ran one build at a
time at that share: 12-04 10:00 PT, a 4-core Rust part on a 0.35 node compiled fleetd-rs at -j1 in 526 s while three prebuilds
waited 488-522 s on the lock, and tests.parity.test_rust_workspace's prebuild was killed at its 1800 s bound.

A split module whose run builds Rust outside its fixtures (`"rust": [module]`, land/keeper.py: through a tests helper such
as tests/parity/pyoff.py, whose build-only run makes nothing) runs ONE PIECE FIRST, alone on the whole grant, before the
batch: every piece builds the same binary, so the rest find it kept. 12-04 10:00 PT,
tests.parity.test_cli_run_native_actuators as 6 pieces: four ran at once, one compiled fleetd-rs at a quarter of the grant
(72 units, 539 s) and three waited 538 s on its lock; each test then took 12 s.

A body may also ask whether named tests are still IN THE TREE (`"exists": [test id]`): each module holding one reports
`"exists": {ID: true|false}` from unittest's own loader, so a test a class inherits or a module builds at import counts as
there and one deleted from the tree does not. A module that will not load reports `null`, which answers nothing. The keeper
reads this before it calls a red fixed: a deleted test leaves the red set too, and deleting a guard is not curing it.
"""
import ast
import concurrent.futures
import json
import os
import re
import resource
import subprocess
import sys
import threading
import time
import unittest

OUTCOME = re.compile(r"^test-outcome: (fail|error|xpass) (\S+)\s*$", re.M)
HEADER = re.compile(r"^(?:FAIL|ERROR): \S+ \(([\w.]+)\)", re.M)
SKIPPED = re.compile(r"^test-outcome: skip (\S[^\r\n]*?)\s*$", re.M)
ACCOUNTED = re.compile(r"^test-outcomes-complete: \d+\s*$", re.M)
PASSED = re.compile(r"^test-outcome: ok (\S+)\s*$", re.M)
TIMEOUT_RC = -9
#: faulthandler's header when the runner's one-test bound fires (tests/__main__.py `BoundResult`, `dump_traceback_later(...,
#: exit=True)`): the module died at its watchdog, not at an assertion.
WATCHDOG = re.compile(r"^Timeout \(\d+:\d{2}:\d{2}(?:\.\d+)?\)!\s*$", re.M)
#: unittest's stand-in test for a module it could not import, `unittest.loader._FailedTest.<name>`: the same literal as
#: land/keeper.py FAILED_LOAD, which this file cannot import (it is shipped as the job's own text, stdlib only). A test
#: holds the two equal, so the pair cannot drift.
FAILED_LOAD = "unittest.loader._FailedTest."
#: How much of a non-assertion failure's own last line the row keeps: enough for an exception line, never a whole traceback.
DIAGNOSTIC_CHARS = 300
#: A red test's own failure message names each failing test inside it on a line of its own (a Rust target names its libtest
#: tests: tests/parity/test_rust_workspace.py INNER, the same literal, held equal by a test since this file is stdlib only),
#: or says it can name none (UNNAMED, the same file's).
INNER = "inner-test: "
UNNAMED = "inner-test-unnamed: "
#: How many inner names one red keeps, and how long each may be.
INNER_MAX, INNER_CHARS = 50, 300
#: unittest's divider between one failure's report and the next, and its closing `Ran N tests` line.
DIVIDER = re.compile(r"^(?:={20,}|Ran \d+ tests?\b.*)$", re.M)
LOCK = threading.Lock()


def red_ids(text):
    ids = {test for _outcome, test in OUTCOME.findall(text)}
    return sorted(ids or set(HEADER.findall(text)))


def unasserted(module, red):
    """Did this module fail for a reason that is not an assertion: its red names no test of its own, only the module itself
    (a crash or a timeout) or unittest's stand-in for a module that would not import (FAILED_LOAD). An assertion failure
    names its test, and its own output already says what it compared."""
    return bool(red) and all(test == module or test.startswith(FAILED_LOAD) for test in red)


def inner(text):
    """({red id: [inner test name]}, [red id that says it can name none]) from each unittest `FAIL:`/`ERROR:` report in a
    module's output: the INNER lines its message printed, bounded, and the ids whose message printed UNNAMED. A red id
    whose report printed neither is in neither: its own name is the failing test."""
    names, unnamed = {}, []
    heads = list(HEADER.finditer(text))
    for head in heads:
        end = DIVIDER.search(text, head.end())
        body = text[head.end():end.start() if end else len(text)]
        test = head.group(1)
        for line in body.splitlines():
            if line.startswith(INNER):
                found = names.setdefault(test, [])
                name = line[len(INNER):].strip()[:INNER_CHARS]
                if name and name not in found and len(found) < INNER_MAX:
                    found.append(name)
            elif line.startswith(UNNAMED) and test not in unnamed:
                unnamed.append(test)
    return names, sorted(t for t in unnamed if t not in names)


def instrument_fault(module, red, text, said):
    """The line naming an instrument fault in this module's red record, or None: a red whose record names no failing test
    is a broken instrument, never a silent red. Two shapes: a red test whose message says it can name none of the tests
    inside it (a Rust target whose libtest report the run did not keep), and a module red naming no test with no line of
    output to say why."""
    _names, unnamed = inner(text)
    unnamed = [test for test in unnamed if test in red]
    if unnamed:
        return "instrument fault: %s red and its record names no failing test inside it" % ", ".join(unnamed)
    if unasserted(module, red) and not said:
        return "instrument fault: %s red naming no failing test and printing no line to say why" % module
    return None


#: unittest's own closing lines and dividers, which say how many ran and failed but never why.
SUMMARY = re.compile(r"^(?:Ran \d+ tests?\b.*|FAILED \(.*\)|OK\b.*|-{5,})$")


def diagnostic(text):
    """The one line that says why a module failed without naming a test: its output's last line once unittest's own summary
    (`Ran N tests`, `FAILED (...)`, a `-----` divider) is taken off (an import error's `ModuleNotFoundError: ...`, a crash's
    exception line, this body's own timeout note), bounded. None when the module printed nothing to read."""
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    while lines and SUMMARY.match(lines[-1]):
        lines.pop()
    return lines[-1][:DIAGNOSTIC_CHARS] if lines else None


#: The exception line a traceback ends with (`AttributeError: module 'x' has no attribute 'y'`): the signature the keeper
#: groups a pass's reds by (gen3 dcfcb6566d43). An assertion's is left out: its message is the test's own comparison, and
#: two unrelated tests can print the same one (`False is not true`).
RAISED = re.compile(r"^((?:[A-Za-z_]\w*\.)*[A-Za-z_]\w*(?:Error|Exception|Exit|Fault)): (\S.*)$")
#: A per-run address or scratch path inside a message, so one break reads as one signature on every host and run.
VARYING = (re.compile(r"0x[0-9a-fA-F]+"), re.compile(r"/(?:tmp|var/tmp|run/user/\d+)/[^\s'\":]+"))
SIGNATURES_MAX, SIGNATURE_CHARS = 8, 240


def signatures(text):
    """The distinct exception lines the tracebacks in a red module's output end with, in first-seen order, each with its
    addresses and scratch paths blanked and bounded, at most SIGNATURES_MAX: one code break (12-04: `AttributeError:
    module fleetd.hooks.pk has no attribute timer`, 15,293 times in 2,496 modules on four hosts) reads as one signature in
    every module and on every host it reached."""
    out, inside = [], False
    for line in text.splitlines():
        if line.startswith("Traceback (most recent call last):"):
            inside = True
            continue
        if not inside or not line or line[0].isspace():
            continue
        inside = False
        found = RAISED.match(line.rstrip())
        if not found or found.group(1).rsplit(".", 1)[-1] == "AssertionError":
            continue
        said = line.rstrip()
        for pattern, blank in zip(VARYING, ("0x?", "<scratch>")):
            said = pattern.sub(blank, said)
        said = said[:SIGNATURE_CHARS]
        if said not in out:
            out.append(said)
            if len(out) >= SIGNATURES_MAX:
                break
    return out


def accounting(text):
    """Runner accounting plus actual passed/skipped ids; {} when the runner reported nothing."""
    out = {"outcomes": True} if ACCOUNTED.search(text) else {}
    passed = sorted(set(PASSED.findall(text)))
    if passed:
        out["passed"] = passed
    skipped = sorted(set(SKIPPED.findall(text)))
    if skipped:
        out["skipped"] = skipped
    return out


def module_file(module):
    """The file a dotted module name is in, or None when the tree holds no such module."""
    base = module.replace(".", os.sep)
    for path in (base + ".py", os.path.join(base, "__init__.py")):
        if os.path.isfile(path):
            return path
    return None


def is_quiet(module):
    """Whether `module` declares `FLEET_TEST_QUIET` at top level, matching tests/__main__.py: timing budgets are held out
    of the parallel batch and run after it, one at a time, on every node."""
    path = module_file(module)
    if path is None:
        return False
    try:
        with open(path, encoding="utf-8") as stream:
            source = stream.read()
    except (OSError, UnicodeError):
        return False
    if "FLEET_TEST_QUIET" not in source:
        return False
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return False
    return any(isinstance(node, ast.Assign) and any(
        isinstance(t, ast.Name) and t.id == "FLEET_TEST_QUIET" for t in node.targets) for node in tree.body)


#: The tree's runner flag (tests/__main__.py BUILD_ONLY): the module's fixtures run, each build is made and kept, no test runs.
BUILD_ONLY = "--build-only"
#: The tree's own census of what builds Rust (land/checks/cargodomain.py rust_builders, the runner's `phases` reads it too),
#: loaded from the tree's file, stdlib only, so nothing of the tree's tests package loads into this body and no process runs.
CENSUS = os.path.join("land", "checks", "cargodomain.py")


def tree_census():
    """The tree's cargodomain module, loaded from CENSUS, or None when it does not load."""
    import importlib.util
    try:
        spec = importlib.util.spec_from_file_location("keeper_tree_cargodomain", CENSUS)
        if spec is None or spec.loader is None:
            return None
        census = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(census)
        return census
    except (OSError, ImportError, SyntaxError, AttributeError):
        return None


def source_of(module):
    """The text of `module`'s file (module_file), or None."""
    try:
        with open(module_file(module), encoding="utf-8") as stream:
            return stream.read()
    except (TypeError, OSError, UnicodeError):
        return None


def prebuilds(runner, modules):
    """Of `modules`, those whose Rust build runs first, alone, as `RUNNER --build-only MODULE`, before any module's clock
    starts, so each module's run (and a quiet one's measure) finds its build kept (tests/__main__.py `phases`): each the
    tree's census (CENSUS rust_builders) counts as building, by its own import of tests/rustbuild.py or a tests helper's
    it imports (tests/parity/pyoff.py). Only when the runner is the tree's own `-m tests` and has the flag (an older tree's
    would run the whole module); a census that does not load is none (each module then builds in its own run, outside its
    clock: rustbuild.outside_test_bound)."""
    try:
        with open(os.path.join("tests", "__main__.py"), encoding="utf-8") as stream:
            offered = '"%s"' % BUILD_ONLY in stream.read()
    except (OSError, UnicodeError):
        offered = False
    if list(runner) != ["-m", "tests"] or not offered or not modules:
        return []
    census = tree_census()
    if census is None or not callable(getattr(census, "rust_builders", None)):
        sys.stdout.write("keeper-prebuild: the tree's census (%s rust_builders) does not load; each module builds in its "
                         "own run\n" % CENSUS)
        return []
    building = set(census.rust_builders(list(modules), source_of))
    return [m for m in modules if m in building]


#: The thread counts fabd/nodejob.py runtime_threads hands a job, each sized to its whole grant (FAB_JOBS): the variables a
#: module's own runner, cargo, make and the other runtimes size their pools from.
THREAD_VARS = ("FAB_JOBS", "FAB_THREADS", "CARGO_BUILD_JOBS", "RUST_TEST_THREADS", "NEXTEST_TEST_THREADS", "PYTHON_CPU_COUNT",
               "GOMAXPROCS", "OMP_NUM_THREADS", "CMAKE_BUILD_PARALLEL_LEVEL")
#: How many modules run at once now (main sets it per phase): each one's processes get the grant over this.
AT_ONCE = 1


def shared(env):
    """`env` with every thread count the job holds (THREAD_VARS, MAKEFLAGS' -j) cut to its grant over AT_ONCE, at least one.
    Each module runs in a process of its own and its runner widens to FAB_JOBS, so N modules at once on an N-core grant
    each with the whole grant ran N x N workers (12-02: a 4-core keeper ran 5-6 runnable threads per core, throttled in 80 %
    of its periods, 1736 s against an expected 288 s at core speed 1.0)."""
    granted = env.get("FAB_JOBS", "")
    if AT_ONCE <= 1 or not granted.isdigit():
        return env
    share = str(max(1, int(granted) // AT_ONCE))
    out = dict(env, **{name: share for name in THREAD_VARS if name in env})
    if "MAKEFLAGS" in env:
        out["MAKEFLAGS"] = "-j" + share
    return out


def prebuild(module, runner, timeout):
    """`RUNNER --build-only MODULE` -> its rc, after one `keeper-prebuild:` line (and the builds' own `rustbuild:` lines)."""
    env = shared({k: v for k, v in os.environ.items() if k not in ("FAB_RESIZE", "FLEET_TEST_OUTCOMES")})
    start = time.monotonic()
    try:
        done = subprocess.run([sys.executable] + list(runner) + [BUILD_ONLY, module], stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env, timeout=timeout)
        rc, text = done.returncode, done.stdout.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        rc, text = TIMEOUT_RC, ""
    said = "".join(line + "\n" for line in text.splitlines() if line.startswith("rustbuild: "))
    # A build-only run that made no build (tests/rustbuild.py says each one it keeps) left the module's build to its own
    # run, inside its clock: its build is called from setUp or a test, never from a class or module fixture.
    unmade = "" if said or rc else (" made no build: %s builds outside a class or module fixture, inside its own clock"
                                    % module)
    with LOCK:
        sys.stdout.write("%skeeper-prebuild: %s rc=%d wall=%.2f%s\n" % (said, module, rc, time.monotonic() - start, unmade))
        sys.stdout.flush()
    return rc


def present(test, found, module):
    """Is this red id still in the tree: a test the loader found, a class or module one of them sits under, or a fixture
    holder (whose module loaded, so the fixture is there). A test deleted from the tree is none of these."""
    if test == module or " (" in test:
        return True
    return any(t == test or t.startswith(test + ".") for t in found)


def exists_in(module, ids):
    """{id: True|False} for the named red ids in this module, from unittest's own loader: a test a class inherits or a module
    builds at import is there, one deleted from the tree is not. None when the module will not load, so the answer is
    UNKNOWN, never a guess."""
    if module_file(module) is None:
        return {test: False for test in ids}  # the whole module is gone, so every test in it is
    try:
        suite = unittest.TestLoader().loadTestsFromName(module)
    except Exception:  # noqa: BLE001 -- a module that will not load answers nothing
        return None
    found, stack = set(), [suite]
    while stack:
        item = stack.pop()
        if isinstance(item, unittest.TestSuite):
            stack.extend(item)
        elif isinstance(item, unittest.loader._FailedTest):
            return None
        else:
            found.add(item.id())
    return {test: present(test, found, module) for test in ids}


def named_here(module, names):
    """Of the test ids named for `module`, those this tree holds (a probe at an older commit names reds whose tests may not
    exist there yet, and an absent test is not red there); None when the module will not load: run it whole."""
    if not names:
        return None
    held = exists_in(module, names)
    if held is None:
        return None
    return [test for test in names if held.get(test)]


def children_cpu():
    """The CPU seconds the module processes have spent, for a difference over a phase. In a fab job (FAB_JOBS set) its unit's
    cgroup reading (cpu.stat usage_usec, fabd's own exit reading), which holds what a module left running too; elsewhere,
    or where the cgroup will not read, every child this body has waited for (RUSAGE_CHILDREN): each module's process is
    reaped before its result returns."""
    if os.environ.get("FAB_JOBS"):
        try:
            with open("/proc/self/cgroup", encoding="utf-8") as stream:
                where = [line.split("::", 1)[1].strip() for line in stream if line.startswith("0::")][0]
            with open(os.path.join("/sys/fs/cgroup", where.lstrip("/"), "cpu.stat"), encoding="utf-8") as stream:
                usage = [line.split()[1] for line in stream if line.startswith("usage_usec ")][0]
            return int(usage) / 1e6
        except (OSError, IndexError, ValueError):
            pass
    used = resource.getrusage(resource.RUSAGE_CHILDREN)
    return used.ru_utime + used.ru_stime


def run(module, runner, timeout, mark, names=None):
    # The job's resize door ($FAB_RESIZE, fabd nodejob.resize_door) is this body's, never a module's: 11-19 a module ran
    # pushtests' script under a local fab stub, the script took the inherited door for its own and released the keeper's
    # job to one core for the rest of its pass (job_8d6b9d702882831f3ec1d7bc).
    env = shared({k: v for k, v in os.environ.items() if k != "FAB_RESIZE"})
    env["FLEET_TEST_OUTCOMES"] = "1"
    start = time.monotonic()
    if names is not None and not names:
        with LOCK:
            sys.stdout.write("keeper-%s: BEGIN %s\nkeeper: none of its named tests is in this tree\nkeeper-%s: END %s rc=0 "
                             "wall=0.00\n" % (mark, module, mark, module))
            sys.stdout.flush()
        return 0, [], 0.0, {}
    try:
        done = subprocess.run([sys.executable] + runner + list(names or [module]), stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              stdin=subprocess.DEVNULL, env=env, timeout=timeout)
        rc, text = done.returncode, done.stdout.decode("utf-8", "replace")
    except subprocess.TimeoutExpired as exc:
        rc, text = TIMEOUT_RC, (exc.stdout or b"").decode("utf-8", "replace") + "\nkeeper: timed out after %ds\n" % timeout
    wall = round(time.monotonic() - start, 2)
    red = red_ids(text) if rc else []
    if rc and not red:
        red = [module]
    said = diagnostic(text) if unasserted(module, red) else None
    fault = instrument_fault(module, red, text, said) if rc else None
    names = {test: found for test, found in inner(text)[0].items() if test in red}
    killed = bool(rc) and (rc == TIMEOUT_RC or bool(WATCHDOG.search(text)))
    with LOCK:
        sys.stdout.write("keeper-%s: BEGIN %s\n%s%skeeper-%s: END %s rc=%d wall=%.2f\n"
                         % (mark, module, text, "" if text.endswith("\n") or not text else "\n", mark, module, rc, wall))
        sys.stdout.flush()
    seen = accounting(text)
    if said is not None or fault is not None:
        seen["diagnostic"] = said if fault is None else fault
    if fault is not None:
        seen["instrument_fault"] = True
    if names:
        seen["inner"] = names
    if killed:
        seen["watchdog"] = True
    raised = signatures(text) if rc else []
    if raised:
        seen["signatures"] = raised
    return rc, red, wall, seen


def module_results(function, modules, workers):
    """The shared module-process scheduler; yield whole results in the submitted order, not completion order."""
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [(module, pool.submit(function, module)) for module in modules]
        for module, future in futures:
            yield module, future.result()


#: The push-tests rung's lister of the pieces one slow name runs as (land/pushhook/shardlist.py), read in the job's
#: checkout: the tree this body judges. One that will not answer in this time leaves the module whole.
LISTER = os.path.join("land", "pushhook", "shardlist.py")
LISTER_TIMEOUT_S = 120


def pieces_of(module, deeper, checkout):
    """The pieces a split module runs as, each a dotted name under it, or None when it runs whole: the lister prints the
    name itself where its split would change what runs (a module asked to run alone, one that will not import here), and
    a lister that cannot be read splits nothing."""
    try:
        done = subprocess.run([sys.executable, "-I", os.path.join(checkout, LISTER), checkout, module] + list(deeper),
                              stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL,
                              timeout=LISTER_TIMEOUT_S)
        names = done.stdout.decode("utf-8", "replace").split()
    except (OSError, subprocess.SubprocessError):
        return None
    return sorted({name for name in names if name.startswith(module + ".")}) or None


def gathered(module, pieces, rows):
    """A split module's row from its pieces' rows, `{piece: what `run` returned}`: what one whole run would report.

    Red, passed and skipped ids are the pieces' union, and the run is complete (`outcomes`) only where every piece's was.
    A piece that failed naming no test of its own (a crash, a timeout) is the module's own red, as a whole run's is; a
    failure the pieces share (setUpModule, an import) is each piece's, so the union is the module's red. `rc` is the first
    piece's failure in the list's order, a timeout's (-9) before any other."""
    red, passed, skipped, said, names, raised = set(), set(), set(), None, {}, []
    for piece in pieces:
        rc, ids, _wall, seen = rows[piece]
        seen = seen or {}
        raised.extend(s for s in seen.get("signatures") or () if s not in raised)
        if rc:
            red.update(module if test == piece else test for test in ids)
        for test, found in (seen.get("inner") or {}).items():
            kept = names.setdefault(test, [])
            kept.extend(n for n in found if n not in kept)
        passed.update(seen.get("passed") or ())
        skipped.update(seen.get("skipped") or ())
        said = said if said is not None else seen.get("diagnostic")
    failed = [rows[piece][0] for piece in pieces if rows[piece][0]]
    out = {"red": sorted(red), "rc": TIMEOUT_RC if TIMEOUT_RC in failed else (failed[0] if failed else 0)}
    if all((rows[piece][3] or {}).get("outcomes") for piece in pieces):
        out["outcomes"] = True
    if passed:
        out["passed"] = sorted(passed)
    if skipped:
        out["skipped"] = sorted(skipped)
    if said is not None:
        out["diagnostic"] = said
    if names:
        out["inner"] = names
    if raised:
        out["signatures"] = raised[:SIGNATURES_MAX]
    if any((rows[piece][3] or {}).get("instrument_fault") for piece in pieces):
        out["instrument_fault"] = True
    if any((rows[piece][3] or {}).get("watchdog") for piece in pieces):
        out["watchdog"] = True
        # A single unnamed timeout with accounted siblings can be retried in exactly its original shape.
        # Do not replace the whole module's evidence with a piece retry if any sibling did not finish cleanly.
        hung = [piece for piece in pieces if rows[piece][0]]
        if len(hung) == 1:
            piece = hung[0]
            if (rows[piece][1] == [piece] and (rows[piece][3] or {}).get("watchdog") is True
                    and not out.get("instrument_fault")
                    and all((rows[p][3] or {}).get("outcomes") is True for p in pieces if p != piece)):
                out["watchdog_piece"] = piece
    return out


def judge(conf):
    global AT_ONCE
    # The body's own clock from here to the end of its first runs (the parallel batch and the quiet phase), confirms
    # excluded: `run_wall`, the reading the keeper divides a part's expected wall by to learn each node's keeper speed
    # (land/parts.py node_throughput), never fabd's wall, which also holds the queue and a move.
    started = time.monotonic()
    runner, timeout, modules = list(conf["runner"]), int(conf["timeout_s"]), list(conf["modules"])
    parallel = int(conf.get("parallel") or 0) or (len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 1))
    # Never more modules at once than the job's grant: fabd may start it on fewer cores than it asked, and FAB_JOBS is
    # that grant (11-11: 12 modules on a 2-core grant ran 73 min where 12 cores took 9). Outside fab there is none.
    # A keeper that sized its ask to what its modules use (`"cores"`, land/keeper.py use_ask) planned `parallel` modules on
    # that many cores: a grant of the whole ask runs them all, an elastic start on fewer runs that share of them (12-03: a
    # part of 4 subprocess-bound pieces used 1.3 of the 4 cores it held). Without `"cores"` one module a core, as before.
    planned = int(conf.get("cores") or 0)
    granted = os.environ.get("FAB_JOBS", "")
    if granted.isdigit() and int(granted) >= 1:
        parallel = min(parallel, -(-parallel * int(granted) // planned) if planned > 0 else int(granted))
    named = {m: named_here(m, ids) for m, ids in (conf.get("tests") or {}).items() if m in modules}
    # A module the caller splits (its walls saw it take longer than the module budget in one process, task/13011) runs as
    # the pieces the rung's lister names, each in a process of its own in the job's own scheduler, beside the other
    # modules and under the same cap: a module whose tests are named runs those whole.
    slated = set(conf.get("split") or ())
    deeper = sorted(slated.difference(modules))
    split = {module: pieces for module in modules if module in slated and named.get(module) is None
             for pieces in [pieces_of(module, deeper, os.getcwd())] if pieces}
    clocked = {}

    whole = set(modules) - set(split)

    def one(unit):
        began = time.monotonic()
        result = run(unit, runner, timeout, "module" if unit in whole else "piece", named.get(unit))
        clocked[unit] = (began, time.monotonic())
        return result

    for module, pieces in split.items():
        with LOCK:
            sys.stdout.write("keeper-module: BEGIN %s as %d pieces\n" % (module, len(pieces)))
            sys.stdout.flush()
    out, rows = {}, {}
    quiet = {m for m in modules if is_quiet(m)}
    # Every Rust build first, nothing beside it and no module's clock running (prebuilds): a cold build is the build's
    # seconds, never a module's (12-03: a 793.9 s release build inside a 900 s module bound read as a red on one node).
    built = prebuilds(runner, [m for m in modules if named.get(m) != []])
    prebuild_wall = 0.0
    if built:
        bound = int(conf.get("prebuild_timeout_s") or timeout)
        began = time.monotonic()
        AT_ONCE = 1  # one build at a time on the whole grant: the job's builds queue on one target's lock anyway
        for _module, _rc in module_results(lambda m: prebuild(m, runner, bound), built, 1):
            pass
        prebuild_wall = round(time.monotonic() - began, 2)
        started += prebuild_wall
    # The whole modules, then every split module's pieces: one scheduler and one cap for all of them.
    # Modules marked FLEET_TEST_QUIET are held out of the parallel batch and run after it, one at a time,
    # matching tests/__main__.py's quiet phase on every node.
    parallel_units = ([m for m in modules if m in whole and m not in quiet]
                      + [piece for m in modules if m in split and m not in quiet for piece in split[m]])
    quiet_units = ([m for m in modules if m in whole and m in quiet]
                   + [piece for m in modules if m in split and m in quiet for piece in split[m]])
    # One piece of each split module that builds Rust outside its fixtures runs first, alone on the whole grant, so its
    # siblings find the binary it built kept (`"rust"`). Its clock is a module's: the build is in its piece's wall.
    rust = set(conf.get("rust") or ())
    lead = [split[m][0] for m in modules if m in split and m in rust and m not in quiet]
    parallel_units = [unit for unit in parallel_units if unit not in lead]
    spent = children_cpu()
    if lead:
        AT_ONCE = 1
        for unit, result in module_results(one, lead, 1):
            rows[unit] = result
    if parallel_units:
        AT_ONCE = min(max(1, parallel), len(parallel_units))
        for unit, result in module_results(one, parallel_units, max(1, parallel)):
            rows[unit] = result
    AT_ONCE = 1
    if quiet_units:
        for unit, result in module_results(one, quiet_units, 1):
            rows[unit] = result
    run_wall = round(time.monotonic() - started, 2)
    cpu_s = round(children_cpu() - spent, 2)
    out = {module: dict(rows[module][3] if rows[module][3:] else {}, rc=rows[module][0], red=rows[module][1],
                        wall=rows[module][2]) for module in modules if module in whole}
    for module, pieces in split.items():
        # `wall` is the span its pieces took in the job; `serial` the sum of their walls, what one process spends, which
        # the verdict's walls keep so a module stays split once read slow.
        span = round(max(clocked[p][1] for p in pieces) - min(clocked[p][0] for p in pieces), 2)
        serial = round(sum(rows[p][2] for p in pieces), 2)
        out[module] = dict(gathered(module, pieces, rows), wall=span, serial=serial, pieces=list(pieces))
        with LOCK:
            sys.stdout.write("keeper-module: END %s rc=%s wall=%.2f serial=%.2f\n"
                             % (module, out[module].get("rc", 0), span, serial))
            sys.stdout.flush()
    for module in modules:
        if named.get(module) is not None:
            out[module]["tests"] = list(named[module])
    confirm_watchdog = conf.get("confirm_watchdog", True)
    for module in sorted(m for m, row in out.items() if row.get("rc")):
        if out[module].get("watchdog") and not confirm_watchdog:
            # A module killed at its watchdog costs its whole bound each run. The caller requested ownership of further
            # confirmation; preserve the raw evidence without inventing a confirm result.
            with LOCK:
                sys.stdout.write("keeper-confirm: SKIP %s: killed at its watchdog; confirm disabled by request\n"
                                 % module)
                sys.stdout.flush()
            out[module]["confirm_skipped"] = "watchdog"
            continue
        if module in split:
            # Its confirm runs the same pieces again, alone: the same tests, read a second time.
            again = {}
            AT_ONCE = max(1, min(parallel, len(split[module])))
            for piece, result in module_results(lambda p: run(p, runner, timeout, "confirm-piece"), split[module], AT_ONCE):
                again[piece] = result
            found = gathered(module, split[module], again)
            rc, red, names = found["rc"], found["red"], found.get("inner")
        else:
            AT_ONCE = 1  # a confirm runs alone, on the whole grant
            rc, red, _wall, seen = run(module, runner, timeout, "confirm", named.get(module))
            names = seen.get("inner")
        out[module].update(confirm_rc=rc, confirm_red=red)
        if names:
            out[module]["confirm_inner"] = names
    asked = [test for test in conf.get("exists") or ()]
    if asked:
        for module in modules:
            mine = [test for test in asked if test == module or test.startswith(module + ".")]
            if mine:
                out[module]["exists"] = exists_in(module, mine)
    return {"python": sys.version.split()[0], "parallel": parallel,
            "isolated_home": os.environ.get("FAB_HOME_PROFILE") == "isolated-v1",
            "modules": out, "run_wall": run_wall, "cpu_s": cpu_s, "prebuild_wall": prebuild_wall}


def paired(conf):
    """Gen3 keeper_run.paired: an alone part reads one module at both revisions in one grant."""
    import importlib
    import tempfile
    here, sha = os.getcwd(), conf["pair"]
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_") or k == "GIT_CEILING_DIRECTORIES"}
    env.update(GIT_CONFIG_GLOBAL="/dev/null", GIT_ALLOW_PROTOCOL="file")
    with tempfile.TemporaryDirectory(prefix="keeper-pair-") as scratch:
        base = os.path.join(scratch, "base")
        try:
            subprocess.run(["git", "clone", "-q", "--shared", "--no-checkout", here, base], env=env, check=True)
            subprocess.run(["git", "-C", base, "checkout", "-q", "--detach", sha], env=env, check=True)
        except (OSError, subprocess.CalledProcessError) as exc:
            before = {"modules": {}, "error": str(exc)}
        else:
            os.chdir(base)
            try:
                before = judge(dict(conf, exists=[]))
            finally:
                os.chdir(here)
                # named_here imports tests through unittest. Don't let the tip use the base's loader cache.
                root = os.path.realpath(base) + os.sep
                for name, mod in list(sys.modules.items()):
                    paths = [getattr(mod, "__file__", None)] + list(getattr(mod, "__path__", None) or [])
                    if any(isinstance(p, str) and (not os.path.isabs(p) or os.path.realpath(p).startswith(root)) for p in paths):
                        del sys.modules[name]
                importlib.invalidate_caches()
    doc = judge(conf)
    doc["pair_base"] = dict(before, sha=sha)
    return doc


def main(argv):
    conf = json.loads(argv[0])
    doc = paired(conf) if conf.get("pair") else judge(conf)
    sys.stdout.write("keeper-result: %s\n" % json.dumps(doc, sort_keys=True))
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
