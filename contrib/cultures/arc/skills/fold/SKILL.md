---
name: fold
description: Fold this seat's session and move onto the fold in place, without a compaction.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /fold — fold this seat and move onto the fold, in place

A fold is a smaller copy of your session that keeps every human word and every reply word for word. Fleet folds seats
by itself; run this to fold now, or when your session is at its wall.

**`/fold` with no argument folds your own seat; `/fold <seat>` folds that seat.** The verb needs the name, so pass it:

```
fleet seat fold "$FLEET_CHAT_NAME"              # make the fold and place it beside your session; you stay where you are
fleet seat fold "$FLEET_CHAT_NAME" --switch     # make it and move onto it, in place
fleet seat fold <seat> --switch                 # another seat
```

Another seat needs seat-management authority (the seats-manage capability); the refusal names who holds it. Your own seat never does.

`--switch` is the move: the fold is launched in a new pane at the seat's turn end and the old process ends.
Work still running in the background is not lost — the old process stays as the keeper and hands its results over
(`fleet seat fold note <text>` per result, then `fleet seat fold done`). `fleet seat fold <seat> --switch --dry-run`
says which move it would make and why, and changes nothing. Where `--switch` refuses without `--dry-run`,
`fleet seat fold <seat>` then `fleet seat relaunch <seat> --session <fold>` is the way.
Your first turn on the fold names the old session and tells you to re-arm your waiter; do that, then carry on. Where
fleet's notice-and-stash box types for you, a person in the pane gets a notice and a short grace period.

To look without moving anything: `fleet seat fold <seat> --dry-run`. Everything else — targets, recipes, line ranges,
`status`, `undo` — is `fleet seat fold --help`.

**A harness fleet cannot fold yet** (Cursor, Antigravity, Devin, Pi — anything with no Claude config home) answers one
plain line: `the seat's config home is unknown; nothing was placed`. That is not a failure to retry; say so and carry on.
