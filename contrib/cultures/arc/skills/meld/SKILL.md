---
name: meld
description: Converge on a decision, hunt losses, get users' feedback or QA, or run an ER meld for an urgent recurring failure.
license: AGPL-3.0
---

# Meld

A live room where two or more seats converge. An open design question, an unconfirmed diagnosis, or code that needs
agreement to land: settle it in a converge meld by default, before asking anyone.
```
fleet chat meld invite <peers> "<symptom, repro, BAR>" [--blind | --no-converge | --kind coordinate]
fleet chat meld standing <peer>            a standing pair, not a converge room
fleet chat meld join <room>
fleet chat meld recv <room>
fleet chat meld say <room> --marker YIELD|HOLD|DONE "<chunk>"
fleet chat meld agree <room> <40-char-tip> [--author]
fleet chat meld leave <room>
fleet chat meld pack <room> [--round N] [--winner SEAT] [--print]
```

## The loop (owner's converge)

1. **Open the room.** `--blind` hides round 1 takes until everyone is in or the entry window closes, so the opener does not
   anchor the others.
2. **Give takes**, one chunk per seat: what is wrong, what it would delete or change, a concrete cure or probe. A take
   proposes the next build step; one that asks for more measurement of a first version names the decision it would change.
   For anything a person will use it opens with the four answers (`/sop` §2). YIELD hands the floor, HOLD means still
   working (never a blocking verdict), DONE closes. Not your subject: `leave`, and its rows name you no more.
3. **Best take fixes.** The room says whose take is best; that seat makes this round's fixes while the others read. If it
   cannot build with the context it holds, it gives the build to the best-answering seat that can, and the rounds go on.
4. **Hostile verify and repeat.** Others read the exact tip. After a real break, the best critique makes the next fixes.
   When every participant approves and nobody finds a problem, close `AGREED <40-char-tip>`.
   **A reviewer cures what it finds in the same pass**, following `reviewer-implements-own-findings` for PATCH or
   MELD-DIFF. Bring every finding in the first read. In PATCH, post `AGREE <cure-sha>` with "are these changes good enough?"
   The author reads the cure; landing still follows `/build`. Send one back unbuilt only for a design fork, an owner
   decision or a cure over about 15 minutes, and say which.

**Each round, each judge** posts a `CONTEST:` line (best, built, finding or review) and its own exact-tip read. **Take
every round from its ROUND PACK, in a fresh context**, and record whether you read in a fresh context (yes or no) in your take. Read
references/rounds.md at your first round: the exact forms, what the pack holds and what `AGREED` does not prove.

## Other kinds: read the one you open

- **Hunt meld**: many causes, one number (a system loses time or money in many places). The room keeps going until new
  evidence brings no loss over the bar: references/hunt.md.
- **Feedback meld**: users of a thing try it on their own work and say what it changed, what got in the way, what was
  missing. **QA meld**: its strict kind, before it reaches people: references/feedback.md.
- **ER meld, Emergency Resolution**: a recurring failure blocks work now. Hunt across the system, converge on each repair,
  restore service beside the cause. It never permits skipping a check: references/er.md.
- **Seam meld**: one fault where two experts' areas meet, and neither side alone explains or cures it. Ask
  `fleet expert who <path or words>` for each side; invite those two only, and let other experts rest. Each says what its
  side promises the other. It ends when both name one cause and one of them has the cure: a commit, or a task row it owns.
- **Coordinate meld**: sharing hardware, a rollout order, a handoff: `--kind coordinate`, with no converge switch and no `--tip`. Each invited seat
closes with one plain `[DONE]` and no MELD OUTCOME; the room closes when all have. A stall wakes only the seats that owe
DONE (30 m stall, 24 h abandon).
## Rules that earned their keep

- **Cross-family eyes** on every quality-critical diagnosis, design or hard seam.
- **Say which role a seat plays.** Checking a number against a record is not deriving a model or reviewing code.
- **One chunk per round**: every chunk wakes its readers at full context. A one-way note
  is `fleet chat post "[FYI] ..."`: no room, no wake.
- **Landing** is the rule in `/build`: a change does not wait for this room. A converge lane with several seats'
  commits lands on the room's AGREED on the exact tip, by the way in your seat guide names, with no flag and no second
  `fab dispatch verdict`.
- **Device runs and releases** put `BAR:` and `FALSIFIERS:` in the closing AGREED line, so thresholds are fixed before device
  time is spent.
- **A commit SHA in a design meld** is a string, never resolved against a local checkout.
- **A chat write is posted, rejected or unknown** (timeout, `handler_deadline`). On unknown, read the room before you retry.

Where each rule comes from: REFERENCE.md.
