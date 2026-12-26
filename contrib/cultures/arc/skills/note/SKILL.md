---
name: note
description: Guidance true only for a current circumstance (today, a trial, an account window, an incident); store it with an end.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /note — a time-limited capture into the fleet store

A note is a `/learn` capture with an END, for guidance tied to a current circumstance (a day,
a trial, an account window, an incident). Stored as a permanent rule it fires for ever; left in
chat it is lost at the next compaction. A note fires inside its window and stops by itself.

## The capture

```
fleet store add premise "<kebab-id> | <STATEMENT, its end said in words> | <keywords,csv> | <domain>" \
  --until "<UTC instant, e.g. 2026-12-31T08:00:00Z>" \
  --source "<owner's VERBATIM words, with the date he said them>" \
  --rationale "<the circumstance, and the event that ends it>" \
  --fires "<the stimulus, verbatim>" --fires "<the frame>" --quiet "<ordinary line>"
```

The bar is /learn's, unchanged: verbatim source, symptom keywords (the words someone has
BEFORE they know the note exists), and replay cases, which the add runs before it writes;
/learn carries the rules. `premise` for the owner's words, `heuristic` or `prior` for yours.

## The end is REQUIRED (without `--until` this is a /learn capture)

- **A stated time.** Convert relative words with `date`, never in your head:
  `date -u -d 'TZ="America/Los_Angeles" tomorrow 00:00' +%FT%TZ`. "Today" ends at the next
  local midnight. A duration (`36h`, `3d`) counts from now.
- **A named event** (a reset, a trial's close, an incident cured). Read its time from the
  event's own reader. When no reader knows it, set a LATEST-BY time: the longest it can last.
- Say the end in the statement too ("until X, at the latest <time>"), so the injected line
  tells its reader how long it holds.

When the end passes, nothing needs cleaning by hand: the entry stops resolving and injecting,
with no write, and stays readable (`fleet store get <id>`, `fleet store list --retire-queue`).

## Resolve first: change a note, never duplicate it

Run `fleet store resolve "<symptom phrase>"` before the add.
- A live note already covers it: `fleet store revise <id> <corrected statement>`.
- The event came early: `fleet store retire <ts> <id> <why>` ends the note now.
- The end moved, or it returned: retire it, then add again under the SAME id with a new `--until`.
- A durable rule covers the same ground: the note is its dated exception. Name that rule's
  id in the statement so the two read as one ruling.

## Owner-canon echo and what does NOT go in a note

A note from the owner's dictation gets its one-line statement AND its end posted to the
room the owner scans, tagged `owner-canon`, right after capture.

Not a note: anything still true after the circumstance ends (that is /learn); a cap or setting
that carries its own expiry, such as a subagent cap word's `valid_until` (set that, and note
only the reason); a message for the owner to read (that is `fleet note`, his console card).
