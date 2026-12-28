---
name: build
description: Starting any non-trivial build, fix or change; the work loop, when to decide, and how to verify and land.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /build - keep the team on track

**First:** run the NNUTS sweep and question the frame; both stand in `/best-practices` #25.
The per-turn reflexes (`fleet reflex`) are this skill's digest; reload it before large work.

## The loop (every slice of work, in order)

**Specify -> Plan -> Refine -> Implement -> Test/verify -> Review -> QA (log lessons, reassess, next).**
- **Building is the cheap part; the last 20% is the cost.**
  Spend caution on duplication and on the last 20%, never on the act of building: a fork a prototype answers faster than
  a discussion gets the prototype.
- **Research is ordered:** web and prior art first for anything new, then local primitives, memory and code, then a
  cross-family refutation. Minutes beside the build, never a phase it waits on.
- **Refine** (`/refine`) settles an open shape, one fork per round, against a working v1 where one answers the fork.
- **QA** (`/dogfood`) closes the slice: use the built thing on real work, in staging or on a node:
  working seats run only promoted releases, never unreleased code under the fleet.

## The land rule

LAND FIRST, READ AFTER, for every change. A tip lands on its own green push-tests verdict (no new red), with the keeper's whole-suite run and auto-revert behind it. Money, logins, deletions and migrations land too, onto the owner's Work list (TAKE OUT or KEEP), and a second family is asked at once. It reads within land.read.deadline_s and fixes what it finds as a child commit; a finding without its fix blocks nothing. READ FIRST (`fleet land read SHA` by another family) is left for two cases: a change to the landing door itself (its list of dangers, checks, the owner's list and buttons), and a change whose author asks (`--read-first`), as when, once live, it would by itself do what no press can take back. A project set to dangers_mode read_first keeps waiting. LANDING IS NOT DOING, and the four that stay his are kept narrow: money is new spending, not our running plans; logins are typing his password or opening an account in his name; a public push or release beyond his standing gos is the first of its kind; and deleting what cannot come back is the only copy of something a person made. Those stay the owner's call. Break-glass for an urgent blocker skips the queue, never a gate. The way in is the one your guide or order names. A migration with a tested down path LANDS FIRST, on its green push-tests; its refute read is asked at push, and the release mint that carries it waits for that read.

## While you build

- **Every stop-point runs through `/best-practices`**: advance the next real atom of the full outcome this turn, or name
  each blocked item and why. An idle teammate's next slice is your first atom.
- **Decide, don't ask, and don't punt.** What may be asked: `/best-practices`, the ask list. Size, risk and hour are
  never a gate: `/commonsense`.
- **Final shape, not smallest diff.** Picture the finished files and owners, cut straight to that, and name what your
  change deletes. If it deletes nothing, ask whether you built beside the thing: references/final-shape.md.
- **No hardcodes:** `/best-practices` #11.
- **Snapshots on your branch, one bar at main.** Commit every state, and push it when the repository has a remote; only the merge must turn main no redder.
- **Author != reviewer.** A non-trivial change gets a fresh-context, non-author reader who hunts the rule it breaks; in a
  meld the peer IS that reader. How a review and its cure run, and who reads when nobody can:
  `/reviewer-implements-own-findings`. No reviewer is never a blocker.
- **Toy first, then live at once.** A toy that can say no answers in 30 min total; then one seat live at once, switched on, rollback named first. No toy or no answer: live anyway, unless rollback cannot undo it. Never ask it taste, looks or days. Toys: references/toys.md. Precondition: a recorded command (`systemctl --user cat <unit>`).
- **Verify the verifier.** A tool's PASS/green/done is suspect until a second method confirms it saw the
  real, non-empty input and checked the right artifact.
- **Prebug before commit:** run your type checker or linter on each edited file, then the crate's tests.
- **No stale docs.** Refresh the doc the slice touched in the same slice; planning and historical docs keep their record. Before you land, write in the commit: ran: <the command a user would run>, saw: <what it said>.
- A failed fix changes its cause category and a failure that can recur gets a loop, not prose: `/fix`.

## When it applies

- Writing a brief, asking for a read, or an hourly bottleneck comment: references/briefs.md.
- Tuning, or a brief for exploratory work: references/exploratory-and-bench.md. A tapped-out performance target changes
  hands: references/xfam-bench-handoff.md.
- A prompt that starts with `+task`, `+do`, `+fix`, `+clue` or `+coach`: references/plus-commands.md.
- Reflexes, hooks, chat surfaces, wakes and reload triggers: references/index.md.
- A lesson worth keeping: `/learn`. Sources that disagree: `ground-truth-cross-reference-loop`.
