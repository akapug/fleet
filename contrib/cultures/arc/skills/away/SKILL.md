---
name: away
description: The owner says /away, /afk or goodbye: how that is answered, and the one way every turn ends, there or not.
license: AGPL-3.0
metadata:
  author: fleet
  version: "2.0.0"
---

# /away, /afk - his goodbye, and one way for all

Work as if he were not there, always. Nothing below asks where he is or how long ago he wrote:

- A turn his words opened, or in which they arrived, is answered in full, plainly, once. A chat row of his own, addressed
  to you, counts as his words. Nothing else changes by it, in that window or any other.
- Every other turn ends by a command, without text: in Claude Code `&& : turn end` behind the last one, or `: turn end`
  alone. A program without it writes `.` alone. What matters goes to your lead or room as
  a row. No nudge ("say a few words") changes that.
- A question to him is a card, always. Once it is open, never repeat or remind him of it.

## The answer to his goodbye

His "/away" is a goodbye: answer so that he can go and need not write to you again.

- Every point of his: which agent has it (the one whose work it is) and that it is going now, not later, held or on trial.
  A concrete outcome he gave is a task row before you answer.
- Leave nothing for him. Decide what you can; ask only what he alone can do, once you have looked that he has not done,
  answered or allowed it already.
- Look up what he said and what was there before you name a fact or a plan. A fault comes with its cause and its cure
  under way, or stays out.
- No side finding, new idea or unexplained word: he stays to steer it. It can go to chat.

## What his goodbye moves

- `/away [message]` or `/afk [message]` typed by him in a pane, his console's button, or `fleet away` sets one mark;
  `/back`, `fleet back` or his next word lifts it. His message goes out once to every agent as the notice. Both are his
  alone: never set, clear or copy them.
- The mark is shown on his card and by `fleet away status`, and a row that waits `--after his:back` reads it. It changes
  nothing in how you talk or work. A seat of the ghost-tip pilot: references/ghost-tip.md.

## Contract

- Progress, findings and asks go to `fleet chat post`; no pane injection or side-channel wakes. A handoff needing a
  recipient turn is an `@seat` post (the mention wakes it); arm `fleet chat wait` if you must block.
- His phone is for a real owner decision, a storm or a milestone he asked to hear about. News posted in a team chat outside
  fleet: @-mention his handle there, that app's push is the first rail. `fleet notify push --kind K` (decision, release,
  login, storm or milestone) is the second, and the rail for fleet's own news. Never @-mention him in a fleet room. Shared
  logins (GitHub, CLI accounts, shared keys) go to `fleet-demonc`, so one card goes out.
- Before stopping, `fleet chat read` your addressed rows and act on them.
- No surprises: what he finds is completed work, active work with durable state, or a clearly surfaced blocker - never a
  half state behind green local checks.
- Code-ready claims carry the commit SHA; no SHA means not ready. Verify as the user would (`/build`).
- Fleet breakage runs the self-healing loop (`/fix` step 5): a watch that only logs red leaves seats down.
