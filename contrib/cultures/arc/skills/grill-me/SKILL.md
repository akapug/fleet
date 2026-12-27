---
name: grill-me
description: Starting a large or hard-to-reverse change; surface the risky assumptions as questions while you build.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /grill-me - surface context cruxes while building

The human may hold context the agent cannot derive from the repo or the live
state of the work around it (Fleet's chat and claims, with Fleet).
`/grill-me` extracts those cruxes so work does not rest on a false premise. It
is about information, not permission: decide and act on tractable substrate, but
ask for the facts only the human can know. A first build is cheap (`/build` with Fleet), so the questions travel
WITH the build: start the reversible v1 on the recommended default and fold the
answer in when it comes. Only a crux that touches an owner-only gate (public
push, money, logins, destruction) or an irreversible step holds that step.

## When It Fires

- At the start of a non-trivial, multi-step, or hard-to-reverse plan.
- When a false assumption would change the implementation or coordination path.
- When the user invokes `/grill-me`.

Do not use it for discoverable facts. Find environment, path, version, wiring,
ownership, claim, or delivery facts through local files, git, and — with Fleet —
`fleet who`, `fab work list`, `fleet chat claims`, and `fleet chat read`.

## Question Filter

Ask the question when all are true:

- The assumption is load-bearing.
- The human uniquely or most cheaply knows the answer.
- A wrong answer would change the plan.

Do not ask when:

- The fact is discoverable locally or in live coordination state.
- The issue is a logic/design premise a cross-family reviewer can refute.
- The detail is non-load-bearing; choose a conservative default and proceed.

## Loop

1. **Extract cruxes.** Name each assumption as a falsifiable claim and what
   changes if it is false.
2. **Ask crisply.** Use plain language, include the real consequence, and give a
   recommended default if useful.
3. **Build on the default.** Return to the build loop (`/build` with Fleet) on
   the recommended default; do
   not wait for the reply on reversible work.
4. **Fold immediately.** When an answer arrives, update the plan, task, premise
   or PRD and redirect the build if it refuted a crux.

## Output Shape

```text
/grill-me

Building on the defaults below; these load-bearing assumptions would change it:
- <claim>. If false: <plan change>. Question: <confirm/refute?>
- <claim>. If false: <plan change>. Question: <confirm/refute?>

Discoverable facts checked:
- <file/git/chat/claim locator>

Recommended default if unanswered: <default and why>
```

Keep it short. The useful artifact is the answered crux, not a menu.

## Success Criteria

- Every human-held load-bearing crux was surfaced early, and the reversible
  build went ahead on its default meanwhile.
- No discoverable fact was asked.
- Refuted assumptions redirected the plan immediately.
- The resolved premise was captured in the active artifact or task.

## Allocation and scheduling: grill the formulation

When you build a placement, queue, routing or priority mechanism over cores,
GPUs, slots, disk, seats or queues, write it as an optimization problem first
and ask about the terms context cannot answer (building the v1 on stated
defaults meanwhile):

- **Ranked objectives.** Whose time matters, in what order.
- **Decision variables.** Where, how much, when, and who yields.
- **Hard vs soft constraints.** Soft preferences coded as hard rules become cliffs.
- **Measured inputs.** Per-node speed and live free capacity, measured not guessed.
- **Elasticity of every ask.** Each ask is a ceiling the scheduler sizes, not a fixed fit.
- **Idle cost.** Work-conserving or does capacity sit fenced while work waits?
- **Fallback when nothing fits.** Queue, spill, or degrade.

Ask the owner to name the textbook concept back when an inefficiency feels familiar, so the next iteration composes on it.

## Cross-Refs

- `/refine` for broader convergence.
- `ground-truth-cross-reference-loop` for logic or design refutation by other model families.
- `/build` for the clarified implementation loop.
