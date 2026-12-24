"""cases_table.py FILE: the lines of all runs of run_cases.sh (engine, a tab, the CASE line): a case a row, an engine a column, the oldest first."""
import sys
engines, cases = [], {}
for line in open(sys.argv[1]):
    sha, _, said = line.rstrip("\n").partition("\t")
    parts = said.split(" | ")
    if sha.startswith("#") or not said.startswith("CASE "): continue
    if sha not in engines: engines.append(sha)
    of = cases.setdefault(parts[0][5:].split(".")[0], {"what": parts[1].removeprefix("planted: ")})
    of.setdefault(sha, []).append(parts[-1].split(" (")[0])
word = lambda all_: "-" if not all_ else all_[0] if len(set(all_)) == 1 else f"{all_.count('WRONG')} of {len(all_)} WRONG"
print("| case | planted | " + " | ".join(s[:10] for s in engines) + " |\n|---|---|" + "---|" * len(engines))
for c in sorted(cases, key=lambda c: (int("".join(x for x in c if x.isdigit())), c)):
    print(f"| {c} | {cases[c]['what']} | " + " | ".join(word(cases[c].get(s)) for s in engines) + " |")
