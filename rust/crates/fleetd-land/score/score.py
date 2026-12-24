#!/usr/bin/env python3
"""The score of the chooser: is the test that caught a bad landing among the chosen, at a budget of core-seconds a change?

  python3 -I score.py --repo CLONE --data DATA.json.gz [--record DIR] [--chooser CMD] [--out DIR] [--budgets 55,549,2000]

DATA holds the landings with their patches and trees, and the past reds: causes, events, flakes. --record: per-test lists of functions run (coverage job).
--chooser CMD joins the real chooser: CMD reads one JSON a line {id, base, tip, changed_files, budget_core_s, price} and answers
one line {"tests": [{"program": "crate::target", "test": "name"}]}. Read only; builds and runs nothing.
"""
import argparse, collections, glob, gzip, json, math, os, random, re, shlex, subprocess, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from repo import Repo, rest_words, suite_tests, words

HERE = os.path.dirname(os.path.abspath(__file__))
PRICES = json.load(open(HERE + '/prices.json'))
MIX = json.load(open(HERE + '/stand-in.json'))


def hunks(patch):
    fs = []
    for part in re.split(r'^diff --git ', patch, flags=re.M)[1:]:
        m = re.match(r'a/(.*?) b/', part)
        if not m:
            continue
        hs = []
        for h in re.split(r'^@@ ', part, flags=re.M)[1:]:
            hd, _, body = h.partition('\n')
            n = re.match(r'-(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))?', hd)
            if n:
                hs.append((int(n[3]), int(n[4] or 1), hd.split('@@', 1)[-1], [l[1:] for l in body.split('\n') if l[:1] in ('+', '-')]))
        fs.append((m[1], hs))
    return fs


class Pool:
    """The tests of one tree, with prices and an index of their words."""
    def __init__(self, repo, commit):
        T, self.crates, deps, self.files = suite_tests(repo, commit)
        self.T = [t for t, _ in T]
        self.prog = ['%s::%s' % (t.crate, t.target) for t in self.T]
        n = collections.Counter(self.prog)
        self.run = [self.program_run(p) / n[p] for p in self.prog]
        lines = collections.Counter()
        for t, p in zip(self.T, self.prog):
            lines[p] += t.last - t.first + 1
        for i, (t, p) in enumerate(zip(self.T, self.prog)):   # a script's units differ widely: price by length
            if t.crate == 'scripts':
                self.run[i] = self.program_run(p) * (t.last - t.first + 1) / lines[p]
        self.rest = [rest_words(repo, b) if '/tests/' in t.path else frozenset() for t, b in T]
        self.df = collections.Counter(w for t in self.T for w in t.words)
        N = len(self.T)
        self.idf = {w: math.log(1 + N / c) for w, c in self.df.items()}
        self.norm = [math.sqrt(sum(self.idf[w] ** 2 for w in t.words)) + 1 for t in self.T]
        self.up = collections.defaultdict(set)      # crate -> crates that build on it, all levels
        rev = collections.defaultdict(set)
        for c, ds in deps.items():
            for d in ds:
                rev[d].add(c)
        for c in self.crates:
            st = [c]
            while st:
                for r in rev[st.pop()]:
                    if r not in self.up[c]:
                        self.up[c].add(r); st.append(r)
        self.nprog = collections.Counter(p.split('::')[0] for p in set(self.prog))
        self.at = collections.defaultdict(list)
        for i, t in enumerate(self.T):
            self.at[t.name].append(i)

    def program_run(self, p):
        c = p.split('::')[0]
        return PRICES['run'].get(p, PRICES['run_other'].get(c, PRICES['run_default']))

    def build(self, p, touched):
        """(price of the program itself, the libraries it needs that the change made stale)."""
        c = p.split('::')[0]
        if c in ('go', 'scripts'):
            return PRICES['build_' + c], frozenset()
        stale = set(touched) | {u for t in touched for u in self.up[t]}
        if c not in stale:
            return 0.0, frozenset()                 # nothing under it changed: the kept program stands
        libs = {l for l in stale if l == c and not p.endswith('::lib') or l != c and c in self.up[l]}
        return PRICES['program'].get(c, PRICES['program_default']) / self.nprog[c] * PRICES['program_cpu_factor'], frozenset(libs)


def touched_crates(change, pool):
    out = set()
    for p, _ in change:
        m = re.match(r'rust/crates/([^/]+)/', p)
        if m and m[1] in pool.crates:
            out.add(m[1])
    return out


def greedy(order, pool, touched, budget, with_build):
    """Take tests in this order while they fit; a program and a library are paid once."""
    left, progs, libs, out = budget, set(), set(), []
    memo = {}
    for i in order:
        p = pool.prog[i]; cost = pool.run[i]
        if with_build and p not in progs:
            if p not in memo:
                memo[p] = pool.build(p, touched)
            b, need = memo[p]
            cost += b + sum(PRICES['lib'].get(l, PRICES['lib_default']) * PRICES['lib_cpu_factor'] for l in need - libs)
        if cost > left:
            if left < 0.02:
                break
            continue
        left -= cost; out.append(i)
        if with_build and p not in progs:
            progs.add(p); libs |= memo[p][1]
    return out, budget - left


def chance(order, pool, touched, budget, with_build, hit, rng, tries):
    n = 0
    order = list(order)
    if not any(i in hit for i in order):
        return 0.0
    if not with_build:                              # share of the cost that fits
        tot = sum(pool.run[i] for i in order)
        if tot <= budget:
            return 1.0
    for _ in range(tries):
        rng.shuffle(order)
        left, progs, libs = budget, set(), set()
        for i in order:
            p = pool.prog[i]; cost = pool.run[i]
            if with_build and p not in progs:
                b, need = pool.build(p, touched)
                cost += b + sum(PRICES['lib'].get(l, PRICES['lib_default']) * PRICES['lib_cpu_factor'] for l in need - libs)
            if cost > left:
                if with_build and left > 1:
                    continue
                break
            left -= cost
            if with_build:
                progs.add(p)
                libs |= pool.build(p, touched)[1]
            if i in hit:
                n += 1; break
    return n / tries


def key(test_id):
    a = test_id.split('::')
    return a[-1]


class Past:
    def __init__(self, data):
        flaky = {key(f['id']) for f in data['flakes']}
        self.ev = sorted((e['at'], e['lane'], e['tip'], {key(i) for i in e['ids']} - flaky, set(e['files'])) for e in data['events'])

    def before(self, at, lane, files):
        """test name -> (reds, reds of changes that touched one of these files)"""
        n, like = collections.Counter(), collections.Counter()
        for t, l, tip, ids, fs in self.ev:
            if t >= at:
                break
            if lane and l == lane:
                continue
            for i in ids:
                n[i] += 1
                if fs & files:
                    like[i] += 1
        return n, like


def text_scores(change, pool, own_tree):
    D = collections.Counter()
    for path, hs in change:
        for w in words(path.replace('/', ' ').replace('.', ' ')):
            D[w] += 1
        if path.endswith(('.lock', '.jsonl')) or path.startswith(('ledger/', 'export/')):
            continue
        for _, _, head, ls in hs:
            D.update(w for w in words(head) for _ in (0, 1))
            for l in ls:
                D.update(words(l[:400]))
    W = {w: (1 + math.log(c)) * pool.idf[w] ** 2 for w, c in D.items() if w in pool.idf}
    edited = {}
    if own_tree:
        for path, hs in change:
            edited[path] = [(a, a + n) for a, n, _, _ in hs]
    post = collections.defaultdict(float)
    out = []
    for i, t in enumerate(pool.T):
        s = sum(W[w] for w in t.words if w in W) / pool.norm[i]
        r = pool.rest[i]
        e = 0
        if t.path in edited:
            e = 2 if any(a <= t.last and b >= t.first for a, b in edited[t.path]) else 1
        out.append((s, e, r))
    # the helpers of a test's file count a little, once per file
    seen = {}
    for i, (s, e, r) in enumerate(out):
        k = id(r)
        if k not in seen:
            seen[k] = sum(W[w] for w in r if w in W) / (math.sqrt(sum(pool.idf.get(w, 0) ** 2 for w in r)) + 1) if r else 0.0
    m = max((s for s, _, _ in out), default=1) or 1
    mr = max(seen.values(), default=1) or 1
    return [s / m for s, _, _ in out], [e for _, e, _ in out], [seen[id(r)] / mr for _, _, r in out]


class Record:
    """Functions each test runs, by name, from one coverage run of the workspace."""
    def __init__(self, folder, repo, commit):
        sys.path.insert(0, folder)
        import ask
        self.ask, self.by, self.crates, self.n = ask, collections.defaultdict(set), set(), 0
        fs = repo.files(commit, ('rust/crates/',)); items = {}
        for f in glob.glob(folder + '/all-*.json.gz') + glob.glob(folder + '/guard-*.json.gz'):
            o = json.load(gzip.open(f)); names = []
            for p, s, e in o['fns']:
                if p not in items:
                    items[p] = ask.Items(repo.text(fs[p])) if p in fs else None
                it = items[p].at(s) if items[p] else None
                names.append((p, it[1]) if it else None)
            if '/all-' in f:
                self.crates.add('%s::%s' % (o['crate'], o['target']))
            for t, r in o['tests'].items():
                self.n += 1
                for i in r['ran']:
                    if names[i]:
                        self.by[names[i]].add(('%s::%s' % (o['crate'], o['target']), t.split('::')[-1]))
        self.byname = collections.defaultdict(set)
        for (p, n), ts in self.by.items():
            self.byname[p.split('/')[2], n.split('::')[-1]] |= ts

    def scores(self, changed, pool):
        """changed: (path, function) pairs. A test counts more when few tests run that function."""
        s = collections.Counter(); seen = 0
        for p, n in changed:
            ts = self.by.get((p, n)) or self.byname.get((p.split('/')[2], n.split('::')[-1]), ()) if p.startswith('rust/crates/') else ()
            seen += bool(ts)
            for t in ts:
                s[t] += 1 / math.log(2 + len(ts))
        return [s.get((pool.prog[i], t.name), 0.0) for i, t in enumerate(pool.T)], seen


def changed_functions(rec, repo, cause):
    out = set()
    for path, hs in hunks(cause['patch']):
        if not path.endswith('.rs') or '/tests/' in path:
            continue
        for ref, side in ((cause['base'], 0), (cause['tip'], 1)):
            blob = repo.files(ref, (path,)).get(path)
            if not blob:
                continue
            I = rec.ask.Items(repo.text(blob))
            for a, n, head, ls in hs:
                if side == 0:
                    m = re.findall(r'fn (\w+)', head)
                    out.update((path, x) for x in m)
                    continue
                for l in range(a, a + max(n, 1)):
                    it = I.at(l)
                    if it and it[0] == 'fn':
                        out.add((path, it[1]))
    return out


def read_truth():
    rows = [l.rstrip('\n').split('\t') for l in open(HERE + '/bad-landings.tsv') if not l.startswith('#')]
    return {r[1]: r for r in rows}


def judge(c, truth, repo, pool_of):
    """Which tests of which tree catch this landing: (id, group, kind, note, the tree is the change's own, pool, tests, or why none)."""
    if c['set'] == 'bad':
        kind, bad, cure, path, want, form, then, note = truth[c['name']]
        if form != 'test':
            return bad, 'bad ' + form, kind, note, False, None, set(), {'check': 'a rule catches it, not a test: ' + want, 'none': 'nothing catches it'}[form]
        own, group = then == 'had', 'bad ' + then
        P = pool_of(c['tip'] if own else c['cure']); hit = set()
        if want.startswith('@'):
            for i, t in enumerate(P.T):
                if path == '-' or t.path == path:
                    body = '\n'.join(repo.text(P.files[t.path]).split('\n')[t.first - 1:t.last])
                    if any(x in body for x in want[1:].split('|')):
                        hit.add(i)
        else:
            rx = [re.compile('^' + re.escape(x).replace(r'\*', '.*') + '$') for x in want.split('|')]
            hit = {i for i, t in enumerate(P.T) if t.path == path and any(r.match(t.name) for r in rx)}
    else:
        bad, kind, note, own = c['tip'][:10], ','.join(sorted({t['kind'] for t in c['tests']})), '', True
        group = 'red ' + ('product' if 'prod' in kind else 'other')
        P = pool_of(c['tip'])
        hit = {i for t in c['tests'] for i in P.at.get(key(t['id']), ()) if P.T[i].crate == t['crate'] or not t['crate']}
    return bad, group, kind, note, own, P, hit, '' if hit else 'catching test not found in the tree'


def stand_in(change, P, past, c, own):
    """The chooser of the first table: words of the change against words of the test, then touch, then the test's past."""
    files = {p for p, _ in change}; touched = touched_crates(change, P)
    sim, edited, helper = text_scores(change, P, own)
    reds, like = past.before(c['at'], c['lane'], files)
    up = {u for t in touched for u in P.up[t]}
    mix = [MIX['text'] * sim[i] + MIX['helpers'] * helper[i] + MIX['edited'] * (edited[i] == 2) + MIX['edited_file'] * (edited[i] == 1) + MIX['same_file'] * (t.path in files)
           + MIX['crate'] * (t.crate in touched) + MIX['dependent'] * (t.crate in up)
           + MIX['past'] * min(1, math.log1p(reds[t.name]) / 2) + MIX['past_like'] * min(1, math.log1p(like[t.name]))
           for i, t in enumerate(P.T)]
    return sorted(range(len(P.T)), key=lambda i: (-mix[i], i)), mix, edited, reds, up


def main():
    if sys.argv[1:2] == ['--tables']:                # join the shards: --tables ROWS.json...
        rows = [r for f in sys.argv[2:] for r in json.load(open(f))]
        keys = list(dict.fromkeys(k for r in rows for k in r.get('got', {})))
        return tables(rows, list(dict.fromkeys(k.split('|')[0] for k in keys)), sorted({float(k.split('|')[2]) for k in keys}))
    ap = argparse.ArgumentParser()
    ap.add_argument('--repo', required=True); ap.add_argument('--data', required=True); ap.add_argument('--record'); ap.add_argument('--record-at')
    ap.add_argument('--chooser'); ap.add_argument('--out', required=True); ap.add_argument('--budgets', default='55,549,2000')
    ap.add_argument('--sets', default='bad,red'); ap.add_argument('--shard', default='0/1')
    a = ap.parse_args()
    budgets = [float(x) for x in a.budgets.split(',')]
    data = json.load(gzip.open(a.data)); repo = Repo(a.repo); past = Past(data)
    rec = Record(a.record, repo, a.record_at) if a.record else None
    truth = {}
    for l in open(HERE + '/bad-landings.tsv'):
        if not l.startswith('#'):
            r = l.rstrip('\n').split('\t'); truth[r[1]] = r
    methods = ['touched crates', 'past only', 'chance', 'stand-in'] + (['functions run', 'functions + stand-in'] if rec else []) + (['chooser'] if a.chooser else [])
    rows, misses = [], []
    pools = collections.OrderedDict()

    def pool_of(commit):
        if commit not in pools:
            pools[commit] = Pool(repo, commit)
            if len(pools) > 3:
                pools.popitem(last=False)
        return pools[commit]
    cases = [c for c in data['causes'] if c['set'] == 'bad' and 'bad' in a.sets] + [c for c in data['causes'] if c['set'] == 'red' and c['base'] and 'red' in a.sets]
    k, of = map(int, a.shard.split('/')); cases = cases[k::of]
    for n, c in enumerate(cases):
        change = hunks(c['patch']); files = {p for p, _ in change}
        bad, group, kind, note, own, P, hit, reason = judge(c, truth, repo, pool_of)
        if reason:
            rows.append(dict(id=bad, group=group, kind=kind, note=note, reason=reason)); continue
        touched = touched_crates(change, P)
        order, mix, edited, reds, up = stand_in(change, P, past, c, own)
        allt = range(len(P.T))
        orders = {'stand-in': order,
                  'past only': sorted((i for i in allt if reds[P.T[i].name]), key=lambda i: (-reds[P.T[i].name], i)),
                  'touched crates': [i for i in allt if P.T[i].crate in touched or (P.T[i].crate == 'go' and any(p.startswith(P.T[i].target + '/') for p in files)) or (P.T[i].crate == 'scripts' and any(p.startswith('scripts/land') for p in files))],
                  'chance': list(allt)}
        ran = None
        if rec:
            ch = changed_functions(rec, repo, c); fs, ran = rec.scores(ch, P)
            orders['functions run'] = sorted((i for i in allt if fs[i] or edited[i] == 2), key=lambda i: (-(edited[i] == 2), -fs[i], i))
            top = max(fs) or 1
            orders['functions + stand-in'] = sorted(allt, key=lambda i: (-(mix[i] + MIX['functions'] * fs[i] / top), i))
        rng = random.Random(1223)
        row = dict(id=bad, group=group, kind=kind, note=note, tests=len(P.T), files=len(files), crates=sorted(touched), catch=sorted({'%s::%s' % (P.prog[i], P.T[i].name) for i in hit})[:3], got={}, rank={}, price={})
        for m, o in orders.items():
            row['rank'][m] = next((r for r, i in enumerate(o, 1) if i in hit), None) if m not in ('chance', 'touched crates') else (len(o) if set(o) & hit else None)
        if rec:
            row['functions'] = [len(ch), ran]; row['asked'] = len(orders['functions run'])
        t_all = orders['touched crates']
        row['price']['touched crates run'] = round(sum(P.run[i] for i in t_all), 1)
        for wb in (0, 1):
            for b in budgets:
                for m, o in orders.items():
                    if m in ('chance', 'touched crates'):
                        v = chance(o, P, touched, b, wb, hit, rng, 30)
                    else:
                        got, used = greedy(o, P, touched, b, wb); v = 1.0 if set(got) & hit else 0.0
                        row['price']['%s %d %d' % (m, wb, b)] = [len(got), round(used, 1)]
                    row['got']['%s|%d|%d' % (m, wb, b)] = v
                if a.chooser:
                    q = json.dumps(dict(id=bad, base=c['base'], tip=c['tip'], pool=c['tip'] if own else c['cure'], changed_files=sorted(files), budget_core_s=b, price=['run', 'build and run'][wb]))
                    r = json.loads(subprocess.run(shlex.split(a.chooser), input=q + '\n', capture_output=True, text=True, check=True).stdout.splitlines()[-1])
                    names = {(x['program'], x['test'].split('::')[-1]) for x in r['tests']}
                    row['got']['chooser|%d|%d' % (wb, b)] = 1.0 if any((P.prog[i], P.T[i].name) in names for i in hit) else 0.0
        i = min(hit, key=lambda i: orders['stand-in'].index(i)) if len(hit) < 50 else next(i for i in orders['stand-in'] if i in hit)
        bp, bl = P.build(P.prog[i], touched)
        row['catch_price'] = [round(P.run[i], 2), round(bp + sum(PRICES['lib'].get(l, PRICES['lib_default']) * PRICES['lib_cpu_factor'] for l in bl), 0)]
        row['catch_touch'] = 'edited by the change' if edited[i] else 'touched crate' if P.T[i].crate in touched else 'dependent crate' if P.T[i].crate in up else 'no link by crate'
        rows.append(row)
        print(n, len(cases), bad, group, row['rank'], file=sys.stderr, flush=True)
    os.makedirs(a.out, exist_ok=True)
    json.dump(rows, open(a.out + '/rows.json', 'w'), indent=1)
    tables(rows, methods, budgets)


def tables(rows, methods, budgets):
    groups = ['bad had', 'bad new', 'bad blind', 'red product', 'red other']
    for g in groups:
        R = [r for r in rows if r['group'] == g and 'got' in r]
        if not R:
            continue
        print('\n%s: %d judged, %d more not found' % (g, len(R), sum(r['group'] == g and 'got' not in r for r in rows)))
        print('| method | ' + ' | '.join('%s %d' % (['run', 'build+run'][wb], b) for wb in (0, 1) for b in budgets) + ' |')
        for m in methods:
            print('| %s | ' % m + ' | '.join('%.1f' % sum(r['got'].get('%s|%d|%d' % (m, wb, b), 0) for r in R) for wb in (0, 1) for b in budgets) + ' |')
    print('\nnot a test:', collections.Counter(r['group'] for r in rows if r['group'] in ('bad check', 'bad none')))


if __name__ == '__main__':
    main()
