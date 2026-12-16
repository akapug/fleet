#!/usr/bin/env python3
"""Generate the gen3 oracle for the wake leaves by RUNNING gen3, never from its assertions.

The table this produces is committed inline in `wake_gen3_oracle.rs` (the `expected:` blocks). This
script is its COUNTER: anyone can re-run it against a fresh gen3 checkout and see whether the table
still holds. It is the provenance of every number in that file.

Runnable by someone who was not there: the gen3 tree is an argument, not a hardcoded path; every
fixture it writes lives under a temp root it creates and removes; it loads gen3 with `-B` so it never
writes `__pycache__` back into that tree either. Run it with `python3 -I` directly, or on a node over
`fab test` (whose staged input is `--input <dir>`, surfaced as `$FAB_INPUT_DIR`):

    # direct
    python3 -I gen_wake_oracle.py --gen3 <gen3-tree> --out /tmp/oracle.json
    python3 -I gen_wake_oracle.py --gen3 <gen3-tree> --check-rust \
        rust/crates/fleetd-chat/tests/wake_gen3_oracle.rs

    # on a node: --input must be staged OUTSIDE Git (fab refuses a path inside a repo). Ship the
    # pure-source package (git archive <sha> fleetd | tar -x -C <dir>) and split the tree and the
    # checker around FAB_INPUT_DIR (the check's own .rs lives in the job's $PWD):
    fab test --repo <this-tree> --input <staged-gen3> -- sh -c \
      'python3 -I rust/crates/fleetd-chat/scripts/gen_wake_oracle.py \
         --gen3 "$FAB_INPUT_DIR" --check-rust rust/crates/fleetd-chat/tests/wake_gen3_oracle.rs'

`<gen3-tree>` is a directory holding the `fleetd/` package (e.g. `git archive` of the gen3 commit the
port was written against). Every case runs in its OWN process against a FRESH temp root, so gen3's
roster/cursor caches never leak between cases. Host-varying fields (`dev`, `ino`, `ct`, `at`, `row`,
`v`, and the `held` token's dev:ino) are dropped: a case records only what the behaviour decides.

Gen3 read: fleetd/chatread/wake.py + cursor.py + delivery.py. The gen3 commit this table was first
generated at is named in GEN3_SHA below; re-run against the same commit to reproduce it exactly.
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

#: The gen3 commit the committed table was generated at (a `git -C <gen3> rev-parse --short HEAD`).
GEN3_SHA = "e4c626b4efb0"

#: Fields that vary by host and never decide the behaviour; dropped from every expected answer.
HOST_FIELDS = {"dev", "ino", "ct", "at", "row", "v"}

#: Each case, the leaf it exercises, and the gen3 `file:line` it mirrors — carried into the table so a
#: port defect is argued against the exact lines, not a remembered summary.
CASES = [
    ("init_existing_further", "init_cursor",
     "wake.py:1108-1113 (_init_held: existing stands, carried further -> inherit delivery+wake+touch seat own)"),
    ("init_wake_present_further_held", "init_cursor",
     "wake.py:1113-1127 (_init_held: no existing, wake stands, carried further -> inherit)"),
    ("init_carried_only", "init_cursor",
     "wake.py:1138-1143 (_init_held: no existing, no wake, carried present -> deliver+wake and seat own)"),
    ("init_inherited_own", "init_cursor",
     "wake.py:1144-1148 (_init_held: else inherit the seat's own (None-session) cursor)"),
    ("init_native_join", "init_cursor",
     "wake.py:1149-1156 (_init_held: native join -> _baseline at the join, return True since!=None)"),
    ("init_fresh_end", "init_cursor",
     "wake.py:1149-1156 (_init_held: no join -> _baseline at end, return False)"),
    ("furthest_highest", "_furthest",
     "wake.py:938-960 (_furthest: highest off on the current file dev/ino; empty names -> None)"),
    ("carried_quiet", "carried_quiet",
     "wake.py:1074-1082 (carried_quiet: at end -> window None -> True; before -> False; no files -> False)"),
    ("quiet_since_join", "quiet_since_join",
     "wake.py:863-882 (quiet_since_join: pre-join mtime -> True; post-join -> False; DM never quiet)"),
    ("born_after_join", "_born_after_join",
     "wake.py:793-807 (_born_after_join: first row stamped after the join -> True else False)"),
    ("room_of", "_events (room_of)",
     "wake.py:760-770 (_events naming: main.jsonl->main, dot/non-.jsonl skipped, dm/seat-b->dm-seat-b; "
     "missing dm retried by a 'dm' entry)"),
]

#: The child runs gen3 in isolation: a fresh HOME, an ABSOLUTE fixture root, `_home` bound with a
#: settings lookup. `ROOT` and `CASE` arrive as argv. It prints one JSON object of answers.
CHILD = r'''
import json, os, sys
ROOT = sys.argv[1]
GEN3 = sys.argv[2]
CASE = sys.argv[3]
CHAT = os.path.join(ROOT, "chat")
os.makedirs(os.path.join(CHAT, "state", "cursor"), exist_ok=True)
os.makedirs(os.path.join(CHAT, "dm"), exist_ok=True)
VALS = {"chat.owner_names": ["owner"], "chat.act_row_chars": 900,
        "chat.join_mark_margin_s": 2.0, "chat.scan_cap_bytes": 524288,
        "chat.post_max_bytes": 65536, "chat.wait_sessions_kept": 8}
sys.path.insert(0, GEN3)
from fleetd.chatread import _home, wake, cursor
_home.bind(CHAT, ROOT, lambda k: (VALS.get(k, 0),))

def room(name, rows):
    p = os.path.join(CHAT, "dm" if name.startswith("dm-") else "", name + ".jsonl")
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        for r in rows:
            f.write(json.dumps(r).encode() + b"\n")
    return p

def roster(rows):
    with open(os.path.join(CHAT, ".roster.json"), "w") as f:
        json.dump(rows, f)

def wcur(room_name, seat, session, obj, beacon=False):
    p = cursor._cursor_path(room_name, seat, session, beacon=beacon)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f:
        json.dump(obj, f)
    return p

def cur(room_name, seat, session, beacon=False):
    return cursor._cursor_checked(room_name, seat, session, beacon=beacon)[0]

def state(dev, ino, off, rid, base=0, active=True):
    return {"dev": dev, "ino": ino, "off": off, "rid": rid, "active": active, "base": base}

def st_of(room_name):
    return os.stat(os.path.join(CHAT, "dm" if room_name.startswith("dm-") else "", room_name + ".jsonl"))

out = {}
def show(name, v):
    out[name] = v

if CASE == "init_existing_further":
    room("r", [{"id":"a1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"*10},
               {"id":"a2","ts":"2026-12-03T01:00:01Z","from":"x","text":"b"*10}])
    s = st_of("r"); ln = s.st_size
    wcur("r","seat-b",None, state(s.st_dev, s.st_ino, ln, "a2"))
    wcur("r","seat-b","s9", state(s.st_dev, s.st_ino, 0, None))
    show("returned", wake.init_cursor("r","seat-b","s9", False))
    show("session_cursor", cur("r","seat-b","s9"))
    show("wake_cursor", cur("r","seat-b","s9", beacon=True))
    show("own_cursor", cur("r","seat-b",None))
    show("len", ln)

elif CASE == "init_wake_present_further_held":
    room("rw", [{"id":"w1","ts":"2026-12-03T01:00:00Z","from":"x","text":"c"*10},
                {"id":"w2","ts":"2026-12-03T01:00:01Z","from":"x","text":"d"*10},
                {"id":"w3","ts":"2026-12-03T01:00:02Z","from":"x","text":"e"*10}])
    s = st_of("rw"); ln = s.st_size
    wcur("rw","seat-b",None, state(s.st_dev, s.st_ino, ln, "w3"))
    tok = wake.delivery.occurrence(s.st_dev, s.st_ino, 0)
    wcur("rw","seat-b","s8", {"dev":s.st_dev,"ino":s.st_ino,"off":0,"rid":None,"active":True,"base":0,"held":[tok]}, beacon=True)
    show("returned", wake.init_cursor("rw","seat-b","s8", False))
    show("session_cursor", cur("rw","seat-b","s8"))
    show("wake_cursor", cur("rw","seat-b","s8", beacon=True))
    show("len", ln)
    show("held_token", tok)

elif CASE == "init_carried_only":
    room("rc", [{"id":"c1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"*10},
                {"id":"c2","ts":"2026-12-03T01:00:01Z","from":"x","text":"b"*10}])
    s = st_of("rc"); ln = s.st_size
    wcur("rc","seat-b",None, state(s.st_dev, s.st_ino, 40, "c1"))
    show("returned", wake.init_cursor("rc","seat-b","s7", False))
    show("session_cursor", cur("rc","seat-b","s7"))
    show("wake_cursor", cur("rc","seat-b","s7", beacon=True))
    show("len", ln)

elif CASE == "init_inherited_own":
    room("ri", [{"id":"i1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"*10}])
    s = st_of("ri")
    wcur("ri","seat-b",None, state(s.st_dev, s.st_ino, 0, None))
    show("returned", wake.init_cursor("ri","seat-b","s6", False, []))
    show("session_cursor", cur("ri","seat-b","s6"))

elif CASE == "init_native_join":
    room("rj", [{"id":"j1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"}])
    roster({"seat-b": {"joined":"2026-12-02T00:00:00Z","runtime_sessions":{"s1":{"joined_at":1796300000.0}}}})
    s = st_of("rj")
    show("returned", wake.init_cursor("rj","seat-b","s1", False, []))
    show("session_cursor", cur("rj","seat-b","s1"))
    show("len", s.st_size)
    show("joined_at", wake._joined_at("seat-b","s1"))

elif CASE == "init_fresh_end":
    room("rf", [{"id":"f1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"},
                {"id":"f2","ts":"2026-12-03T01:00:01Z","from":"x","text":"b"}])
    show("returned", wake.init_cursor("rf","seat-b","s5", False, []))
    show("session_cursor", cur("rf","seat-b","s5"))
    show("own_cursor", cur("rf","seat-b",None))

elif CASE == "furthest_highest":
    room("fx", [{"id":"x1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"},
                {"id":"x2","ts":"2026-12-03T01:00:01Z","from":"x","text":"b"}])
    s = st_of("fx"); ln = s.st_size
    a = os.path.basename(wcur("fx","seat-b","s1", state(s.st_dev, s.st_ino, 2, None)))
    b = os.path.basename(wcur("fx","seat-b","s2", state(s.st_dev, s.st_ino, 9, "x1")))
    got = wake._furthest("fx","seat-b",[a,b])
    show("furthest_off", None if got is None else got.get("off"))
    show("furthest_rid", None if got is None else got.get("rid"))
    show("len", ln)
    show("furthest_empty", wake._furthest("fx","seat-b",[]))

elif CASE == "carried_quiet":
    room("cq", [{"id":"q1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"}])
    s = st_of("cq"); ln = s.st_size
    at_end = os.path.basename(wcur("cq","seat-b","sA", state(s.st_dev, s.st_ino, ln, "q1")))
    before = os.path.basename(wcur("cq","seat-b","sB", state(s.st_dev, s.st_ino, 0, None)))
    show("at_end_quiet", wake.carried_quiet("cq","seat-b",[at_end]))
    show("before_quiet", wake.carried_quiet("cq","seat-b",[before]))
    show("empty_quiet", wake.carried_quiet("cq","seat-b",[]))

elif CASE == "quiet_since_join":
    roster({"seat-b": {"joined":"2026-12-02T00:00:00Z","runtime_sessions":{"s1":{"joined_at":1796300000.0}}}})
    room("qo", [{"id":"o1","ts":"2026-12-01T00:00:00Z","from":"x","text":"a"}])
    old = 1796300000 - 100
    os.utime(os.path.join(CHAT,"qo.jsonl"), (old, old))
    room("qn", [{"id":"n1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"}])
    show("old_quiet", wake.quiet_since_join("qo","seat-b","s1"))
    show("new_quiet", wake.quiet_since_join("qn","seat-b","s1"))
    room("dm-seat-c", [{"id":"d1","ts":"2026-12-01T00:00:00Z","from":"x","text":"a"}])
    os.utime(os.path.join(CHAT,"dm","dm-seat-c.jsonl"), (old, old))
    show("dm_quiet", wake.quiet_since_join("dm-seat-c","seat-b","s1"))

elif CASE == "born_after_join":
    roster({"seat-b": {"joined":"2026-12-02T00:00:00Z","runtime_sessions":{"s1":{"joined_at":1796300000.0}}}})
    room("ba", [{"id":"b1","ts":"2026-12-03T01:00:00Z","from":"x","text":"a"}])
    show("after", wake._born_after_join("ba","seat-b"))
    room("bb", [{"id":"b2","ts":"2026-11-01T00:00:00Z","from":"x","text":"a"}])
    show("before", wake._born_after_join("bb","seat-b"))

elif CASE == "room_of":
    import ctypes, struct
    class P:
        watched = True; watch_why = None; sealed = None
        def note(self, room): pass
        def lost(self): pass
        drain = staticmethod(lambda: None)
        def seal(self): pass
    p = P()
    rw = wake.RoomWatch(p)
    rw.libc = ctypes.CDLL(None, use_errno=True)
    os.makedirs(CHAT, exist_ok=True)
    rw.fd = rw.libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    root_wd = rw._watch(CHAT, "")
    IN_MOD = 0x2
    def ev(wd, name):
        b = name.encode() + b"\0"
        return struct.pack("iIII", wd, IN_MOD, 0, len(b)) + b
    dmwd = 4242
    rw.dirs[root_wd] = ""
    rw.dirs[dmwd] = wake.paths.DM_PREFIX
    data = ev(root_wd, "main.jsonl") + ev(root_wd, ".hidden.jsonl") + ev(root_wd, "notes.txt") + ev(dmwd, "seat-b.jsonl")
    show("rooms", rw._events(data))
    show("dm_prefix", wake.paths.DM_PREFIX)
    rw2 = wake.RoomWatch(p)
    rw2.libc = ctypes.CDLL(None, use_errno=True)
    rw2.fd = rw2.libc.inotify_init1(os.O_NONBLOCK | os.O_CLOEXEC)
    root2 = os.path.join(ROOT, "nodm")
    os.makedirs(root2, exist_ok=True)
    _home.bind(root2, root2, lambda k: (VALS.get(k, 0),))
    wd2 = rw2._watch(root2, "")
    rw2.dirs[wd2] = ""
    rw2.dm_wd = rw2._watch(os.path.join(root2, "dm"), wake.paths.DM_PREFIX)
    show("dm_wd_missing", rw2.dm_wd)
    os.makedirs(os.path.join(root2, "dm"), exist_ok=True)
    show("retry_rooms", rw2._events(ev(wd2, "dm")))
    show("dm_wd_after", "re-watched" if rw2.dm_wd is not None and rw2.dm_wd >= 0 else "still-missing")
    show("after_retry_room", rw2._events(ev(rw2.dm_wd, "seat-z.jsonl")))

print(json.dumps(out, sort_keys=True))
'''


def project(value):
    """Drop host-varying fields at any depth so a case records only what the behaviour decides."""
    if isinstance(value, dict):
        return {k: project(v) for k, v in value.items() if k not in HOST_FIELDS}
    if isinstance(value, list):
        return [project(v) for v in value]
    return value


def run_case(gen3, case):
    """Run one case in its own process against a fresh temp root; return the projected answer."""
    root = tempfile.mkdtemp(prefix="g3oracle-%s-" % case)
    try:
        env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", HOME=root)
        # -B: never write __pycache__ into the gen3 tree (it is outside the temp root). -I implies -E, which
        # would ignore PYTHONDONTWRITEBYTECODE, so the suppressor must be the flag itself, not the env.
        proc = subprocess.run([sys.executable, "-I", "-B", "-c", CHILD, root, gen3, case],
                              capture_output=True, text=True, env=env)
        if proc.returncode != 0:
            raise SystemExit("case %s failed in gen3:\n%s" % (case, proc.stderr.strip()[-1200:]))
        answers = json.loads(proc.stdout)
    finally:
        shutil.rmtree(root, ignore_errors=True)
    projected = {}
    for key, val in answers.items():
        projected[key] = "<dev>:<ino>:<start>" if key == "held_token" else project(val)
    return projected


def generate(gen3):
    """Run every case; return {case: {leaf, cite, expected}} in declared order."""
    out = {}
    for case, leaf, cite in CASES:
        out[case] = {"leaf": leaf, "cite": cite, "expected": run_case(gen3, case)}
    return out


# ---- parsing the committed inline table back out of wake_gen3_oracle.rs -------------------------------
#
# The `expected:` blocks are Rust `json!(...)` literals, which nest (objects of objects) and carry trailing
# commas — neither is valid JSON. This reads the macro form directly into a Python value: `json!(X)` and
# any other parenthesised group `(X)` both reduce to X, braces/brackets recurse, and commas are appended
# only BETWEEN siblings so a trailing comma simply drops. Strings (and their escapes) copy verbatim. It is
# deliberately strict: an unknown token, an unbalanced group, or trailing garbage raises, so a table shape
# change fails loudly instead of silently checking the wrong bytes.


def _skip_ws(s, i):
    while i < len(s) and s[i] in " \t\r\n":
        i += 1
    return i


def _json_string(s, i):
    """Copy a JSON string literal starting at s[i]=='"' verbatim; return (text, next_index)."""
    j = i + 1
    while j < len(s):
        if s[j] == "\\":
            j += 2
        elif s[j] == '"':
            return s[i:j + 1], j + 1
        else:
            j += 1
    raise SystemExit("unterminated string in json!() near %r" % s[i:i + 40])


def _read_value(s, i):
    """Read one value from s[i:]; return (python_value, next_index)."""
    i = _skip_ws(s, i)
    if i >= len(s):
        raise SystemExit("unexpected end of json!()")
    ch = s[i]
    if s.startswith("json!", i):
        i = _skip_ws(s, i + len("json!"))
        val, i = _read_value(s, i)          # the group after json!(...) is just a parenthesised value
        return val, i
    if ch == '"':
        text, i = _json_string(s, i)
        return json.loads(text), i
    if ch == "{":
        obj = {}
        i += 1
        while True:
            i = _skip_ws(s, i)
            if i >= len(s):
                raise SystemExit("unbalanced '{' in json!()")
            if s[i] == "}":
                return obj, i + 1
            if s[i] != '"':
                raise SystemExit("object key is not a string near %r" % s[i:i + 40])
            key_text, i = _json_string(s, i)
            key = json.loads(key_text)
            i = _skip_ws(s, i)
            if i >= len(s) or s[i] != ":":
                raise SystemExit("expected ':' after object key %r" % key)
            val, i = _read_value(s, i + 1)
            obj[key] = val
            i = _skip_ws(s, i)
            if i < len(s) and s[i] == ",":
                i += 1
            # else the loop top must read '}'
    if ch == "[":
        items = []
        i += 1
        while True:
            i = _skip_ws(s, i)
            if i >= len(s):
                raise SystemExit("unbalanced '[' in json!()")
            if s[i] == "]":
                return items, i + 1
            val, i = _read_value(s, i)
            items.append(val)
            i = _skip_ws(s, i)
            if i < len(s) and s[i] == ",":
                i += 1
    if ch == "(":
        val, i = _read_value(s, i + 1)
        i = _skip_ws(s, i)
        if i >= len(s) or s[i] != ")":
            raise SystemExit("expected ')' to close a parenthesised group")
        return val, i + 1
    # bareword: true / false / null / number
    j = i
    while j < len(s) and s[j] not in ",{}[]() \t\r\n":
        j += 1
    word = s[i:j]
    if word == "true":
        return True, j
    if word == "false":
        return False, j
    if word == "null":
        return None, j
    try:
        return json.loads(word), j
    except ValueError:
        raise SystemExit("unknown token %r in json!()" % word)


def parse_rust_table(path):
    """Extract {case: {leaf, cite, expected}} from the committed `wake_gen3_oracle.rs`."""
    with open(path, encoding="utf-8") as fh:
        src = fh.read()
    table = {}
    for block in re.finditer(r"OracleCase \{(.*?)\n        \},", src, re.S):
        body = block.group(1)
        case = re.search(r'case: "([^"]+)"', body).group(1)
        leaf = re.search(r'leaf: "([^"]+)"', body).group(1)
        cite = re.search(r'cite: "([^"]+)"', body).group(1)
        m = re.search(r"expected: json!", body)
        expected, end = _read_value(body, m.end())
        if body[end:].strip() and not body[end:].lstrip().startswith(","):
            raise SystemExit("unexpected text after expected json! in case %s" % case)
        table[case] = {"leaf": leaf, "cite": cite, "expected": expected}
    return table


def check(gen3, rust_path):
    """Re-run gen3 and compare to the committed table. Exit 1 on any drift, printing each case that moved."""
    fresh = generate(gen3)
    committed = parse_rust_table(rust_path)
    problems = []
    for case, _, _ in CASES:
        if case not in committed:
            problems.append("%s: missing from the committed table" % case)
            continue
        if fresh[case] != committed[case]:
            problems.append("%s: DRIFT\n  fresh:     %s\n  committed: %s"
                            % (case, json.dumps(fresh[case], sort_keys=True),
                               json.dumps(committed[case], sort_keys=True)))
    extra = set(committed) - {c for c, _, _ in CASES}
    if extra:
        problems.append("committed table carries cases the generator does not: %s" % sorted(extra))
    if problems:
        print("ORACLE DRIFT — the committed table is not what this gen3 run produces:")
        for p in problems:
            print("  " + p)
        return 1
    print("ORACLE OK: %d cases reproduced exactly by a fresh gen3 run" % len(CASES))
    return 0


def main(argv):
    ap = argparse.ArgumentParser(description="Generate or check the gen3 wake oracle by RUNNING gen3.")
    ap.add_argument("--gen3", required=True, help="a directory holding the gen3 `fleetd/` package")
    ap.add_argument("--out", help="write the oracle JSON here (default: stdout)")
    ap.add_argument("--check-rust", metavar="PATH",
                    help="re-run gen3 and check it reproduces the table in this .rs; exit 1 on drift")
    args = ap.parse_args(argv)
    if not os.path.isdir(os.path.join(args.gen3, "fleetd")):
        raise SystemExit("--gen3 %r does not hold a `fleetd/` package" % args.gen3)
    if args.check_rust:
        return check(args.gen3, args.check_rust)
    data = {"generator": "gen3 wake leaves @ %s" % GEN3_SHA, "cases": generate(args.gen3)}
    text = json.dumps(data, indent=1, sort_keys=True) + "\n"
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(text)
        print("wrote %s (%d cases)" % (args.out, len(CASES)), file=sys.stderr)
    else:
        sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
