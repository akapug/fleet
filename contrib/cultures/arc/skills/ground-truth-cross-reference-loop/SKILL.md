---
name: ground-truth-cross-reference-loop
description: Sources disagree, a claim needs checking, debugging is stuck, or you want another model family to attack it.
license: AGPL-3.0
metadata:
  author: akapug
  version: "2.0.0"
---

# Ground truth: ask the sources that do not share your blind spot

Establish what is true before anyone builds on it. The output is a cited verdict, never a file dump. Three commands
lead here: `/xchk` (one cited pass over a claim), `/com` (several families answer one brief inside a turn) and `/x` (Fleet's name for another family at a quality-critical point). One procedure serves all three.

## When

- A claim others will build on: "already handled", "the canonical route", "the mechanism proves the outcome"; a stale or
  regression question about a doc, a behaviour or a measurement.
- Sources disagree, or agents agree and nobody checked an independent source.
- Debugging repeats without converging, the same error returns in consecutive experiments, or the failure has no known class.
- A change to a substrate, API, runtime, wire format, persistence, identity or replay, or a next experiment that costs
  real build, deploy or review time.
- Before a non-trivial land, on a design, or on "it is green / fixed / deployed": the family moves below.

Skip it when one cheap deterministic check, or one source that is the whole truth (a typo, an import), settles the fact:
run that check and cite it.

## The sweep

Open every source that applies at once, never in turns: a slow probe is a reason to start the others. Read the cheapest
answers first. A source counts only with a citation or its no-hit word.

| source | what counts | no hit |
|---|---|---|
| docs | official docs, specs, API references, prior art on the web | `NO_DOCS_APPLICABLE` and why |
| local | project docs, plans, PRD, QA evidence, memory | `NO_LOCAL_HIT`, `NO_PRIOR_MATCH` |
| code | the owner implementation at `file:line`, not comments or wrappers | `NOT_IN_CODE` |
| history | `git log`, `git blame`, release notes: the introducing or last commit, sha and date | `NO_HISTORY` |
| chat and live state | with Fleet: `fleet chat read` or a `pending` row id, `fleet who`, `fab work list`; without it: your chat log, task list and open claims; never terminal state | `NO_CHAT_RECORD` |
| another family | it attacks the premise (below) | `CROSS_FAMILY DEGRADED: reason` |
| cheapest probe | a grep, unit repro, API call or live check that could disprove the next step | say why none exists |

**Strong confidence** needs three aligned sources, or one authoritative source plus a direct falsifying probe. One source
is reduced confidence, and no load-bearing claim lands on one weak source. An answer you do not have: say why, and run
the check or mark the gap. If a source that would settle the claim was out of reach, the verdict is UNRESOLVED or reduced.

## Red herrings: name each by class, with the source that refuted it

- **Mechanism != outcome.** The machinery running does not prove the user or system outcome.
- **Agreement != verification.** Several models can share one wrong premise; ground truth decides.
- **Self-report != fact.** Agent summaries, PR descriptions and old docs need code or a fresh probe behind them.
- **Confound not isolated.** A measurement that did not isolate its variable proves nothing.

## Another family's eyes

| move | at | who | framing |
|---|---|---|---|
| **xrev** | before landing a change | a family other than the author's | REFUTE: what breaks, what is missed |
| **xdiag** | a live stall, bug or regression | the family that wrote the path or predicted the failure | diagnose from live evidence beside your own trace, then converge |
| **xprop** | a design, proposal or fork | a family other than the author's | a competing or refuting proposal, before the shape is fixed |
| **xverify** | a claim: green, fixed, sent, deployed | a family other than the author's | run it again against the real symptom |

- **Author is never the eyes**, and the family that counts is the artifact author's, not yours. Only xdiag may use the
  author, and the author alone never confirms.
- **Premise first.** Before the shape or the details, show that the code path is live: populated, on the production path,
  used by the real workload. Two strong models have agreed on a fix for a structure that was empty.
- **Independent briefs, read-only ground truth.** Give the question, paths, commits and constraints; let each one read the
  files, answer alone and not defer. A brief without tools suits only a framing question.
- **Send it and keep working.** Only xdiag on a live stall is worth waiting for. Several turns with live seats calls for a meld — `/meld` with Fleet, a shared review thread without.
- **Never a same-family stand-in, and never a silent skip.** A family that fails or times out is named unavailable and the
  rest goes on; with no other family at all, say so loudly and mark the verdict reduced. Budget changes the depth, not the move.
- **You synthesize:** your answer first, real dissent said out loud, no receipt wrapper nobody asked for.
- **A claimed fix is open until its finder checks it** against the artifact, one item at a time.

Dispatch commands, verdict fields, budget and depth: references/cross-family.md.

## Output

```text
<topic or claim>
VERDICT: <TRUE | PARTIALLY_TRUE | FALSE | UNRESOLVED> confidence=<high|normal|reduced>
TRUE: <claim> - <citation> [+ corroboration]
RED HERRINGS: <signal> - class=<mechanism!=outcome|agreement!=verification|self-report|confound>; refuted by <source>; why | none found
SWEEP RECEIPT: docs, local, code, history, chat, cross-family, cheapest probe: <locator or no-hit word each>
CONFIDENCE BASIS: <why it is justified>
NEXT: <continue | revise | stop>
```

Every substantive line has a locator. Confidence follows the evidence, not how many agents agree.

## Still not converging

- After two failed attempts, add a new source or another family's refutation.
- After three, search docs, issues and history before trying again.
- After four, change the hypothesis category or trace ownership in the source.
- After five, stop repeating it and take it to a meld — `/meld` with Fleet — with a seat of another family: that convergence is the evidence
  check, and a fix the room AGREES on lands on that agreement. This skill grants no delegation or wake authority.

Done: the next action rests on independent evidence, the cheapest falsifying probe ran before an expensive cycle, and
findings were acted on (REFUTE, fix, confirm again). Next: `best-practices` for the design call; when the result should become a rule, `/learn` with Fleet or your own rules file without.
