---
name: slice
description: Write a slice's SPEC before building and its PROOF after; stay inside the territory; use in a builder chair.
license: AGPL-3.0
---

# slice: SPEC, build, PROOF

A slice lives in its own directory in the mission's notes, or beside the change when the project keeps no notes.

## SPEC (before any code)

```
# SPEC: <slice name>
Territory: <the paths this slice may change>
Intent: <one sentence: what the change is for>
Mini-requirements:
- <each thing the change must do>
Done when: <the command or check that proves it, and what it must show>
```

## Build

- Change only paths inside the territory. Needing one outside it means the cut was wrong: stop and report a new slice.
- Commit on your own lane. The integrator lands; a builder never does.

## PROOF (after the build)

```
# PROOF: <slice name>
Commit: <sha>
Ran: <the Done when command>
Showed: <its output, trimmed to the lines that prove it>
Not run: <anything the SPEC asked for that could not run here, and why>
```

A PROOF whose output does not show the Done when check passing is not a PROOF. Say so and report the slice unfinished.

## What the chair learned

When something is worth the next agent in this chair knowing, write it in the chair's notes:

```
Situation: <when this comes up>
Reflex: <what you did first>
Instead: <what works>
Because: <the evidence>
```
