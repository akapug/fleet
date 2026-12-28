---
name: hillclimb
description: Use to hillclimb or optimize anything ("how far can it go?"), and when asked which model to run on a card and how fast.
license: AGPL-3.0
---

# /hillclimb - from the best we have toward the best there can be

**ABHC, always be hillclimbing**: a number reached is the base of the next step, not the end.

A hillclimb raises one thing that matters, in steps that each hold, until what stops it is known. It works for speed, cost,
quality, a flaky test suite, a habit, a sales page. Unlike "try some improvements" it knows its **ceiling**, never loses its
**best**, and **does not end by itself**.

A comparison is not a hillclimb. "A beats B" is where the next step starts: what does A do that B could take over?

**Small ask** ("make this function faster")? Answer the four questions in four lines, do one step, stop.
**The speed of a model server?** Use `/inference-optimisation` beside this page.
**"Which model should I run on my card, and how fast?"** Memory and web lists are often a year old. First `fleet upgrades run hillclimb`
(those four words alone): it says how to unpack the Hillclimb tool. Then, in its folder, `python3 -m hillclimb pick --card "RTX 4070" --memory 32`
names the model, the file, the speed and the line that starts it.

## Before the first step (minutes, not hours)

1. **The hill.** One number, the real use it stands for, and the aim above it. Show once, on a few real cases,
   that the number carries that use, and that whoever or whatever judges it gets known cases right; otherwise you climb a
   stand-in. A waiting time begins where the person begins to wait and ends where they stop. Say on what it was measured:
   a number from a toy or a quiet box is a forecast for the real one, not a base. Add what must not get worse (quality,
   cost, safety, somebody else's machine). If the person gave no number, choose one, say so, and start.
2. **The base.** Who climbed here before? The best ever and how it was reached, what was tried, what killed it. Start from the
   best known setup, never from the default. A dead lever stays dead unless you can name what has changed since. And who else
   turns this knob: a person, a program, another climber? Two hands on one lever make every measurement worthless; agree on one.
3. **The ceiling.** What could it be at most, by arithmetic, physics or the best anybody has shown? Say how you know,
   and work it out for the load you really serve. Count it over all cases: one taken from picked cases (the good, the
   solved, the short) is too high, so say which were left out. For things people judge (a page, a text), it is the best
   example you can find, and the measure is blind pairs.
   **A missing program is not a ceiling.** "Not supported" means: write the piece, and say how big it is. A real ceiling is
   hardware, physics, or a right that belongs to a person.
4. **The gap, in parts.** Split the distance between base and ceiling into pieces that add up, measured in the real use and
   not only in a clean test. The largest piece says where to work. Never climb on a total alone. Mark pieces that could run
   at the same time, inside a wait that has to be there anyway.

Say also **what the climb may cost** (money, tokens, machine hours, other people's waiting) and when a step costs more than it
brings. That is where you rest it, not where you declare the top.

## The step

```
largest part of the gap -> levers -> best whole bundle + forecast -> cheapest probe -> measure sum (ablate only on shortfall) -> keep or drop -> camp -> again
```

- **Levers, wide first: every lever is fair game, always (ELFGA).** "No quick lever left" means a slow one: write the kernel, fork the
  engine, change the model, do less, deal the work out anew. If the parts already name the lever, take it. Otherwise find three of different kinds. How
  could the largest part cost nothing: not done, done once, already known, done elsewhere, done behind? Look for a factor of
  ten before three percent: at what others published, what you own that stands idle, what worked on a neighbouring hill, a
  tool you write or fork yourself.
- **Combine the best whole bundle first, then tease apart.** When several levers look good, run the best whole bundle
  first with what each part should bring, and compare the sum with what came. Ablate (take parts back out, the most
  suspect first) only where the sum falls short. Run one change at a time only where harm cannot be undone or the sum
  cannot be read.
- **Tries of one kind count as one lever.** A guide, a hint and a better worded hint are all "telling them". If telling failed
  twice, change the kind: do it for them, or remove the choice.
- **Forecast before the run.** The expected number, its range, how long the thing needs to answer a change, and what would
  prove you wrong. A miss is a finding: correct your picture before the next lever.
- **Cheapest probe that could kill it.** Can answers already saved judge it, free: replay, rejudge, recount? A machine, a person or a
  new run only for what they cannot answer, then one plain use by eye or ear before anything is built out. If the
  first item already shows the wrong setup, stop there.
- **Measure against the current best,** side by side, until the difference is larger than the noise (run the same thing against
  itself first: that spread is the noise). Check that the result is right and that every guard still holds: a gain that comes
  from a weaker check is a loss, and a surprisingly good number is usually broken.
- **Let it settle.** Turn nothing again before it has had time to answer: a step taken back sooner is a swing, not a climb.
- **Keep or drop by the rule you wrote before.** Keep what clears the bar; ablate only what drags the bundle down.
- **Camp.** Before climbing on, make the gain permanent: in real use, with a way back, in the record. Read the gain back where
  it acts, not where you wrote it.
- **Record it with the Hillclimb tool,** whatever you climb. In the tool's folder `python3 -m hillclimb init NAME` starts, and says each
  next step: `add` a number, `predict` before a try, `close` it with the reason, ask `next`. Not there? Keep these in `hillclimb.md`.
  Fleet says how to get it: `fleet upgrades run hillclimb`.
- **Put a watch on it.** Most bests are lost to somebody else's change. Write down who is told, and how soon, if it falls.

## What keeps a climb alive

- **One serves, one climbs.** Where you can, keep the best version at work and climb on a second one. Every win moves over
  with a rollback, and the real use tells you what to climb next.
- **With helpers,** one holds the hill, the base and the camp; each of the others holds one lever, never two on the same.
- **It has an owner, a next step and a row in the task list.** When attention goes elsewhere, hand it over or write "paused,
  because, until".
- **A target is a waypoint, not a gate.** Do not discard a route because its first forecast misses a round number; say what
  it would take.
- **Watch the measure.** If the number rises and the real use does not get better, the number is wrong. Change it, openly.
- **If you correct the same thing by hand again and again,** the hand stands in for a missing part. Build that part next.

## When it stops moving

Three levers of different kinds in a row inside the noise: a plateau, not the top. Change the route, not the hill:

1. Measure the parts again: the largest one has usually changed.
2. Question the picture, ask another model family, or hunt the cause together (Fleet: `fleet chat meld`).
3. Look outside again.
4. Still nothing: rest it, honestly. Write the best, the ceiling, the part that stops it with its evidence, and **what would
   reopen it**.

## Telling the person

Start with yes or no. Then, in plain words: **where we are** (before, now, out of how much), **what lifted it**, **what stops it
now**, **what comes next**; measured or forecast, each marked. If a height cannot be reached this way, say so with the
arithmetic and name the route that could. If they ask the same thing again, your last answer hid a no, or your number is not
theirs: say which.

Worked examples in six fields, with their mistakes: references/examples.md.
