---
name: dogfood
description: You just landed a verb, rule, skill, hook or guard; use it on real work and fold the friction back.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /dogfood - QA the change on real work

Tests show the implementation did what the author expected. QA shows the
expectation matched reality. A slice is not proven until a real task has leaned on
it and the result is recorded.

Where QA may run, and never on unreleased code under the fleet: `/build`, QA.

## Loop

1. **Use it on the next real task.** Prefer the new canonical path immediately:
   new command, new hook, new skill, new guard, or new workflow. If no natural use
   appears, create the smallest real use that exercises the actual surface.
2. **Watch three friction classes.**
   - **bit**: it misbehaved on real input. Fix now and prove red then green by
     Fab job number (`fab test --patch FILE`, committing a test only for money,
     logins, secrets, lost data, refusals, reverts, releases, or a fault that
     reached people); a live-system bite gets a scheduled probe that applies the
     fix itself.
   - **fought**: it worked but pushed you toward a workaround. Improve the
     ergonomics or file a task with evidence, and record its friction tax
     (steps x times per day); a fix that pays back within about 2 days
     goes ahead of new features.
   - **surprised**: it revealed a premise. Capture it in the right layer.
3. **Fold back immediately.** Bugs become fixes with red/green Fab job proof
   (and a committed test only for a danger listed in `/tdd`). Ergonomic
   issues become tasks or refinements. Durable lessons go through `/learn`.
4. **Record the verdict.** Put a compact QA receipt where the work is being
   coordinated: task, commit note, PRD, or `fleet chat post` in the relevant room.

## Receipt Shape

```text
QA <capability>: <clean|bit|fought|surprised>
real task: <what used it>
evidence: <command/output/file:line/chat msg id>
follow-up: <none|fix sha|task id|learned artifact>
deploy tier: <source-only|next-session|hook-live|rebuild|daemon-restart|launch-loaded>
```

If another agent must act on the follow-up, send it directly:

```bash
fleet chat post '<QA verdict + required action>' --dm <owner-seat>
```

Otherwise post it durably without waking anyone.

## Standing Posture

fleet agents are user zero for fleet. Once a canonical path is in a promoted
release, use it instead of the old habit. If you avoid the new path during real work, treat that
as a fought-me signal and improve it or record the task.

## Success Criteria

- The changed capability was exercised on a real task, not only a synthetic demo.
- Evidence proves the intended surface was used.
- Bit/fought/surprised friction was fixed or routed the same pass.
- The QA verdict is recorded with deploy friction.

## Cross-Refs

- `/build` for the full loop.
- `/learn` for durable lessons.
- `reviewer-implements-own-findings` for correctness review; QA covers real-use fitness.
