"""Runs every test of the toy for real, on the tree this file lies in: prints "NAME ok" or "NAME red", one a line.
tests/cases.json says which files a test reads. Rust files are built by rustc, shell files sourced by bash, Python run."""
import collections, json, os, re, runpy, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
os.chdir(HERE)
CASES = json.load(open("tests/cases.json"))
NAME = re.compile(r"^(?:pub const )?([KX]\d+)(?:: u64)? ?=", re.M)
FILES = sorted({f for c in CASES for f in c["files"]})
RED = 10**6


def names(path):
    return NAME.findall(open(path).read())


def rust(paths):
    """One program that prints the largest value of each file; it does not build when a name is defined twice."""
    lines = []
    for i, p in enumerate(paths):
        lines.append(f"#[path = {json.dumps(os.path.join(HERE, p))}] mod f{i};")
    lines.append("fn main() {")
    for i, p in enumerate(paths):
        lines.append(f'println!("{{}}", [{", ".join(f"f{i}::{n}" for n in names(p))}].iter().max().unwrap());')
    lines.append("}")
    with tempfile.TemporaryDirectory() as d:
        open(d + "/all.rs", "w").write("\n".join(lines))
        built = subprocess.run(["rustc", "--edition", "2021", "-A", "warnings", d + "/all.rs", "-o", d + "/all"], capture_output=True, text=True)
        if built.returncode:
            sys.stderr.write(built.stderr[:3000])
            print("DOES NOT BUILD")
            sys.exit(1)
        return dict(zip(paths, map(int, subprocess.run([d + "/all"], capture_output=True, text=True, check=True).stdout.split())))


def script(path):
    found = names(path)
    if max(collections.Counter(found).values()) > 1:
        return RED
    if path.endswith(".py"):
        ran = runpy.run_path(path)
        return max(ran[n] for n in found)
    out = subprocess.run(["bash", "-c", '. "$0"; for n in "$@"; do echo "${!n}"; done', os.path.join(HERE, path), *found], capture_output=True, text=True, check=True)
    return max(map(int, out.stdout.split()))


tops = rust([f for f in FILES if f.endswith(".rs")]) if any(f.endswith(".rs") for f in FILES) else {}
tops.update({f: script(f) for f in FILES if not f.endswith(".rs")})
for c in CASES:
    got = [tops[f] for f in c["files"]]
    print(c["name"], "ok" if (sum(got) if c["sum"] else max(got)) <= c["limit"] else "red")
