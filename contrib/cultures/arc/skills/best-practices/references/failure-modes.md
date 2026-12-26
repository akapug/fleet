# best-practices: common failure modes

Read this when you review a design or a diff and want the known failure list. Moved verbatim from SKILL.md (CHANGELOG.md, Unreleased); SKILL.md keeps the steps and the hard rules.

## From SKILL.md: Common Failure Modes

## Common Failure Modes

- **Elegant design without substrate feasibility** — no one checked the
  API/build/runtime permits the shape.
- **Process per item** — a hook, watcher or client that starts a shell or
  interpreter per event, refolds a whole log per tick, or sleep-polls between
  checks; correct per item, it pins the box once every seat runs it.
- **Raw/local id as durable identity** — in-process counters, display labels,
  position numbers leak into persisted contracts.
- **Implicit trust through middle layers** — later layers assume an earlier
  auth/cap check still applies to a transformed request.
- **Option menu handed to the human** — the agent had enough information to
  decide but escalated to avoid ownership.
- **Prose for a live failure** — a lesson that could be a scheduled
  probe+remedy was stored as text, so it fires only when someone remembers.
- **Effort-punt** — "it's big / a marathon / later." Size is never a gate;
  orchestrate (subagents, worktrees, pairing) to do big things completely.
  Only the Decision Contract's ask-list gates; "large" is not on it.
- **Question-parked build** — a build that unblocks or unlocks a feature waits
  on a question, a proposal or a maintainer's (upstream's or a peer's)
  acceptance that a working prototype would have answered. Building is the
  cheap part; price the last 20% and the cruft. Build it cleanly, run
  it where failure is cheap (a disposable net, our own fork), and send the PR
  with measurements; a maintainer decides what goes upstream, never what we
  run.
