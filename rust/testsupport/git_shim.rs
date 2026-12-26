//! A `git` a test puts first on PATH: it answers everything but dies on the door's reads of a file at a
//! commit — `cat-file --batch-command`'s `contents <commit>:<path>` asks — until the count in
//! `FLEET_LAND_FAIL_READS` is spent. Every other call goes to the real git `FLEET_LAND_REAL_GIT` names.

pub const SHIM: &str = r#"#!/usr/bin/env python3
import os, re, select, sys, subprocess

REAL = os.environ["FLEET_LAND_REAL_GIT"]
FAIL = os.environ["FLEET_LAND_FAIL_READS"]
args = sys.argv[1:]
if "--batch-command" not in " ".join(args):
    os.execv(REAL, [REAL] + args)

child = subprocess.Popen([REAL] + args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
pat = re.compile(rb"^contents [0-9a-f]{40,64}:")

def fail():
    try:
        left = int(open(FAIL).read().strip())
    except (OSError, ValueError):
        return False
    if left <= 0:
        return False
    with open(FAIL, "w") as f:
        f.write(str(left - 1))
    return True

ibuf = b""
listen = [sys.stdin.fileno(), child.stdout.fileno()]
while listen:
    ready, _, _ = select.select(listen, [], [])
    if sys.stdin.fileno() in ready:
        got = os.read(sys.stdin.fileno(), 65536)
        if got:
            ibuf += got
            while b"\n" in ibuf:
                line, ibuf = ibuf.split(b"\n", 1)
                line += b"\n"
                if pat.match(line) and fail():
                    child.kill()
                    os._exit(1)
                view = memoryview(line)
                while view:
                    view = view[os.write(child.stdin.fileno(), view):]
        else:
            if ibuf:
                view = memoryview(ibuf)
                while view:
                    view = view[os.write(child.stdin.fileno(), view):]
                ibuf = b""
            try:
                child.stdin.close()
            except OSError:
                pass
            listen.remove(sys.stdin.fileno())
    if child.stdout.fileno() in ready:
        got = os.read(child.stdout.fileno(), 65536)
        if not got:
            sys.exit(child.wait())
        sys.stdout.buffer.write(got)
        sys.stdout.buffer.flush()
"#;
