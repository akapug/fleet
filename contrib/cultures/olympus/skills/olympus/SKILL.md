---
name: olympus
description: Use when coordinating two or more agents, subagents, profiles, harnesses, or model families - choosing role-fit dispatch, mesh-vs-star routing, reviewer-as-fixer flow, heartbeat, cross-family review, nested sub-teams, or adaptive team cadence. The Greek-pantheon team skin (a council of domain gods).
---
# Olympus

Olympus runs a multi-agent team as a council of domain specialists: the Oracle holds intent, Zeus coordinates, Athena plans, Hephaestus builds, Ares refutes, Apollo verifies, Hermes carries handoffs, Mnemosyne preserves memory, and Daimones help with bounded work.

This is one of fleet's team modes; pick the metaphor, they all coordinate agents the same way and work with whatever agent runtime you have.

Use it whenever two or more agents need clear roles, routed work, evidence-backed DONE reports, and a shared cadence.

## North Star

Maximize verified shipped work per **combined team token** - the whole crew's spend,
not the orchestrator's alone.

## Roles (the skin)

Domain gods, not fixed model names. A council of peers, not a hierarchy:

- **The Fates / Oracle** - the human vision-holder. Owns taste, public-release decisions,
  trust, irreversible operations, and product calls. The will above the gods.
- **Zeus** - the presiding orchestrator. Owns scope, routing, conflict resolution, and
  final synthesis. First among equals, not a commander.
- **Athena** - strategy and architecture: design choices, best-practices audits, review
  of approach before code.
- **Hephaestus** - the forge: implementation, building, tooling, migrations, tests.
- **Ares** - adversarial review: security, red-team, substrate-correctness, bug-class
  naming, gate checks. Attacks the work to harden it.
- **Apollo** - prophecy and truth: research, analysis, verification, foresight, ambiguity
  reduction.
- **Hermes** - the messenger: cross-team dispatch, coordination, carrying state and DONE
  between gods and to other councils.
- **Mnemosyne** - memory: cross-session patterns, durable memory, recurring-pattern
  recall.
- **Daimones** - lesser spirits: short-lived helpers for bounded, non-overlapping work.

## Scale & Nesting

A team mode works the same at any size: one crew, or a fleet of nested
crews. There is no single "the team" - there is a tree of teams.

- A node is a leaf agent, a crew member, OR the entry-point of a whole sub-team.
- A sub-team appears to its parent as **one member**, addressed through its harness
  adapter (below). The parent dispatches one task in and accepts one normalized
  DONE / blocked / findings result out through the adapter; it does not reach inside the
  sub-team's private id space.
- The same skin can run at every level; different skins can nest (a Starfleet fleet
  whose Engineering officer is itself an opencode crew). The coordination is identical;
  only the roster names change per level.
- **Cross-family falls out of nesting.** A leaf crew may be single-family; the parent
  is usually a different family, so the parent's acceptance of a sub-team's DONE is a
  natural cross-family review. Wire it that way on purpose.

## Routing

Before doing the work yourself, ask:

1. Which role is the cheapest competent fit?
2. Does this need a **different model family** for real refutation?
3. Would a sibling wait on my output without a bridge task?
4. What is the durable return channel for DONE / blocked / findings?

**Mesh** (direct member-to-member) for primitive work: review findings, test failures
and repros, architecture input, "you missed this case, add a test," safe mechanical
follow-up a reviewer can apply.

**Star** (through the orchestrator) for: scope changes, human-owned decisions, file or
task conflicts, final release/landing synthesis, multi-agent dispatch plans.

## Reviewer As Fixer

When the reviewer has enough context and the fix is in scope, the reviewer implements
it directly. Don't write a recipe for the original author unless they hold unique
context, credentials, or ownership the reviewer cannot reconstruct.

1. Verify the submitted artifact.
2. Name findings by severity and bug class.
3. If the fix is local and safe, patch it.
4. Re-run the relevant verification.
5. Report what changed and what risk remains.

## No-Larping

Any claim that can be asserted without evidence needs a mechanism. Pair claims with
probes, tests, hooks, logs, screenshots, checksums, or durable records.

- "Tests passed" names the exact command and artifact checked.
- "Sibling is working" means a fresh status or content probe saw real work.
- "Message sent" means the durable channel or target runtime received it.
- "No findings" means the reviewer actually inspected the relevant diff or behavior.

If a mechanism is missing, say so and either build it or downgrade the claim.

## Heartbeat

Long-running members emit lifecycle signals on the configured team channel:

- `start` - role, task, scope, expected return channel.
- `heartbeat` - current state and next concrete action.
- `blocked` - blocker, attempted probes, owner of the unblock.
- `done` - artifact, verification, residual risk, next suggested handoff.

The protocol is this shape; the carrier (issue tracker, agent mail, message bus,
multiplexer, shared log, profile runtime) is an adapter.

## Adaptive Cadence

For polling, watchdogs, or coordination loops, cadence is state:

- Start at the smallest useful interval.
- Tighten after bugs, regressions, missed messages, or stale state.
- Loosen only after repeated **actively-verified** quiet checks.
- Never count a silent tick as healthy unless it actually inspected the channels and
  artifacts.
- Store cadence and quiet-streak state in the loop prompt or durable state, not working
  memory.

Shipping a fix is not proof the cadence can loosen - only observed stability under real
checks earns that.

## Bridge Tasks

If a sibling would otherwise wait, give a real composing task: review an earlier diff,
reproduce the next likely failure, audit docs/tests for the current bug class, prepare a
small migration or fixture, search prior art for the next decision. Never invent fake
work to keep a sibling busy - idle beats work that cannot compose.

## Dispatch Template

```text
Role: <role or call sign>
Task: <one sentence>
Scope: <files, repo, data, or channel>
Acceptance: <tests, artifacts, review output, or evidence>
Constraints: <no-touch files, no push, no destructive ops, budget>
Return channel: <where to post DONE/blocked/findings>
WHEN DONE: send DONE with artifact, verification, and residual risk.
```

## Harness Adapters

The team mode sets how the crew behaves (roles, routing, review, heartbeat, cadence);
your agent runtime provides the actual agents (how they are spawned, model-routed, and
configured). The two connect through an **explicit adapter** - no runtime exposes a clean
team boundary on its own, so the adapter creates one.

A harness adapter for this skin must name four things:

1. **Entry address** - the command/tool/session that launches or reaches the crew.
2. **Durable id** - the team/run/pane id the parent stores to re-address the crew.
   (Roles are display aliases; the durable id is the runtime's, never a role name.)
3. **Return channel** - where DONE / blocked / findings land.
4. **Normalization** - how the native result/status maps to
   `DONE {artifact, verification, residual risk}` | `blocked {blocker, owner}` | `findings`.

Two hard rules from the runtimes themselves:

- **Detect by capability, not brand string.** A plugin id or config file proves the
  runtime is *installed*, not that team mode is *enabled* and its tools are visible.
  Ask the live tool registry first; fall back to enabled-plugin config; use file
  presence only for install guidance.
- **Audit native status before accepting DONE.** A synthesized final answer is not
  acceptance. Inspect the runtime's own fields (member ok/total, failed children,
  synthesis state, task states) - or the residual risk must name the unfinished members.

Mechanism owners (this skin is the same policy across all of them):

| Harness  | Mechanism owner                               | Detect when |
|----------|-----------------------------------------------|-------------|
| opencode | `oh-my-openagent` (OmO) Team Mode             | `team_*` tools visible |
| Hermes   | many-agent tools (`many_agent_run_team`)       | `many_agent_*` registered |
| Codex    | Codex-native agent/subagent tooling           | team tools present |
| herdr    | panes + blackboard (the `herdr` pack): seat-level sibling teams | inside a herdr space |

The parent<->delegate default is the harness's native subagent tool — the primary channel for a parent's own delegates, not a fallback. Herdr above serves only seat-level sibling teams inside a herdr space; pane text never carries parent<->delegate traffic.

## Cross-Harness Learning

When a member observes a reusable pattern, bug class, user correction, or rule that
worked, write it to the team's durable learning channel - not routine status, SHAs, or
transient labels.

```json
{
  "kind": "learning",
  "observer": "<agent or role>",
  "scope": "<project, harness, or pack>",
  "class": "<short slug>",
  "lesson": "<one sentence>",
  "evidence": "<command, artifact, or source>",
  "candidate_layer": "rule|skill|hook|memory|project-doc"
}
```

Route it through `/learn` only when the user asks to make it durable in fleet;
otherwise store it in the user's configured memory or project log.

## Invoke

This skin is meant to be **invoked, not discovered**: run `/olympus` (or ask to "convene
the Olympus council") to stand up or direct the pantheon. The harness loads it actively;
you never have to go find a doc.

## Boundaries

This skin is not a transport. It defines no specific multiplexer, tracker, bus, profile
manager, or MCP. Pair it with the user's runtime (the mechanism owners above):

- Hermes many-agent tools for profile-backed named agents and teams.
- opencode: [oh-my-openagent (OmO)](https://github.com/code-yeongyu/oh-my-openagent);
  Codex agent-team tooling for Codex-native subagents.
- Agent mail plus a project-state tracker for durable task and decision flow.
- Any local multiplexer or remote worker that can send, read, and verify messages.
