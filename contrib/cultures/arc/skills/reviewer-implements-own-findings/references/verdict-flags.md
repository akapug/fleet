# reviewer-implements-own-findings: recording the verdict

Read this when you record a FIX, cite a meld outcome on a row, or the verb refuses your flags. SKILL.md keeps the steps and the hard rules.

## From SKILL.md: When findings keep arriving: citing the outcome on the row

Then cite the outcome on the matching row: `verdict --concur` or
`verdict --fix --patch-tip`. In fleet 0.1 `fab dispatch verdict` takes
`--concur|--fix`, `--measured|--inferred|--unverified`, `--patch-tip`,
`--finding`, `--reviewer-model`/`--reviewer-run` and `--author-model`; it takes
no `--meld`, `--approve`, `--source-clean`, `--diff-handoff` or exit-answer flag
(those spellings are refused), so a HOLD and a meld's outcome are said in the
room (`fleet chat meld say ROOM --marker HOLD`) and `fab train land --meld ROOM`
cites the room on the land. FIX findings stay inside the
bar only. A room name never substitutes for
the validated message receipt. The pair round
must be the one opened for that row, and the parties must be the row's sender
and reader. A cure author who differs from the sender cannot currently cite
that pair round on an author-to-reader re-send; a hold need
not carry a typed meld outcome. Do not claim such an outcome without accepted
citation. Only an AGREED meld both sides spoke in switches the spiral rung
off. See `fab dispatch --help` for the door's spellings.

## From SKILL.md: Protocol step 6: the verdict flags

   In fleet 0.1 `fab dispatch verdict` takes `--concur|--fix`, one of
   `--measured|--inferred|--unverified`, `--patch-tip <sha>`, `--finding <text>`
   (repeatable, and only on a `--fix`), `--reviewer-model` with `--reviewer-run`,
   `--author-model`, and the evidence. `--finding-count`, `--prior-relation`,
   `--diff-handoff`, `--diff-handoff-because`, `--meld`, `--approve`,
   `--design-finding` and `--source-clean` are refused by it. PATCH records `patch_tip` and
   `patch_author`, and `fab dispatch show <id>` prints both. The PATCH tip must
   descend from the reviewed tip. An INHERITED defect — the failing behaviour is main's own on
   the touched paths, not one the diff introduces — has no exit-answer flag on
   the verdict: its exit question belongs to the train read,
   `fab train read TIP --fix --worse-than-main PATH|--imperfect|--main-unknown
   --repro TEXT`, and the row's FIX is recorded with `--fix --patch-tip` as ever.
   If you cannot tell how main behaves, say so rather than stalling on a guess;
   the lander measures main.

## What counts as a MELD-DIFF cure

Only a validated typed receipt plus send/add proof that the FIX's first advancing direct child applies the diff counts as
cure confirmation and suppresses the T1 nudge. An unrelated child is an ordinary round. Prose alone, a historical row
without a receipt included, is no cure: an ordinary round and the T1 design nudge. Take the message id from the diff's own
post, not from the room name or the meld outcome.

## DESIGN findings and task refusals

A mechanical cure follows the row's PATCH or MELD-DIFF mode. A DESIGN finding
stays in the pair meld with its disposition; cite that discussion and any
unresolved finding in the verdict evidence, including when the same FIX carries
a mechanical cure. There is no design-finding flag, and recording evidence does
not settle the design disagreement. PATCH still names the committed cure with
`--patch-tip`; MELD-DIFF still cites the posted exact diff instead. Keep the
reviewed and cure SHAs immutable and preserve their authorship.

`--finding` files follow-up tasks; it is not a prerequisite for recording a
finding in evidence. If it refuses because the linked task is closed, follow
the verb's prescribed rewrite and record the FIX without `--finding`, retaining
each finding, its disposition and the pair-meld citation in the evidence. A
closed-task refusal neither erases the defect nor authorizes a bypass or new
tasks. Use supported successor tracking or reopening only within authorized
scope; when that authority is absent, report the concrete blocker and keep
unresolved findings visible in the pair meld and verdict evidence.
