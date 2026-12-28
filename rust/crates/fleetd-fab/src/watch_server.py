# The node's end of the watch channel: `CALL <id> <base64 {script,args,timeout}>` in, `REPLY <id> <rc> <b64 out> <b64 err>` out,
# each call a bash of its own, answered as it ends. Sent over the ssh that opens the channel: a node needs python3, no fab program.
import base64, json, os, signal, subprocess, sys, threading

env = dict(os.environ)
home = env.pop("FABD_LOGIN_HOME")
env.pop("FAB_HOT_BASE", None)
env["HOME"] = home
lock, spawning, running = threading.Lock(), threading.Lock(), set()
b64 = lambda b: base64.b64encode(b).decode()


def say(line):
    with lock:
        try:
            print(line, flush=True)
        except BrokenPipeError:
            pass


def run(ident, call):
    with spawning:
        p = subprocess.Popen(["bash", "-s", "--"] + call["args"], cwd=home, env=env, start_new_session=True,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        running.add(p)
    try:
        out, err = p.communicate(call["script"].encode(), min(call["timeout"], 86400))
        rc = p.returncode if p.returncode >= 0 else 255
    except subprocess.TimeoutExpired:
        os.killpg(p.pid, signal.SIGKILL)
        out, err = p.communicate()
        rc = "timeout"
    running.discard(p)
    if max(len(out), len(err)) > 4 << 20:
        rc, out, err = 256, b"", b"watch output exceeded the capture limit"
    say("REPLY %s %s %s %s" % (ident, rc, b64(out), b64(err)))


say("WATCHING calls-v1")
for line in sys.stdin:
    word = line.split()
    if len(word) == 3 and word[0] == "CALL":
        threading.Thread(target=run, args=(int(word[1]), json.loads(base64.b64decode(word[2]))), daemon=True).start()
# The line is gone: nobody reads an answer, so no call runs on beside the next line's.
spawning.acquire()
for p in list(running):
    try:
        os.killpg(p.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
