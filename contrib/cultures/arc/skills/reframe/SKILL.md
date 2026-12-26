---
name: reframe
description: Analysis is stuck, a number will not move, or asked to see it another way; walk metaphor frames until each predicts.
license: AGPL-3.0
---

# /reframe - several frames, each made to predict

Every analysis runs inside a metaphor, picked early and rarely named: "the queue is a train", "the seat is a worker", "the
gate is a door". A frame shows some causes and hides others. /reframe makes the frame explicit, walks two to four
deliberately different ones, keeps only what each predicts and a check confirms, and brings the survivors home as work.

**Question the frame** by command first (the four commands in `/best-practices`). /reframe is the
next step when those four leave the picture unchanged: change the metaphor itself, not only the altitude.

## When

- Analysis has stalled, or two cures did not move the number they were meant to move.
- Someone asks for another way to see it, or offers a metaphor of their own (walk theirs first).
- Before a large design, while changing course is still cheap.
- A metaphor has been carrying the reasoning for a while and nobody has said which one.

## What it licenses

Read-only work: naming frames, reading the live system, measuring. It never licenses acting on a prediction marked
UNVERIFIED, and it never ships a change by itself: actions leave as owned to-dos through the normal build or fix loop.

## Steps

1. **Name the frame you are in.** One line: "We have been treating X as Y." Write down what that frame says the cause is.
2. **Pick 2-4 contrasting frames** from the menu (references/frames.md holds each frame's mechanisms and questions).
   For a failure between seats (a stale route, a missed handoff, work sent to nobody), include the human-team frame.
   Choose by context, and make them differ from each other and from the current one.
   - **Body / homeostasis** - the strong default. Intake, digestion, absorption, excretion, satiety, dosing and
     dependency, parasites, immunity, set points. It fits any flow that should regulate itself.
   - Ecology (niches, carrying capacity, invasives), plumbing (pressure, backflow, the narrowest pipe), markets (prices,
     incentives, who pays), immune system (self and non-self, autoimmunity, tolerance), traffic (merges, phantom jams,
     induced demand), a kitchen line (mise en place, the pass, the expediter), evolution (selection pressure, what
     survives versus what was meant to).
3. **Walk each frame until it predicts.** Map its parts onto the system by mechanism, not mood ("the pre-check is the
   stomach"). Borrow the consequences the richer domain already knows. A frame is load-bearing only when it predicts
   something checkable that you did not already know. Restating the current view in nicer words is the failure.
4. **Check each prediction** by a command, a log read or a count. Write the command and the number. Mark anything you
   could not check UNVERIFIED and say what would check it. A frame that predicts wrongly has paid too: it ruled
   something out cheaply.
5. **Translate back.** Restate each confirmed finding in the system's own words, as an action with an owner and a
   measure (a task row, a setting, a lane). The metaphor does not appear in the to-do list.
6. **Say which frame paid** and which did not, in one line each, so the next walk starts from the better default.

## Output

```
Frame we were in: <X as Y>, which said the cause was <...>
<frame>: <mapping in one line> -> predicts <checkable claim> -> <command>: <result> | UNVERIFIED (<what would check it>)
... (2-4 frames)
Back home: <action, owner, measure>  (one per confirmed finding)
Paid: <frame> (<why>); did not pay: <frame> (<why>)
Next step: <one concrete action or one decision>
```

## Pitfalls

- Stopping at the pleasing restatement. If no line ends in a command and a number, the walk has not started.
- Frames chosen because they agree. Pick at least one that would blame a different part of the system.
- Carrying the metaphor into the fix. Fix in the system's terms; the frame was only for seeing.
- Walking ten frames shallowly. Two or three walked to a checked prediction beat a list.

A worked example (a land queue seen as trains, then as a gut): references/worked-example.md.

Related: /best-practices carries the four frame commands; /generalize lifts a confirmed finding to its class;
/ground-truth-cross-reference-loop checks a prediction when sources disagree.
