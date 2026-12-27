---
name: reviewer-implements-own-findings
description: Reviewing another seat's diff and you found a bug; cure it yourself (PATCH) or post the exact diff.
license: AGPL-3.0
metadata:
  author: akapug
  version: "2.1.0"
---

# Reviewer implements own findings

**This is the review procedure, not an exception to it.** A reviewer of EITHER model family who read the diff, found the
bug and can state the fix owns the first bounded cure. The row's **REVIEW FIX MODE** says who applies it, whichever family
integrates:

- **PATCH**: you commit the cure.
- **MELD-DIFF**: you post the exact unified diff, with a hunk and a changed line, in the pair meld, and the author applies
  it. Prose or a file:line recipe is no cure.

Never turn hot context into a vague, cold handoff.

## Plan together; own the combined result

Plan together, split the work, read and patch each other's work, and ship when both agree no further patch is needed.
Keep the families in balance.

- Before you split work, one task-local meld agrees the premise, invariants, acceptance checks, who owns the combined
  artifact and who verifies the seams. Reuse its context across repair rounds.
- Either family may plan, build or refute. Author and reviewer are roles for one patch, not for a family.
- Detail stays in the meld; the fleet room gets decisions, blockers and pointers.
- **The exit:** both agree that no further patch is needed on the exact composed tip. Record a disagreement; never call it
  consensus. A later patch needs new agreement and a read of what it touches. Changed-surface checks and the land gate
  still apply.
- One agreement, on the exact commit that merges into main. Construction snapshots are not submissions: read one when
  asked, and do not ask for each to be agreed again.
- The exit closes the REVIEW. When to land is the land rule in `/build`: only a change that is read first waits for it. A release
  needs both, and the existing release authority.

## MECHANICAL or DESIGN: this split decides everything

- **MECHANICAL**: a wrong condition, an off-by-one, a missing guard, a stale name, an unhandled pole, a test that asserts
  nothing. You know the cure: follow REVIEW FIX MODE. The exact-diff form is for blocking findings on hard seams
  (`review_policy.fresh_read_doors`); a nit is one line of prose the author may take or leave.
- **DESIGN**: the shape, contract or abstraction is wrong, or two subsystems disagree about who owns a fact. **Take it to a
  meld.** One side's patch would leave the disagreement unrecorded.

A FIX can carry both: cure the mechanical part in its mode, record each DESIGN finding and its disposition in the pair
meld, and cite that in the evidence. A committed cure is never held back for a design finding.

Cure it yourself when all hold: a concrete file, function, behaviour or command; a fix bounded and local to the finding;
a scoped check you can run or cite; no change to broad architecture, public contracts or ownership; and it is not your own
review or checking logic.

## When findings keep arriving: agree the BAR

A review starts in the pair's room (`/meld`); a seat that cannot join gets the BAR in its brief. The room agrees the bar,
not a patch: the closed list of blocking harms (all else is a note), the closed set of falsifier classes the next read may
use, each open finding's disposition (cured-in-patch, inside-bar, note, refuted, or `none` when none is open), and the
exact tip both will judge. Research a candidate finding on the row only after that. Close with one line in your last `[DONE]`:

```
MELD OUTCOME: AGREED|SPLIT|RESEARCH | BAR: <harms> | FALSIFIERS: <class>; ... | FINDINGS: <id>=<disposition>; ... | TIP: <full sha or design or project/N> | NEXT: <next action>
```

A code verdict cites the full SHA; `design` or `project/N` is only for design agreement, and a disposition that names a
row needs it open in the same story. What a verdict can cite: references/verdict-flags.md.

## Protocol

1. Record severity, mechanism, affected files and the cure. Make the split above.
2. Read REVIEW FIX MODE in the row's full brief or CLI receipt; later reviews on the chain inherit it. A row without one is
   PATCH, unless its own words make it read-only. Never infer it from a family.
3. **PATCH: commit off the EXACT reviewed tip, in a tree that shares the repo's objects.** Push only to a `review/*` branch
   your brief names, never the lane or main. In a room claimed for the cure, reset it to that tip. With no room, make one
   on a durable work directory (not a small RAM-backed `/tmp`):

   ```bash
   fab work clone <repo> <work>/wt -- --shared
   git -C <work>/wt checkout --detach <reviewed-tip>
   # edit, then commit in <work>/wt
   git -C <repo> fetch --no-write-fetch-head <work>/wt <your-commit-sha>
   ```

   Clone ownership, the leak guard and what never to do in the shared checkout: references/patch-clone.md.
4. **MELD-DIFF: do not commit the cure.** Post the diff against the reviewed tip with one `[MELD e:N]` marker for this
   round. That post's message id goes in the FIX's evidence; a room name does not count. The author applies it in one step
   and verifies the composed tip.
5. Run or cite the changed-surface check, then record the FIX. Use `fab test --isolated-home` with an absolute `--repo` at the
   clone and the project's configured test command:

   ```bash
   # PATCH
   fab dispatch verdict ROW TIP --fix --measured --finding "FINDING" --patch-tip CURE_SHA "EVIDENCE"
   # MELD-DIFF: cite the diff's message id in EVIDENCE.
   fab dispatch verdict ROW TIP --fix --measured --finding "FINDING" "EVIDENCE"
   ```

   `--finding` files a follow-up task. If a closed task makes it refuse, record the FIX without it and keep every finding
   in the evidence. All flags, and a defect main already has: references/verdict-flags.md.
6. **PATCH: agree on the cure, record the FIX with `--patch-tip`, then adopt.** The lane owner or integrator takes that
   exact tip in a composition commit that keeps both SHAs and authors. Never amend, rebase or cherry-pick away a submitted SHA.
   **MELD-DIFF**: the author commits your exact diff and sends that first direct child for confirmation, not a new round.
   Without a validated receipt it is an ordinary round.
7. **A cure is closed by someone who did not write THAT CURE**, normally the original author, and it carries red-before-green
   proof by Fab job number (`fab test --patch FILE` runs a test that stays out of the tree; commit a test only for a danger
   listed in `/tdd`). On a REVERSIBLE lane, agreement on the composed mechanical cure is enough.
   On a SAFETY DOOR, the reviewer that wrote the cure reads the WHOLE composed tip and records it, and the lane lands on
   the author's agreement. The door list, a non-mechanical cure and the delta read: references/re-read.md.

## When no reviewer seat can take it

No reviewer is NEVER a blocker. First a fresh-context strong-model read. ONE approval-tier read by a non-author for prod, a
migration, a deletion of state outside git (data, records, a live setting's history), money, credentials, a kill, a
public push or a safety door. Deleting code in a lane needs no higher tier: git keeps it.
Record a model run with `--reviewer-model <model> --reviewer-run <run id>`. Read references/ladder.md before you pick.

Equal trees and warm continuations: references/run-bounds.md. Known pitfalls: references/pitfalls.md. Done means:
references/success-criteria.md. Several families on one question: `ground-truth-cross-reference-loop`. Integration: `/devops`;
credit the actual authors on the row and in the pair room, never in the commit.
