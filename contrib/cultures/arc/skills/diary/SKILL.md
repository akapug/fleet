---
name: diary
description: End of an autonomous or AFK session; write the compact ambition-versus-outcome entry.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /diary - make session outcome visible

The diary is not a turn-by-turn log. It is the outcome record that says whether
the session drove the largest tractable work, settled early, or descended into
monitoring while useful work remained.

## When To Run

- End of an autonomous, overnight, or AFK session.
- When the user says "write the diary" or "log the session".
- When you are about to park or monitor and need to prove that is justified.

## Procedure

1. **Reconstruct baseline.** Read the task list, active PRD, issue, fleet chat, and
   recent commits. Name the largest tractable work available at session start.
2. **State drove.** What did you actually attempt or ship?
3. **State settled.** Did you park, monitor, or stop? If yes, was it justified by
   a named blocker or exhausted list?
4. **Assign one ambition grade.**
   - `drove-the-biggest`: attempted the largest tractable work.
   - `settled-early`: shipped real work but stopped short without a hard block.
   - `descended-to-monitoring`: watched/parked while tractable bigger work
     remained.
5. **Record evidence.** Commits, tests, fleet chat/session refs, release
   artifacts, and QA results.
6. **Name punts and regressions.** If none, justify against the baseline.
7. **Route lessons.** Durable behavior goes through `/learn`; one-off facts go
   to memory or the relevant task.

## Entry Shape

```text
DIARY <date> <seat/session>
baseline:
drove:
shipped:
settled: <yes/no; justified because ...>
ambition_grade: <drove-the-biggest|settled-early|descended-to-monitoring>
evidence:
punts_or_regressions:
lessons:
next:
```

Write it to the project's chosen diary/log surface. If none exists, post a
compact message in fleet chat and propose a durable location rather than
inventing hidden storage.

## Honesty Contract

Grade against the baseline, not effort. A busy session that avoided the largest
tractable slice is not `drove-the-biggest`. The diary is useful only if it makes
that visible.

## Success Criteria

- Baseline is reconstructed from real task state.
- Ambition grade is exactly one of the three allowed values.
- Evidence cites commits, commands, or fleet chat messages.
- Punts and lessons are explicit.

## Cross-Refs

- `/dogfood` for QA: real-use proof of shipped work.
- `/tlz` for cleaning the task list before final grade.
- `/learn` for durable lessons.
