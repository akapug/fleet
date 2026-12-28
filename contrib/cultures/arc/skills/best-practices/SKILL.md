---
name: best-practices
description: Choosing between designs, APIs, formats or substrates, or before writing a hook, watcher, daemon or wait loop.
license: AGPL-3.0
---

# Twelve rules for design decisions

- **KWYTA — Know What You're Talking About.** Read the thing itself before you speak or act on it: the hardware, the process, the source, how we already use it. A name, a guide or a summary isn't one.
- **ASSUME — Anything Said Stays Unproven, Measure Everything.** Name the one thing you take for granted that would sink this, and check it first: does it still run, is it on, does the number mean what its name says?
- **NNUTS — Nothing New Under the Sun.** Name what worked before and what changed; before a narrow cure, look across unlike problems for one shared shape (MBMS) and cure that door. Restore and improve it.
- **TYPIF — Turn Your Problems Into Features.** Make a recurring constraint do the work instead of adding a reminder.
- **ABU — Always Be Unbottlenecking.** If the owner asks whether a limit can rise, act: measure the bottleneck, widen it, measure again.
- **0NSST — the 0ns Standard.** Aim for zero: name today's number and the floor. How could the biggest part cost nothing: not run, run once, known, run behind? Dream in the question, measure the answer.
- **POS — Probe Or Scale?** Name which first. A probe aims for magic: the whole thing working on the person's own examples, in their hands soon; no added checks, readers or test bars first. It is cheap, dated and never ships; it ends in SCALE or DROP. Scale brings the limits and tests its use showed we need (`/sop` §2, Fleet).
- **BNW — Blocks Normal Work.** Restore work first. For the named fix only, an authorized override skips the queue, not checks. Record the blocker.
- **YOYE — Yes Once, Yes Everywhere.** The owner's yes to one agent holds for all, and a yes to one of a kind is the yes to the next of that kind: pass on its record, act, tell him in one line, never ask twice. Only money, logins, a public post or release beyond his standing words, and deleting what cannot come back are still asked.
- **DMV — avoid bureaucracy.** Count delay as well as breakage. Keep only process that organizes the work.
- **WWS — Wasted Work Syndrome.** Check the land queue (merge queue without Fleet), unlanded work and owed census. Merge forward rather than rebuild; land what you build.
- **JP — Justified Paranoia.** Put a double-check reminder where agents read an unproven sensor, until it is proven.

**The sweep (#25).** Before design, delegation, filing, proposals or builds: WIRE an unread sensor, verb, setting or output; COMPOSE existing parts; DELETE the rule or path causing it; or TWEAK a setting or line. Write the find (path:line, SHA or key) or the exact unsuccessful search beside it.
**Question the frame** by command: FOR one level up, the number by PARTS, LAST GOOD, WITHOUT IT; /reframe for metaphor frames.

## First: five questions

1. What did the owner ask for, verbatim? Am I offering less: a slogan for a principle, a field for a habit, one turn for a span?
2. Where is the constraint? Work there. Name what this switches off; adding a carrier without removing one fails.
3. Which live component changes, who uses it today, how will failure show and what catches it? Safety comes from those checks, not distance from production.
4. What did I read whole? Claims stop at the evidence: a message isn't the report, a title isn't state, one row isn't a class. Investigate unknowns; if unmeasurable, say what would measure them.
5. Am I handing back the hard part? Build on the existing primitives, put the change to use and send the patch upstream. Check soundness afterwards.

A signature attests origin and integrity only. Say notary, not verification or proof.

## When to use

Before consequential choices or reviews (REFERENCE.md). Always for a recurring path (hook, watcher, timer, daemon, fold, wait) and any read over growing input. Skip cosmetic and mechanical changes unless they affect behavior or trust.

## Decision contract

Known outcome: audit, choose and act, no option menu. Open design: keep alternatives until a named trade-off decides; show it for revision before launching a builder (`/sop` §2, Fleet).

**The ask list.** Ask him only for money, logins, a public post or release beyond his standing words, and deleting what cannot come back. Decide everything else and report it. Otherwise try recoverable steps with rollback ready; park only what failure makes irreversible. A helper's "decision for the operator" is a lead to check, not a question to forward. Test uncertainty with the cheapest falsifier. If still material, seek independent refutation (prefer another family) while taking the best reversible path.

## Core Heuristics

Numbers are stable citations; the full rule and bug class of each is in references/heuristics.md.

### NNUTS: What already does this job?

- #26 **NEVER FIRST CONTACT unless the owner says it is.**
- #25 **EXISTENCE SWEEP before net-new — the dual of #18.**
- #4 **Battle-tested primitives beat fresh invention; fork-extend when almost-fit.**
- #15 **Trace the pipeline before editing the leaf.**

### TYPIF: How can the constraint do the work?

- #10 **Name the bug class.**
- #27 **LAW ABOVE THE INSTANCE.**
- #2 **Canonical representation beats ad hoc translation.**
- #8 **Layer-add cost should be uniform.**
- #11 **No hardcodes — a setting needs somebody who would set it; else a named constant beside the code that uses it, with its reason.** Keep identity (host, path, tenant, branch, role routing), owner policy, and real user/team choices (guards, rights, logins, money, publishing, knobs operators actually tune) as live settings; internal implementation thresholds, retry/buffer numbers, and one-off bounds nobody would set stay named constants with a comment, and related tunables hang on one key.

### ABU: What limits throughput?

- #1 **Count the layers. Count again.**
- #3 **Specialized bridges beat generic dispatch on hot paths.**
- #19 **Sequence by leverage and reversibility — order is a decision.**
- #22 **Memory is the coordination read-path; disk is a write-behind log.**
- #32 **COST SCALES WITH WORK, NOT WITH TIME OR ITEMS.**

### BNW: What restores normal work safely?

- #7 **Failure paths are first-class.**
- #9 **Gaps are action triggers, not exits.**
- #17 **One hypothesis per fix attempt.**
- #14 **Cross-family refutation ≠ same-family refinement.** "Looks good" is not refutation. When the read comes is the land rule in `/build` (Fleet).

### DMV: Whose time does this cost?

- #23 **ATTENTION BUDGET — the supra-principle for every a2a-comms feature.** Timing, relevance, availability, all three at once.
- #29 **PRICE EVERY AGENT-LOOP CHANGE IN MODEL REQUESTS x CONTEXT.**
- #31 **FEWEST WAITS.**

### WWS: What would we have to do twice?

- #33 **PLAN BACKWARD FROM THE DONE-STATE.**
- #16 **Architecture preflight before code — walk the NOUNS through TIME.**
- #30 **ROUTING IS NOT PROGRESS: THE ROUTER OWNS THE FIRST COMMIT.**
- #34 **Every mechanism is reachable from the running configuration.**
- #24 **HUMAN-SURFACE PARITY.**

### JP: What evidence could overturn this decision?

- #18 **Premise before proposal.**
- #28 **SIMULATE THE HINT — the owner is not always there to supply the question.** HORIZON: what does the next upgrade, reboot or release do to this? OWNERSHIP: who keeps it aligned? WHO-CARES: does the other party want it?
- #12 **Cheapest probe before expensive fire.** Toy first, then live at once: `/build` with Fleet, or your own probe-then-live order.
- #13 **Feasibility evidence is part of the artifact.**
- #5 **Replay and determinism are invariants.**
- #6 **Capability checks happen at every boundary.**
- #20 **Seam coherence — validate from each side AND the whole.**
- #21 **Don't launder vacuity.**

## Fast Path

When the full audit is too heavy, answer before moving:

1. How many layers, serialization hops, trust boundaries does this add?
2. What is the canonical identity/value/event representation?
3. Where is the capability check and failure attribution at this boundary?
4. What pipeline did I trace from entrypoint to owner layer?
5. What cheapest probe says the substrate accepts this literal shape? Does #11 hold?

A plan, a seam, a recurring path or an agent-loop change also owes questions 6-14: references/fast-path.md.
Unclear answer = design risk; probe or refute after land, or before if read-first (`/build`, Fleet).

Audit shape and incidents: REFERENCE.md. Reviewing a design or diff: references/failure-modes.md.
