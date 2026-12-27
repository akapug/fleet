---
name: change
description: Changing fleet own machinery (hooks, folds, land, release, seats, chat): trace what the old way held up first.
license: AGPL-3.0
---

# Change

For a change to the machinery every seat runs on: what hooks, folds, wakes, lands, releases, capacity, seats or chat do, or a shipped default. Not for project work, a test, a doc, or a one-file revertable cure of a red.

1. **Say it in one line.** What turns on, what turns off, for which seats.
2. **Trace it in a converge meld, blind, other families first.** Each reader follows the code paths the change touches and answers four questions from what it read. What did the old behaviour hold up that nobody named? ("Turn autocompact off" means "autocompact stops happening" means "nothing else keeps a full seat alive".) What does each consumer do on its first day with the change? When it fails for one seat, does it stop for every seat? Which existing part already does this job, or names the same thing by a different key? (When two parts each open a cure for one red under different keys, both can be granted.) A take ends with one missing edge, or with "none found" and the files read.
3. **Settle every missing edge before the make.** Build it first (the change waits on it), or cover it with a named net (the meter, who is paged, the rollback), or accept it in writing with its owner. "We cannot do this yet" is a result.
4. **Make the smallest step.** The path it replaces is deleted in the same land, or carries a date.
5. **Evaluate.** Show red before green by Fab job number (`fab test --patch FILE` runs a test that stays out of the tree; commit a test only for a danger listed in `/tdd`), then a replay of the incident that asked for the change.
6. **Toy first, then live at once, by kind.** The rule and its toys are in `/build`: a toy that can say no answers what it can in 30 minutes, then one seat, switched on, the rollback named first, every precondition a command with its output (`systemctl --user cat <unit>`, never "unit installed"). One seat of each family and context setting first; read each one's pane or record afterwards; then the rest. It ships as a setting with its rollback recorded.
7. **Monitor.** Name the meter that would show it broke and the seat that is paged. Read it once after a day of real use.
8. **Close.** One line on the change's row: what changed, what was deleted, the meter.

## Probes (grouped on three axes so the list is not flat)

Run inside steps 2-5. Each is a read or a run, not a virtue; the output is an artifact something else can check.

- **System effects of this change.** (a) Removes, disables or wakes something? Name the purpose, the evidence, the watch and the undo. (b) What is the changed mechanism a function of, and what does the system do at the other setting? (c) Cost is a function of what; give it now and at ten times. (d) What does a new seat, caller or path inherit that it was not given on purpose?
- **Interference.** (e) Who else writes this state or calls this path, listed from the code; which of them keep the invariant? (f) Which other changes in flight touch the same state; has the combination been run?
- **Validity of evidence.** (g) For each check cited: which code path it executed; what result would have counted against it; shown red once. A pass that could not fail says nothing.
- **Over the whole change, in another context.** (h) The premortem: what has already happened that made this fail?

The row: one task tagged `change` carrying steps 1, 3 and 7. A change with no row has not started.
