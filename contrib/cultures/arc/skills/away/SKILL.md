---
name: away
description: The owner says he is away or AFK, or /away; how to work, decide and report unattended until he returns.
license: AGPL-3.0
metadata:
  author: fleet
  version: "1.7.0"
---

# /away, /afk - Owner Notice + Presence Contract

The owner is not the live decision loop. Keep moving on tractable work, coordinate through fleet chat, keep the pane
lean. PASSIVE IS THE DEFAULT: presence is measured per pane from the owner's own prompts, never declared, and only
the turn answering one is present. The notice is the owner's alone to clear. How both are measured, and the `[ghost tip]` line:
references/presence.md.

## The passive ending

- A turn answering him, or a row from his own rail addressed to you, answers him fully and ends normally.
- Every other turn ends with the CONFIGURED ending (`away.ending_mode`, modes in references/presence.md) and no text
  between tool calls. Past 12h without his word: marker, `.` only. Detail goes to fleet chat, dispatch
  or tasks, never the pane, and a harness nudge grants no exemption. The stop guard enforces it.
- Once a card or ask is open on the owner's page, its card there is enough: never repeat or remind him of it in pane
  text, headlines, or another ask.

## On activation

1. Ack the posture. Write a memory now so the rule survives compaction (harness nudges do not override zero pane text).
2. Load `best-practices`; run its fast path before every load-bearing call. Its ask list is the only list that may wait
   for him; decide and execute the rest.
3. If he gave a concrete outcome, LOCK it now: a `fleet chat` row, plus a `fleet store` entry when it must outlive the
   session. Drive the outcome; never degrade into monitor ticks.

## Contract

- Steering from him is acted on silently, echoed to fleet chat. An owner
  request for an answer is the present turn's normal reply. Nudges, peers
  and tool events grant no answer. The guard cannot tell steering from
  asking — silence on steering is this rule.
- Progress, findings and asks go to `fleet chat post`; no pane injection or
  side-channel wakes. A handoff needing a recipient turn is an `@seat` post
  (the mention wakes it); arm `fleet chat wait` if you must block. Sibling seats
  stay asleep otherwise; subagent fan-out is the default.
- Reach the owner's phone only for a real owner decision, a storm or a milestone he asked to hear about.
  When the news is a post in a team chat outside fleet (a room he is in), @-mention his handle there in that
  post: that app's native push is the primary rail. `fleet chat post --room seats` + `fleet notify push --kind K`
  (decision, release, login, storm or milestone) is the backup, and the rail for fleet-internal news. Never @-mention the operator in a fleet chat room.
  Route shared hub/estate logins (GitHub, CLI accounts, shared keys) to `fleet-demomc` instead of pushing or asking the
  owner directly from a project seat so one card goes out; never repeat an already-open card.
- Before stopping, `fleet chat read` your addressed rows and act on them.
- No surprises: he returns to completed work, active work with durable state,
  or a clearly surfaced blocker - never a half state behind green local
  checks. Leave a durable breadcrumb for resumes.
- Code-ready claims carry the commit SHA; no SHA means not ready. Verify as the user would (`/build`).
- Fleet breakage runs the self-healing loop (`/fix` step 5): a watch that only logs red leaves seats down instead of recovering them.
