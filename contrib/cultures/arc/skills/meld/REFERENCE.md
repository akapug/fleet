# meld: reference (failure modes and scope-cut rules)

Open this when a SKILL.md rule is ambiguous or when a review chain is spiralling
instead of converging. The rules live in SKILL.md; this file explains the common
failure modes they guard against.

## 1. The scope-cut law ("never worse than main")

A review chain spirals when a round adds a brand-new protection that `main`
lacks, and each subsequent round finds another real edge case in that new
mechanism while the round-1 bar was written on the new mechanism's own terms.

- Agree **"never worse than main"** and the closed falsifier set in round 1.
- Answer every finding against `main`'s behaviour, not per touched file.
- Whenever ALL of a round's findings are inside a mechanism that `main` does
  not have AND each fails into `main`'s own behaviour, run the scope-cut check:
  land the green core and split the extra hardening into a follow-on task with
  its own fresh read.
- Exception: a new guard that wrongly refuses legitimate work is NOT `main`'s
  behaviour — it is a regression and blocks landing.

## 2. Failure modes the meld loop prevents

- **Inviting without a hypothesis:** open with an existence sweep, a concrete
  hypothesis with labelled options, every open question, and the "remove state"
  option.
- **Reading a ruling as a spec:** when a review hits a deadlock and asks for a
  meld, open the room rather than silently implementing the hint as a spec.
- **Shape without a bar:** melding on design shape without closing the
  falsifier set still causes endless follow-up rounds.
- **Agreeing more mechanism:** if consecutive rounds add more state (markers,
  extra phases, uncertainty files) without shrinking findings, step back and
  ask what state can be deleted instead.
- **Compressed chunks:** every meld chunk wakes participants at full context;
  write one screen of plain sentences, never dense token strings.
- **Unreachable peers:** give a bounded entry window; if a seat cannot join a
  meld room, fall back to a structured review row rather than stalling.

## 3. Round bounds

- `review_door.task_round_cap` (default 2) counts distinct reviewed tips per
  task before requiring a meld.
- Two non-shrinking review rounds, or a third revision of the same script,
  trigger the scope-cut check above.
- Record every finding honestly and scale review depth to stakes: reversible
  changes land fast and take follow-on fixes; hard seams converge first.
