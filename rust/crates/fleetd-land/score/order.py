#!/usr/bin/env python3
"""Minutes until the catching test has RUN when a round runs every test, the likeliest first.

  python3 -I order.py --repo CLONE --data DATA.json.gz --out DIR [--sets bad,red] [--shard I/N] [--tree COMMIT]
  python3 -I order.py --tables ROWS.json...

A round = the judged change among N-1 ordinary landings of DATA, drawn --draws times. Each change ranks the tests; the
round runs them by the best rank any of its changes gives, each once, on --cores cores, one core a test. Counted from
the moment the programs are built. A test that crosses the line is waited for to its end. Nothing is built or run here."""
import argparse, collections, gzip, json, os, random, statistics, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import score as S

METHODS = ['ranked', 'ranked, short ones first', 'ranked and past in turn', 'past only', 'touched crates', 'chance']


def orders(change, P, past, c, own):
    o, mix, _, reds, _ = S.stand_in(change, P, past, c, own)
    short = sorted(range(len(P.T)), key=lambda i: (-mix[i] / max(P.run[i], 0.05) ** 0.5, i))
    old = sorted((i for i in range(len(P.T)) if reds[P.T[i].name]), key=lambda i: (-reds[P.T[i].name], i))
    return {'ranked': o, 'ranked, short ones first': short}, old


def reach(change, P):
    files = {p for p, _ in change}; touched = S.touched_crates(change, P)
    return {i for i, t in enumerate(P.T) if t.crate in touched or t.crate == 'go' and any(p.startswith(t.target + '/') for p in files) or t.crate == 'scripts' and any(p.startswith('scripts/land') for p in files)}


def ahead(rank_lists, hit, run):
    """Core-seconds before the first catching test starts when lists are read in turn, and that test's own length."""
    pos = [{t: r for r, t in enumerate(l)} for l in rank_lists[:1]]
    best = min((pos[0][h] for h in hit if h in pos[0]), default=len(rank_lists[0]))
    who = next((h for h in hit if pos[0].get(h) == best), None)
    for l in rank_lists[1:]:
        for r, t in enumerate(l[:best]):
            if t in hit:
                best, who = r, t; break
    seen = set()
    for l in rank_lists:
        seen.update(l[:best])
    return sum(run[t] for t in seen if t >= 0 and t not in hit), who


def tables(rows, cores):
    for g, name in (('bad had', 'bad landings, the test stood then'), ('bad new', 'bad landings, the test came with the cure'), ('bad blind', 'bad landings, the test was blind'), ('red', 'red tips stopped before main')):
        R = [r for r in rows if r['group'].startswith(g)]
        if not R:
            continue
        for n in sorted({int(k) for r in R for k in r['at']}):
            for k in cores:
                print('\n%s: %d, round of %d, %d cores' % (name, len(R), n, k))
                print('| order | half have run by, min | 9 of 10 by | within 1 min | all tests done |')
                for m in METHODS:
                    v = sorted(a / k / 60 + d / 60 for r in R for a, d in r['at'][str(n)][m]); w = statistics.median(r['whole'] for r in R)
                    print('| %s | %.1f | %.1f | %d %% | %.1f |' % (m, statistics.median(v), v[int(.9 * (len(v) - 1))], 100 * sum(x <= 1 for x in v) / len(v), w / k / 60))


def main():
    if sys.argv[1:2] == ['--tables']:
        return tables([r for f in sys.argv[2:] for r in json.load(open(f))], [int(x) for x in os.environ.get('CORES', '32,128').split(',')])
    ap = argparse.ArgumentParser()
    for f in ('--repo', '--data', '--out'):
        ap.add_argument(f, required=True)
    ap.add_argument('--sets', default='bad,red'); ap.add_argument('--shard', default='0/1'); ap.add_argument('--tree', required=True)
    ap.add_argument('--rounds', default='1,10,83'); ap.add_argument('--draws', type=int, default=5)
    a = ap.parse_args()
    data = json.load(gzip.open(a.data)); repo = S.Repo(a.repo); past = S.Past(data); truth = S.read_truth(); pools = collections.OrderedDict()

    def pool_of(commit):
        if commit not in pools:
            pools[commit] = S.Pool(repo, commit)
            if len(pools) > 2:
                pools.popitem(last=False)
        return pools[commit]
    M = S.Pool(repo, a.tree); others = []             # ordinary landings are ranked once, on one tree, and carried over by name
    for c in (c for c in data['causes'] if c['set'] == 'ord' and c['base']):
        ch = S.hunks(c['patch']); o, _ = orders(ch, M, past, c, True)
        others.append((c['tip'], {m: l for m, l in o.items()}, {M.T[i].crate + '|' + M.prog[i] for i in reach(ch, M)}))
    print('ordinary landings ranked', len(others), file=sys.stderr, flush=True)
    k, of = map(int, a.shard.split('/')); rows = []
    for c in [c for c in data['causes'] if c['set'] in a.sets.split(',') and c['base']][k::of]:
        bad, group, kind, note, own, P, hit, reason = S.judge(c, truth, repo, pool_of)
        if reason:
            continue
        ch = S.hunks(c['patch']); mine, old = orders(ch, P, past, c, own); touched = reach(ch, P)
        at = {(t.path, t.name): i for i, t in enumerate(P.T)}
        there = [at.get((t.path, t.name), -1 - i) for i, t in enumerate(M.T)]   # a test this tree lacks holds its rank and costs nothing
        first_at = {m: next(r for r, i in enumerate(l, 1) if i in hit) for m, l in mine.items()}
        whole = sum(P.run); rng = random.Random(bad); out = {}
        for n in [int(x) for x in a.rounds.split(',')]:
            out[n] = collections.defaultdict(list)
            for _ in range(a.draws if n > 1 else 1):
                part = rng.sample([o for o in others if o[0] != c['tip']], n - 1)
                for m in mine:
                    lists = [mine[m]] + [[there[i] for i in o[1][m][:first_at[m]]] for o in part]
                    x, who = ahead(lists, hit, P.run); out[n][m].append((x, P.run[who]))
                    if m == 'ranked':
                        x, who = ahead(lists + [old], hit, P.run); out[n]['ranked and past in turn'].append((x, P.run[who]))
                h = min(hit, key=lambda i: P.run[i]); rest = whole - sum(P.run[i] for i in old); red = [i for i in old if i in hit]
                x = sum(P.run[i] for i in old[:old.index(red[0])]) if red else whole - rest + rng.random() * rest
                out[n]['past only'].append((x, P.run[red[0] if red else h]))
                progs = set().union(*(o[2] for o in part)) if part else set()
                U = {i for i in range(len(P.T)) if i in touched or P.T[i].crate + '|' + P.prog[i] in progs}; u = sum(P.run[i] for i in U); first = hit & U
                # several catching tests: the first of them in a random order
                draw = lambda hs: min(rng.random() for _ in hs)
                out[n]['touched crates'].append((draw(first) * u if first else u + draw(hit) * (whole - u), P.run[h]))
                out[n]['chance'].append((draw(hit) * whole, P.run[h]))
        rows.append(dict(id=bad, group=group, note=note, whole=whole, at={n: dict(v) for n, v in out.items()}))
        print(len(rows), bad, group, {m: round(v[0][0]) for m, v in out[max(out)].items()}, file=sys.stderr, flush=True)
    os.makedirs(a.out, exist_ok=True); json.dump(rows, open(a.out + '/rows.json', 'w'))


if __name__ == '__main__':
    main()
