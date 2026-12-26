# build: final shape and snapshots

Read this before a reshape, or when a change adds a path and removes none.

- **Final shape, not smallest diff.** Before you edit, picture the code your task touches as it should look when
  this work is finished: which files exist, what each one owns, what is gone. Then cut straight to that. Inside
  your cone you delete, move, merge and rename freely, and the first cut usually breaks things. That is the work
  going well, not a mistake to avoid: a broken tree that has the right shape gets fixed into the finished thing,
  while a working tree with the wrong shape only ever gets added to. A change that adds a path and removes none
  leaves the next agent two paths to keep alive, so name what your change deletes. If it deletes nothing, ask
  whether you built beside the thing instead of changing it. Code outside your cone is someone else's: leave it,
  and say what you saw. When something better is swapped in, the same change retires what it replaces, or names the consumer still on it and when it goes; a proof or drill written to pass one gate is deleted, or moved beside its receipt, once the gate passes.
- **Snapshots on your branch, one bar at main.** On your lane or a construction branch, commit and push every
  state, broken or not. A commit there is a snapshot that lets you and the next reader see the work; nobody is
  asking it to be green or tidy. The bar comes once, when the work merges into main: the merge turns main no
  redder, an inherited red passes, and a red you caused is yours to fix. Do not shrink a reshape into small green
  steps to keep each commit passing. That is how a new shape ends up bolted beside the old one.
