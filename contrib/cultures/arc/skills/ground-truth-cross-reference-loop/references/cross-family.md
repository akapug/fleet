# Another family's eyes: dispatch, verdict fields, budget

Read this when you run xrev, xdiag, xprop, xverify or `/com`. The moves and the hard rules are in SKILL.md.

## Who

- Name the **author family** in every request. A Claude seat that reviews a change Codex wrote does not send it to Codex.
  An unknown author is not a pass: mark `CROSS_FAMILY DEGRADED: author family unknown`, confidence reduced.
- Check that the account can run the model before you spend a turn. "Not supported with this account" means the wrong
  tier, not that the model is gone: use an account that has it, then another family's live seat, then the degraded mark.
- A reader that dies midway: wait about seven minutes, take the best reader left, and write on the artifact who reviewed it
  instead and why, confidence reduced.
- State a security property as a fact about the code: "every outbound call goes through G; no other path opens a socket",
  not "no bypass". Decisions, blockers and evidence still show, and work that is not defensive is never called defensive.
- A long question goes in a file, with a short message that points to it.
- No reviewer seat free is never a blocker: the ladder in `reviewer-implements-own-findings` (Fleet).

## Inside one turn (`/com`)

Send the same focused brief to at least one other family (the duo is Claude and Codex), then synthesize. For several turns
with live seats, Fleet: `fleet chat meld invite <peers> "<topic>" --blind`; without it, the shared channel your seats already use.

```bash
codex exec --cd "$PWD" -s read-only --skip-git-repo-check --ephemeral \
  --model <model> -o "$answer_file" "$(cat "$brief_file")" </dev/null
```

Read only the `-o "$answer_file"` file; stdout is an event log. No `COM_RECORD` or receipt wrapper unless the caller asks.

## The verdict

Structured, never prose alone:

- `verdict`: APPROVE, REFUTE, LAND-WITH-FIX or CONFIRM_RESOLVED.
- `findings[]`: target, evidence (`file:line` or a live probe), severity.
- `rigor=<angel|oracle|panel|skipped>`, `basins=author:<family> vs eyes:<families>`, `confidence=<high|normal|reduced>`, and
  `budget_reason` when it was not full.
- On a code review, `reviewed_author`: who wrote the code. The sender of the message is the reviewer, so credit is lost
  when this is unset.

Two closing rules, each from a live miss:

- **"Applied" is not applied.** The reviewer checks the artifact again, per item, not in a batch. The author's last read of
  a reviewer's cure is a delta read that names the cure's author — with Fleet:
  `fab train read <tip> --author <cure author> --by <lane author> --scope delta --base <cure parent>`; without it:
  `git diff <cure parent>..<tip>` with both authors kept on the record.
- **A restart, consensus, persistence or recovery fix** names the product invariant it proves and the check that fails on
  the old build. A test of a helper field does not approve a deploy.

## Depth and budget

- **angel**: one refuter, terse, hints only; the default when budget binds. **oracle**: a full review with advice.
  **forge**: co-author. With room to spend, three to five votes or readers with different angles.
- Read `fleet burn` (Fleet) when the junction is costly or a quota is near — without it, your provider's usage page. Make the cost fit; keep the move.
- A skipped pass and a smaller pass are both lost rigor, and both are said out loud.
- When the owner caps a resource, say which checks you merge and how before you go on.
- A reader that stopped on its usage limit: ask again on a healthy account. Never drop the review or ask the owner to refill.

## Who calls which

`/build`, `/fix` and `reviewer-implements-own-findings` are Fleet skill names; without Fleet read them as the moment they name.

`/build` before a non-trivial slice lands: xrev. `/fix` that does not converge, or a path somebody else wrote: xdiag. `/refine`
or a design fork: xprop. "Green, fixed, deployed" on load-bearing work: xverify, on the real state. When the refuter has
the context to patch what it found, it does (`reviewer-implements-own-findings`).
