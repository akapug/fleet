---
name: fix
description: Something broke, regressed or needs debugging; the repair loop that keeps a fix from making it worse.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.4.0"
---

# /fix - repair without regressing

`/fix` is `/build` in the repair basin. A fix that ships on a guess, claims green without proof, or leaves the old path
reachable is a NEW bug. A symptom continues earlier work that
failed or was lost.

**First:** run the NNUTS sweep (WIRE, COMPOSE, DELETE or TWEAK what exists before anything new) and question the frame; both stand in `/best-practices`.

## 0. Fan out the cheap angles first

Before you run or wait on anything slow, start at least three of these side by side, and keep them going while the slow probe runs:

- **Read** the suspect code and its callers yourself.
- **History:** what changed since it last worked (`git log -p` on the files, `cv search` for the last good session).
- **Upstream:** search for a known bug in the runtime or library you run; cite it with the version that fixes it.
- **Another family:** ask a different model to attack the suspect, not to confirm it.
- **Cheapest probe:** the one check that could kill the hypothesis in minutes (a red test: alone, on your commit and on main).

Report what each angle ruled out, not only what the slow probe found.

## Opening move: three things before you change code

**A LIVE FAILURE of unknown cause owes FULL ILLUMINATION first**: a complete, cited map of EVERY mechanism that could
produce the symptom, never the first plausible one. Then act once. Relief that restores normal work (BNW) goes on beside
the map; record it with its undo and never call it the fix. A reshape of known shape is not a diagnosis: read the cone and cut.

1. **OBSERVE the real symptom.** Reproduce it or read the actual error, whole, and quote it.
2. **READ THE HISTORY** before the current code: `git log --oneline -- <file>`, `git blame`, `git log -S "<symbol>"`,
   chat and store, then `git reflog` and `git stash list` for unmerged work. An a2a symptom is REGRESSED until proven
   novel, and a landed fix may not be live: references/opening.md.
3. **STATE ONE HYPOTHESIS**: "X is broken because Y; if so, Z will be true." Kill or prove Y with the cheapest
   discriminating probe before an expensive live cycle. No edit before a named hypothesis.

## The fix loop

1. **Name the bug CLASS** (#10) and search for it; ask "what stopped FIRING?", not only "what is wrong with this line".
2. **Trace to the OWNER layer** (#15), not the last renderer, adapter or error site.
3. **ONE hypothesis per attempt** (#17). A failed one PIVOTS to a new cause category, never a re-tuned guess. Cut to the
   final shape (`/build`) and name what the fix deletes.
4. **VERIFY against the REAL symptom** (verify the verifier, `/build`): it goes broken to working on real, non-empty
   input, by a second method, evidence quoted. A test that passed suspiciously fast is a suspect. Checking a GUARD or HOOK:
   use a CLEAN shell (`env -i PATH="$PATH" HOME="$HOME" bash -c '<probe>'`, never `env -u` with a glob), or a leaked
   kill-switch reads as a false PASS.
5. **Prove the cure; keep a test only for what would hurt.** Show red before green by Fab job number (`fab test --patch FILE`
   runs a test that stays out of the tree). Commit a test (extending an existing one first) only for money, logins, secrets,
   lost data, refusals, reverts, releases, or a fault that reached people. Retire the old path in the SAME change. A LIVE failure
   gets a self-healing loop instead: a scheduled probe applies the remedy you ran by hand, re-probes until GREEN, and
   pages the owner once when it does not hold.
6. **Challenge what the fix breaks or misses** (#14). A reversible fix LANDS FIRST and this read follows it (the land rule,
   `/build`). Several seats on one fix share ONE meld.
7. **Backfill the already-affected.** Repair what the bug already hit: reversible state now, unprompted; destructive or
   outward repair goes with the fix as a proposal.

Each step in full, with its incidents: references/loop.md. Thoughts that mean STOP: references/red-flags.md.

## Done means done
Symptom reproduced→resolved (evidence quoted) · history read · class named · owner-layer diff · what should have
caught it now does · live re-probe GREEN (a landed fix is not a healed system) · old path retired · evidence recorded.
If agents worked around the bug, report the friction tax removed (steps x times per day).

Not converging, or you want another family on it: `ground-truth-cross-reference-loop`. A lesson: `/learn`.
