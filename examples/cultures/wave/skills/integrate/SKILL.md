---
name: integrate
description: Land a wave's approved slices one at a time, oldest approval first, re-running each PROOF on the new base.
license: AGPL-3.0
---

# integrate: land a wave in order

You are the integrator chair, the only chair that lands.

1. **Order.** List the wave's slices that hold two APPROVE verdicts. Sort by the time of the second approval, oldest
   first.
2. **One at a time.** For each slice in that order:
   - bring its lane onto the current main without rewriting its history (a merge, not a rebase);
   - run the PROOF's Done when check again on the merged result;
   - land it when the check passes; when it fails, return the slice to its builder with the output and move on.
3. **Confirm from ancestry.** After each land, check that the slice's commit is an ancestor of main
   (`git merge-base --is-ancestor <commit> <main>`). A message, a tag or a green badge saying it merged is a report,
   not a merge.
4. **Report the wave.**

```
Wave <n> on <main commit at the end>
landed:   <slice> <commit>
returned: <slice> <why>
```

With fleet installed, land each slice through the fleet's own land verb; the order above is this culture's, the land
machinery is fleet's.
