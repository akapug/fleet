# /generalize reference: evidence and recipe

## Why this skill exists

Incidents add rules, and nothing else removes them. Without periodic
rebalancing, small fixes accumulate multiple review rounds, redundant flags,
and stop blocks that cost more than they protect.

## Worked example: the first pass is always too timid

In a typical deregulation pass, Round 1 relaxes obvious friction (raising a
too-tight character cap, turning a missing-flag refusal into a note, removing a
duplicate gate) while keeping the top blockers as "close" because each protects
someone.

Round 2 asks the harder question: route work at the real collision point
instead of halting it. A protection that something else already provides is a
duplicate, not a KEEP:

- **Keep** collective protections: secrets and credentials out of transcripts,
  the shared trunk gate, another live seat's lane/lease/inbox, owner money and
  release gates, and shared-box capacity guards.
- **Relax or remove** rules whose harm stays inside one turn, whose check is
  already enforced downstream (for example by a live beacon or a round cap), or
  where most refusals hit legitimate work and the retry merely types a flag to
  pass.
- Replace fixed constants that bite real workloads with settings sized to the
  measured worst case.

## Measurement recipe

1. **Friction ledger.** `fleet friction --days 7` counts refusals per guard
   that report to it (stop-guard, argv-guard, suite-guard and the commit
   guards). Not every door reports, so this is a floor.
2. **Transcripts.** Every refusal a seat met is a tool result in its session
   transcript. Scan the window's transcripts once, keep each tool result
   whose head carries a refusal marker (REFUSED, BLOCKED, "Stop hook
   feedback"), pair it with the command that produced it, and cluster by the
   refusal's first line with ids and numbers masked. Drop results of
   commands that only read code (`git grep`, `sed -n`, `cat`), or a grep for
   a refusal string counts as a refusal. Parse in Python; never run an
   unanchored `grep -o '.{0,N}'` over single-line transcript files.
3. **Ledgers and chat logs.** Automated notices are counted in the day's chat
   log.
4. **Legitimate share.** Sample each cluster. A refusal whose next call is
   the same command with a flag added, a reason shortened or a value typed
   only to pass is legitimate work stalled. A refusal whose next call
   changes what the work does is a harm prevented.
5. **Mark every figure.** MEASURED (counted), TRACED (followed through
   code), INFERRED (judged from a sample).

## Two laws to remember

- A guard is unproven until it has failed: plant a violation (it must refuse),
  then point it at legitimate code (it must pass).
- Rigor scales to stakes: internal tooling with a cheap rollback does not earn
  an irreversible change's review depth.

## Direction (c): lift local fixes into the product

When a hand cleanup, disk-cushion tweak, or inline shell threshold fixes a
real failure on one machine, lift the mechanism into the product with named
settings and defaults rather than leaving a local script that drifts.

## Install

Use the host's installed skill mechanism to install this skill directory. Do
not create symlinks into a guessed global hub. Verify that the target harness
can discover the skill and its adjacent references before using it.
