---
name: generalize
description: A fix or rule should cover its whole class, or the process feels like too much; lift it a level or cut it.
license: AGPL-3.0
---

# /generalize: from the instance to its class

One instance is evidence about a class. Name the class and act on it, in one of four directions:

- **(a) Lift a failure.** At a second instance of a bug class, stop fixing instances — cure the one door every instance
  passes through, so a *different* instance is caught too; the instances become evidence, never separate fixes.
- **(b) Lift a cost.** A process that cost more than it saved becomes a **rebalance**: relax or remove the class of rules
  that produced it. Deleting one refusal leaves its siblings taxing the next lane. Incidents add rules; nothing else removes them.
- **(c) Lift a local fix into the product.** Our boxes and seats are an extreme test user of fleet and fab, never a fork.
  A hand cleanup, a node tweak or a local policy shows what the product lacks: ship the mechanism for every user, with
  rules and thresholds as settings with named defaults (`fleet settings`). Keep only our facts (catalog rows, overrides).
- **(d) Look across unlike problems (MBMS).** Before building a narrow cure for the trigger at hand, look across unlike
  problems for the shape they share: name the shape, the unlike problems it covers, the one change, and what it deletes.
  One task and nothing deleted = look wider first. Small cures of a live fault still go first and at once; the wider look
  never holds them.

## The test every rule must pass

1. **A block protects something outside the blocked agent's own turn.** A mistake that stays inside the turn and costs
   nobody else is a note. One that reaches any of these is not private, even when the rule looks like a self-check:
   - the shared trunk;
   - another LIVE seat's lane, lease or inbox (an arrested seat, resting, deaf, held or walled, is not that: its rows are
     routed at once and a notice is left);
   - the owner's gates: money, public push or release, account login;
   - provider safety: secrets and credentials kept out of transcripts;
   - the owner's attention: a wrong claim he has to catch, with a count;
   - a **measured** repeat harm: an incident that happened, with a count.
2. **Its reason generalizes past this one case.** State the harm one level up and refuse only the acts that cause it;
   everything else becomes a note or nothing.

A rule **goes** when its harm stays inside the agent's own turn, when another check already gates the same thing, when most
of its refusals hit legitimate work (the retry is the same command with a flag typed to pass, or the work goes on
unchanged after the wait), or when it forces bite-size ceremony on a jam.

Default to the agent's freedom: a rule is paid for on every call it reads. Measure friction (refusals, wasted rounds,
tokens, wall time) against harm prevented. A rule nobody can show has prevented anything is a cost.

## Jam first; bureaucracy for hard seams

The rebalance to reach for first: a build big enough to stall in
small steps is a JAM. One meld, one integration lane, big commits, gated on the tests the diff selects (whole only when it
reaches shared core) with no new red on main, the real acceptance run, co-review in the same meld, one land by the rule in
`/build`. Keep per-slice reads, a meld per finding and adversarial rounds for many seams touching, or small changes that
must be exactly right.

## Steps

1. **Name the instance** in one sentence with its measurement: what fired, what it cost, what it prevented.
2. **Name the class.** (a) Which property would have caught this and its siblings? (b) Which family of rules made this
   cost? (c) Which product mechanism would have done this for any user, and which of its rules are literals today?
   (d) Which unlike problems share this shape, what one change covers them, and what goes away?
3. **Sweep for siblings.** `git grep` the refusal's shape, not the one string; list every member with file:line. One
   member found means you probably searched for the instance.
4. **Measure each member**: fires in 7 days, the share that was legitimate work, the harm prevented, who it protects.
   Sources: `fleet friction --days 7`, the ledgers, chat logs, transcripts (recipe: REFERENCE.md). Mark each figure
   MEASURED, TRACED or INFERRED.
5. **Decide per member**, the measurement beside the verdict:
   - **ADD** (a): a guard for the class, unproven until it has failed: plant a violation (it must refuse) and point it at
     legitimate code (it must pass). A live failure gets the self-healing loop in `/fix` step 5. Bind it at the earliest link where
     the wrong branch was avoidable, then replay the instance to show it arrives first (`/learn`, law zero).
   - **KEEP**: it protects someone else and its refusals are mostly real.
   - **RELAX**: a one-line note, and the command proceeds; or a threshold moves to a measured default. Keep the record the
     rule was for; drop the stop.
   - **REMOVE**: with its setting, docs and tests. Defaulting it off is not a removal.
   - **LIFT** (c): the mechanism in the product, our values in catalog rows or overrides, then the local copy retired, no
     side-by-side. The hand fix that found it is evidence, not the cure.
   - **UNIFY** (d): one change covering the named unlike problems, with what it replaces deleted in the same lane.
6. **Act now**, in the same lane. Caps and thresholds become settings with named defaults, never literals. Update tests that pinned the old refusal; never
   delete a test of a collective protection. The measured why goes in each commit message.
7. **Capture the law**: one store entry or skill line for the class. Flag every close KEEP, so the owner can overrule it.

## Guardrails on the rebalance

- **Curing has an end.** A lane lands when it turns main no redder; one more cure needs a regression or an open door.
- **Scale rigor to stakes:** internal tooling with a cheap rollback does not earn an irreversible change's review.
- **Reviewer family is information, not a gate.** Do not argue it again here.

## Output

```text
GENERALIZE: <instance> -> <class> (direction a|b|c|d)
members: <n> swept (<file:line>, ...)
| gate | file:line | fires/7d | legit share | protects | verdict |
acted: <commits>  captured: <store id or skill line>
close KEEPs: <gate: why it was close>
```
