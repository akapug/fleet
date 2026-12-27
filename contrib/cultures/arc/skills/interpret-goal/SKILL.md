---
name: interpret-goal
description: A big or vague objective; break it into bounded sub-goals with checkable exit conditions.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /interpret-goal - derive bounded sub-goals

The human can set a large objective without writing every exit condition. Your
job is to ground the objective, decompose it into a small graph, and drive each
slice to a proof the human can evaluate from the surfaced evidence.

## When Not To Self-Interpret

Escalate a sharp question when the goal's product shape is genuinely ambiguous,
would change a wider contract, needs a public/shared push, needs a brand or
release name, touches sensitive secrets, or creates irreversible trust. Otherwise
decompose and proceed.

## Steps

1. **Ground the objective.** Read the source: user message, PRD, issue, task, or
   chat record. Quote the actual requested outcome.
2. **Decompose into 2-6 sub-goals.** Each gets:
   - one-line exit condition;
   - owner;
   - dependencies;
   - touched surfaces;
   - verification gate;
   - stop condition for true blockers.
3. **Make each exit surfaceable.** The final report must show evidence the
   reader can evaluate: command summary, test output, file/line, screenshot, API
   response, chat row, or commit sha.
4. **Attach real-surface verification.**
   - UI or web: drive the real page with browser automation and capture the
     assertion.
   - CLI or API: run the real command or endpoint with non-empty input.
   - Data flow: trace entry to owner to effect on real input.
   - Coordination: prove the send and its receipt — with Fleet, the row you can
     read back (`fleet chat read`) or ack (`fleet chat ack`); without it, the
     sent message and the reply in whatever channel carried it — plus the
     pending state and the recipient's reply, as appropriate.
5. **Drive one authoritative plan.** Do not stack independent loops. Update the
   sub-goal graph as evidence changes.
6. **Report per sub-goal.** State shipped, evidence, blocked, and remaining work.

## Output Shape

```text
INTERPRETED_GOAL: <objective>

Sub-goals:
- <id>: <exit condition>; owner=<seat>; deps=<ids>; verify=<gate>; stop=<blocker>

Execution order:
- <wave 1>
- <wave 2>

Human-only gates:
- <none or exact question>
```

## Success Criteria

- The objective is grounded in a cited source.
- Sub-goals are bounded, ordered, and independently verifiable.
- Verification exercises the real surface, not just compilation.
- Completion reports cite evidence for every sub-goal.

## Cross-Refs

- `/refine` when the objective shape is unclear.
- Handing a sub-goal to another seat: `fab dispatch` with Fleet; without it, your own task list or agent dispatch.
- `ground-truth-cross-reference-loop` for claim verification before declaring done.
- `/dogfood` (Fleet) for QA: proving new user-facing or coordination behavior.
