---
name: refine
description: The shape of a build is fuzzy or hard to reverse; converge it before or beside a prototype.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /refine - converge on the right shape

Plan mode produces a plan. Refine checks whether it is the right shape. Writing
a working v1 is cheap; the last 20% and the cruft of a wrong shape are not (`/build` with Fleet). So refine to avoid
duplication and a shape that is hard to reverse, never to avoid building. It is
part of the build loop (`/build` with Fleet): Specify -> Plan -> Refine -> Implement -> Test ->
Review -> QA, and Refine and Implement may interleave.

## Run These Frameworks Explicitly

- **Reflective equilibrium.** Hold the governing principle and the concrete
  choices against each other. Revise whichever is weaker until they cohere.
- **Iterated amplification.** Treat the input as a seed to improve, not a spec to
  transcribe. Surface implications and sharpen the target.
- **Dialectic.** Current shape -> counterpoint -> synthesis. Each round reduces
  ambiguity or adds a coherent layer.

## When To Use

- A design has open forks.
- A proposed implementation may be hard to reverse.
- The user has given a rough idea that needs a crisp v1 shape.
- A cross-family or teammate convergence would prevent duplicated or
  hard-to-undo work.

Skip it for purely mechanical work where the shape is already determined, and
for any fork a working prototype answers faster than discussion: build the
prototype, then refine on what it measured. Refining never parks a reversible
build on a question to a peer, a maintainer or the owner.

## Loop

1. **Extract the invariant.** Name the principle under the request.
2. **Amplify.** State one or two consequences the plan should satisfy.
3. **Resolve one fork.** Pick the highest-leverage open choice, recommend a
   direction, and settle it.
4. **Capture immediately.** Update the plan, PRD, task, or chat thread. Do not
   leave the convergence only in chat.
5. **Use plain names.** Let structure carry meaning. Avoid private shorthand.
6. **Detect convergence.** When the artifact is self-consistent and no live fork
   remains, stop refining and build.

## Coordination Form

When refinement involves another seat, ask in the shared channel rather than
through task state. With Fleet:

```bash
fleet chat post "@<peer> REFINE request: <subject, invariant, options, recommendation, open fork>"
```

Without it, post the same line in whatever chat, issue or doc your seats
already share. The reply should cite the request's row or message id. Capture
the resolved fork in the artifact and, when useful, post a compact receipt in
the same room or thread.

With Fleet, read `fab work list` and `fleet chat claims` before convening if
ownership or claims matter; without it, check your task list and open
issues or PRs the same way.

## Success Criteria

- The highest-leverage ambiguity was resolved, not merely discussed.
- The living artifact or chat thread was updated with the convergence.
- The handoff to implementation is explicit: "converged; building now" plus the
  chosen shape.

## Cross-Refs

- `/build` for the full loop.
- `/grill-me` when a human-held context premise is the fork.
- `best-practices` when the fork is technical composition risk, and
  `ground-truth-cross-reference-loop` for a cross-family read of it.
