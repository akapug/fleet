# build: +commands

Read this when a prompt starts with `+task`, `+do`, `+fix`, `+clue`, `+coach` or another `+verb`. Moved verbatim from SKILL.md (CHANGELOG.md, Unreleased); SKILL.md keeps the steps and the hard rules.

## From SKILL.md: +commands

## +commands

Use `+task`, `+do`, `+fix`, `+clue`, and `+coach` as compact tactical prefixes at the start of a user
prompt. They are not separate storage or command machinery; the reflex recognizer maps them onto
existing fleet and Fab primitives:

- `+task`: file the payload as a task.
- `+task+do` or `+do`: execute the payload this turn.
- `+fix` or `+task+fix`: treat the payload as a bug-task and enter `/fix`.
- `+clue` or `+task+clue`: attach the payload as evidence/context for the current work or task.
- `+coach` (inline `/coach`): the teaching front door - run the 4-step optimal-placement GATE (stop /
  optimal-place / no-cruft / simplify) and land the steer at the right layer (default lane = prior).
  `+canon` is its alias; `+premise` / `+prior` are its direct prior-ledger flavors.

Unknown `+verb` prefixes fail soft with a one-line explanation. Non-leading uses such as `a +task
later` are plain text.
