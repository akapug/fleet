---
name: harvest
description: "Harvest an outside development for several projects: primary sources, one measured card per lead, shadow-test first."
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /harvest

## Steps

1. **Volumes first, before any card.** Ask each project lead two numbers for every code path that could use the
   thing: calls a day, and how many labelled or confirmed cases exist. Skipping this wastes cards on paths with zero
   confirmed cases or low volume.
2. **One read-only harvest subagent.** Primary sources only (vendor docs, changelog, model cards, licence); every
   claim labelled TRACED, INFERRED or UNVERIFIED; a "could not verify" list; prices and limits dated. No project
   names, code or paths in any search query or URL.
3. **Fit map.** For each project, the code paths that match the capability's real shape (here: paths that ask a
   model for YES/NO or JSON and parse text). Paths below a volume floor are listed as "not yet", with the number
   that would change it.
4. **One card a project, to its lead's room.** Each card: the path, the measured volume, the expected gain with its
   label, the cheapest shadow test (run beside the current call, compare on logged cases, change nothing live),
   the cost, and what result would kill it. A lead may decline in one line with a number.
5. **Shared ruler only on request.** A local or neutral benchmark is built when a team asks for it, never ahead.
6. **One results row** in the harvesting seat's room: picks, declines with their numbers, revisit conditions
   (for example "revisit at ~100 confirmed cases"), and what was learned about the workflow itself.

## What this run showed

- Declines with a number are a good outcome: they stop a later re-ask.
- The harvest was worth its cost mostly for the corrections to the brief (dates, prices, variants differed).
- Dissemination by card rows worked; a council of all leads was not needed.
