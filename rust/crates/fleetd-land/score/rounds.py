#!/usr/bin/env python3
"""What a round costs when one head is built and the chosen tests of all its changes run on it once.
python3 -I rounds.py --repo CLONE --data DATA.json.gz [--every N]. Ordinary landings of DATA (200 drawn since 12-17), stand-in chooser."""
import argparse, os, sys, json, gzip, statistics
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import score as S
ap = argparse.ArgumentParser(); ap.add_argument('--repo', required=True); ap.add_argument('--data', required=True); ap.add_argument('--tree', default='main'); ap.add_argument('--every', type=int, default=1)
ap.add_argument('--budgets', default='10,55,549'); ap.add_argument('--rounds', default='1,10,33,83,200')
a = ap.parse_args(); data = json.load(gzip.open(a.data)); repo = S.Repo(a.repo); P = S.Pool(repo, a.tree); past = S.Past(data)
L = sorted((c for c in data['causes'] if c['set'] == 'ord' and c['base']), key=lambda c: c['at'])[::a.every]
whole = sum(P.run); progs = set(P.prog); print('changes', len(L), 'tests', len(P.T), 'all tests once, core-s', round(whole), 'programs', len(progs))
order = []
for c in L:
    ch = S.hunks(c['patch']); t = S.touched_crates(ch, P); o = S.stand_in(ch, P, past, c, True)[0]; order.append((t, o))
for b in [float(x) for x in a.budgets.split(',')]:
    chosen = [(t, S.greedy(o, P, t, b, False)[0]) for t, o in order]
    for n in [int(x) for x in a.rounds.split(',')]:
        if n > len(L):
            continue
        run, build, np_ = [], [], []
        for i in range(0, len(L) - n + 1, max(1, n // 2)):
            part = chosen[i:i + n]; tests = set().union(*(set(x) for _, x in part)); touched = set().union(*(t for t, _ in part))
            run.append(sum(P.run[j] for j in tests)); cost = 0; libs = set(); ps = {P.prog[j] for j in tests}
            for p in ps:
                x, need = P.build(p, touched); cost += x; libs |= need
            build.append(cost + sum(S.PRICES['lib'].get(l, S.PRICES['lib_default']) * S.PRICES['lib_cpu_factor'] for l in libs)); np_.append(len(ps))
        m = statistics.median
        print('budget %4d  round of %3d: chosen tests %6.1f core-s a change (%3d %% of all tests\' time), build %6.1f a change, programs %d' % (b, n, m(run) / n, 100 * m(run) / whole, m(build) / n, m(np_)))
