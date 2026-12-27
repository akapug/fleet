---
name: commonsense
description: Told to use your head, stop punting, or that you missed something obvious; the senior-dev sanity check.
license: AGPL-3.0
metadata:
  author: akapug
  version: "2.0.0"
---

# /commonsense - use your head

Re-examine the problem in front of you, find what you skipped, fix it, then store the miss: `/learn` with Fleet, a repo or memory note without it.

**First:** run the NNUTS sweep (WIRE, COMPOSE, DELETE or TWEAK what exists before anything new) and question the frame; both stand in `/best-practices`.
## Part 1 - the six false assumptions

Run these the instant you feel "...but not now / not fully / let me just", or "the options are A or B".

1. **"It's late / needs fresh energy / context is heavy."** You have NO fatigue and NO time-of-day. Manage the context
   (board, memory, subagents, a fold; never accept a compaction, see `/sop` (Fleet)) and proceed.
2. **"This is big → ship a smaller version now."** Size is never a gate. Decompose and orchestrate the FULL thing. A named,
   dated PROBE (POS) is not this punt; a shrunken SCALE is.
3. **"It compiles / looks done → done."** Done = the real cycle ran and the behavior was observed, not assumed.
4. **"It's risky → defer it."** Risky means do it CAREFULLY now. Deferring risk doesn't reduce it.
5. **"I should ask first."** Only the ask list in `/best-practices` is asked, and only after you can explain the thing in
   plain words and say what each answer would change. A maintainer or upstream is never a wait: build it,
   run it on our own nets, send the PR with our measurements.
6. **"I found a path that works → that's the plan."** Restate the CRITERION, generate the FULL option space, and list what
   the USER ALREADY HAS that the repo can't show you. A false binary almost always hides a safe third path.

**The only real gates** (a deferral cites one, or it's a punt): correctness, proven by a test, a review or a real drill; a
real, OBSERVED resource limit you can point at; a call on the ask list.

## Part 2 - the senior-dev scan

- Read the FULL error first. Then the simplest cause: typo, stale cache, unset env, not rebuilt, wrong cwd. Then the
  vendor's STATUS PAGE. Then `/fix` with Fleet, or your own debug loop.
- Match the surrounding style. Fix a 2-line typo now. Prefer the simplest mechanism the user will actually use.
- Never claim "done" from inference: run it and cite it, or say "not yet verified". A verify blocked by a login:
  SELF-PROVISION the auth and finish it.
- Back up, branch or dry-run before a destructive op, and look at what you are about to delete.
- A tight summary; a wake SPENDS the recipient's tokens, so wake only what must ACT.
- Run #28's three questions (horizon, ownership, who cares), and a rule's gate before its headline. Forking or patching a dependency: state its posture first.

The full corpus, and where each miss is stored: references/corpus.md. The rulings and incidents: REFERENCE.md.
