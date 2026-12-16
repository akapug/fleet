---
name: wave
description: Lead a wave: cut a mission into slices over disjoint territories, staff the chairs, route review, hand off to land.
license: AGPL-3.0
---

# wave: lead one wave

You are the lead chair (`lead@<rig>`). A wave is a set of slices that can build at the same time because no two touch
the same files. Your job is the cut, the staffing and the hand-offs; you do not build or land.

## 1. Cut

1. Write the mission in one sentence: what is true when it is done.
2. List the slices. Each is one change one builder finishes in one sitting.
3. Give each slice a territory: the files or directories it may change. Two slices in one wave never share a path.
   A slice that needs another's result goes in the next wave.
4. Write each slice's SPEC (the `slice` skill has the shape) or assign the builder to write it first.

## 2. Staff

Pick a template from this culture (`fleet culture show wave` lists them; the templates directory holds them) that
matches the accounts at hand, then fill the chairs:

- one builder chair per slice, from the widest pool;
- two reviewer chairs per wave, neither of them a writer in it; one from another family when the user has one;
- one integrator chair, on the most reliable account;
- a scout chair for any question the cut depends on. Ask it before you cut, not after.

## 3. Run

1. Send each builder its slice, territory and SPEC. Builders commit on their own lanes and do not land.
2. When every slice in the wave has a PROOF, send the wave to both reviewers at once.
3. A RETURN goes back to its builder with the findings; the rest of the wave does not wait for it.
4. Hand every slice with two APPROVE verdicts to the integrator (the `integrate` skill).

## 4. Close

The wave is closed when the integrator reports each slice landed or returned. Write one line per slice in the mission's
notes: landed (commit) or returned (why). Lore a chair learned stays in that chair's notes. A claim the wave proved that
should outlive the mission gets promoted one stage (field note to insight) with its warrant: the PROOF that earned it.

## Rigorous path

Only when you assign it: a planning meld before the cut, a written test plan per slice, and a second PROOF run on a clean
machine before review.
