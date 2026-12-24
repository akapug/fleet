"""Read trees, diffs and tests of the repository through ONE git process. Nothing is checked out, built or run."""
import collections, functools, math, os, re, subprocess

IDENT = re.compile(r'[A-Za-z_][A-Za-z0-9_]{3,}')
COMMON = set('self super crate test tests assert assert_eq unwrap expect format string String none None some Some true false return match else impl struct enum const static move where while loop break async await clone into from path Path json value with that this'.split())


class Repo:
    def __init__(self, root):
        env = dict(os.environ, GIT_CONFIG_GLOBAL='/dev/null')
        self.root, self.env = root, env
        self.p = subprocess.Popen(['git', '-C', root, 'cat-file', '--batch'], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)

    def obj(self, name):
        self.p.stdin.write(name.encode() + b'\n'); self.p.stdin.flush()
        head = self.p.stdout.readline().split()
        if len(head) != 3:
            return None, None, None
        data = self.p.stdout.read(int(head[2])); self.p.stdout.read(1)
        return head[0].decode(), head[1].decode(), data

    @functools.lru_cache(None)
    def tree(self, sha):
        out, data, i = [], self.obj(sha)[2], 0
        while i < len(data):
            j = data.index(b'\0', i); mode, name = data[i:j].split(b' ', 1)
            out.append((name.decode(errors='replace'), mode == b'40000', data[j + 1:j + 21].hex())); i = j + 21
        return out

    def files(self, commit, tops):
        """path -> blob under the named top folders."""
        out, st = {}, [('', self.obj(commit + '^{tree}')[0])]
        while st:
            pre, sha = st.pop()
            for name, is_dir, h in self.tree(sha):
                p = pre + name
                if is_dir:
                    if any(p.startswith(t) or t.startswith(p + '/') for t in tops) and not p.startswith('rust/vendor'):
                        st.append((p + '/', h))
                elif any(p.startswith(t) for t in tops):
                    out[p] = h
        return out

    def text(self, blob):
        return self.obj(blob)[2].decode(errors='replace')

    def diffs(self, pairs):
        """(old, new) -> list of (path, hunks), a hunk = (first new line, words in the hunk's heading, changed lines)."""
        out = {}
        for old, new in pairs:
            t = subprocess.run(['git', '-C', self.root, 'diff', '-U0', '--no-renames', '--no-ext-diff', old, new], env=self.env, capture_output=True, text=True, errors='replace').stdout
            fs = []
            for part in re.split(r'^diff --git ', t, flags=re.M)[1:]:
                m = re.match(r'a/(.*?) b/', part)
                hs = []
                for h in re.split(r'^@@ ', part, flags=re.M)[1:]:
                    hd, _, body = h.partition('\n')
                    n = re.match(r'-\S+ \+(\d+)(?:,(\d+))?', hd)
                    hs.append((int(n[1]), int(n[2] or 1), hd.split('@@', 1)[-1], [l[1:] for l in body.split('\n') if l[:1] in '+-']))
                fs.append((m[1], hs))
            out[old, new] = fs
        return out


def words(text):
    return [w for w in IDENT.findall(text) if w not in COMMON]


Test = collections.namedtuple('Test', 'crate target path name first last words')


@functools.lru_cache(None)
def tests_in(repo, blob, kind):
    """(name, first line, last line, words) of each test in one file."""
    t = repo.text(blob); ls = t.split('\n'); out = []
    if kind == 'rs':
        if '#[test' not in t and 'tokio::test' not in t:
            return ()
        at = [i for i, l in enumerate(ls) if re.match(r'\s*#\[(tokio::)?test\b', l)]
        for n, i in enumerate(at):
            j = next((k for k in range(i, min(i + 12, len(ls))) if re.search(r'\bfn \w+', ls[k])), None)
            if j is None:
                continue
            ind = len(ls[j]) - len(ls[j].lstrip())
            e = next((k for k in range(j + 1, min(j + 400, len(ls))) if ls[k].startswith(' ' * ind + '}') and ls[k].strip() in ('}', '},')), min(j + 60, len(ls) - 1))
            out.append((re.search(r'\bfn (\w+)', ls[j])[1], i + 1, e + 1, collections.Counter(words('\n'.join(ls[j:e + 1])))))
    elif kind == 'go':
        for i, l in enumerate(ls):
            m = re.match(r'func ((?:Test|Fuzz)\w+)\(', l)
            if m:
                e = next((k for k in range(i + 1, len(ls)) if ls[k].startswith('}')), len(ls) - 1)
                out.append((m[1], i + 1, e + 1, collections.Counter(words('\n'.join(ls[i:e + 1])))))
    elif kind == 'landunit':
        at = [(i, re.match(r'(\w+)\(\) [({]', l)) for i, l in enumerate(ls)]
        at = [(i, m[1]) for i, m in at if m]
        for n, (i, name) in enumerate(at):
            e = at[n + 1][0] if n + 1 < len(at) else len(ls)
            if name.endswith('_tests') or name.startswith('inline_'):
                out.append((name, i + 1, e, collections.Counter(words('\n'.join(ls[i:e])))))
        held = [False] * len(ls)                    # what stands outside the units is one more test
        for _, a, z, _ in out:
            held[a - 1:z] = [True] * (z - a + 1)
        loose = [l for l, h in zip(ls, held) if not h]
        if len(loose) > 300:
            out.append(('land-test-inline', 0, len(loose), collections.Counter(words('\n'.join(loose)))))
    elif kind == 'sh':
        out.append((None, 1, len(ls), collections.Counter(words(t))))
    return tuple(out)


@functools.lru_cache(None)
def rest_words(repo, blob):
    """Words of a whole test file: its helpers name what it drives."""
    return frozenset(words(repo.text(blob)))


def suite_tests(repo, commit):
    """All tests of one commit, each with the program that holds it; None as target = compiled into nothing we could find."""
    fs = repo.files(commit, ('rust/crates/', 'go/', 'scripts/land'))
    tests, crates, deps = [], set(), {}
    by = collections.defaultdict(dict)
    for p, b in fs.items():
        m = re.match(r'rust/crates/([^/]+)/(.*)', p)
        if m:
            by[m[1]][m[2]] = b
    for c, f in by.items():
        if 'Cargo.toml' not in f:
            continue
        crates.add(c)
        cargo = repo.text(f['Cargo.toml'])
        deps[c] = set(re.findall(r'^(fleetd-[a-z]+)\s*[.=]', cargo, re.M)) - {c}
        own = dict((b, a) for a, b in re.findall(r'\[\[test\]\]\s*name = "([^"]+)"\s*path = "tests/([^"]+)\.rs"', cargo))
        auto = 'autotests = false' not in cargo
        home = {}
        for s, name in own.items():
            if 'tests/%s.rs' % s in f:
                t = repo.text(f['tests/%s.rs' % s])
                for x in re.findall(r'#\[path\s*=\s*"([^"]+)\.rs"\]|^\s*(?:pub )?mod (\w+);', t, re.M):
                    home.setdefault((x[0] or x[1]).split('/')[-1], name)
                if 'suite_mods.rs' in t:
                    home['*'] = name
        for q, b in f.items():
            if not q.endswith('.rs'):
                continue
            if q.startswith('tests/'):
                stem = q[6:-3].split('/')[0]
                target = own.get(stem) or home.get(stem) or home.get('*') or (stem if auto else None)
            elif q.startswith('src/'):
                target = 'lib'
            else:
                continue
            for name, a, z, w in tests_in(repo, b, 'rs'):
                tests.append((Test(c, target, 'rust/crates/%s/%s' % (c, q), name, a, z, w), b))
    for p, b in fs.items():
        if p.startswith('go/') and p.endswith('_test.go'):
            d = p.rsplit('/', 1)[0]
            for name, a, z, w in tests_in(repo, b, 'go'):
                tests.append((Test('go', d, p, name, a, z, w), b))
        elif re.match(r'scripts/land(-[a-z-]+)?-test$|scripts/land-test-[a-z-]+$', p):
            if p == 'scripts/land-test' or p.startswith('scripts/land-test-'):
                for name, a, z, w in tests_in(repo, b, 'landunit'):
                    tests.append((Test('scripts', 'land-test', p, name, a, z, w), b))
            else:
                for _, a, z, w in tests_in(repo, b, 'sh'):
                    tests.append((Test('scripts', p.split('/')[-1], p, p.split('/')[-1], a, z, w), b))
    return tests, crates, deps, fs
