---
name: construction
description: >
  The construction team skin - the construction metaphor. Use when coordinating two or more agents and
  you want the construction voice (owner/architect, foreman, leader, crew) rather than a different skin.
  This is the reference skin: it maps the engine's abstract role ladder to construction vocabulary,
  opens with a short setup grill-me, and supplies the dev-process overlay. Every other skin pack
  (starfleet, olympus, ...) is structurally identical to this - copy it to author a new domain skin.
license: AGPL-3.0
metadata:
  author: fleet
  version: "1.0.0"
---

# Construction - the default skin

fleet's engine is **metaphor-neutral**: it speaks an abstract role ladder by scope. A skin is a 1:1
mapping of that ladder onto a domain's vocabulary, plus a setup interview and a process overlay.
Construction is the default skin - and the worked example any new skin copies.

## Role-ladder mapping (the skin's core)

| engine (abstract, by scope) | construction (this skin) | runs |
|---|---|---|
| human (you) | **owner / architect** | the vision; talks to the foreman |
| meta-coordinator (many teams) | **foreman** | `/manage-teams` |
| team-coordinator (one team) | **leader** | `/lead` |
| worker | **crew** (tradespeople) | `/build` |
| cross-cutting reviewer | **inspector** | author != reviewer review |

Events/artifacts reskin too: the whiteboard = "the plans"; the holistic rollup (the team standup) =
"the site walk"; a slice = "a work order". The human's title (owner/architect) is display only - flavor,
not behavior.

## Setup grill-me (every skin opens with one)

On first use, confirm the metaphor fits the user (one question at a time, recommend a default):
1. Your seat: **owner** (sets scope, lets the crew build) or **architect** (hands-on design)? (default: owner)
2. Scale: a single **crew** (one team) or a **site** with a foreman over several crews? (default: match
   the number of teams detected)
3. Vocabulary intensity: full construction voice, or light (just the role labels)? (default: light)
Then hand off to `/build` (the engine), with this skin's labels in effect.

## Process overlay

Construction runs the default **dev-process** (the software-dev domain process) - this skin does not
change the process, only the vocabulary. A non-dev domain skin (e.g. movie-production) would also ship
a `<domain>-process` overlay; construction inherits dev-process as the base.

## Authoring a new skin (this file is the template)

Copy this pack: change the role-ladder mapping table, the setup grill-me's domain questions, and
(if non-dev) add a domain-process overlay. The engine + `/build`/`/lead`/`/manage-teams` are unchanged -
that is compose-don't-fork: the skin is pure overlay.

## Cross-refs

- `/build`, `/lead`, `/manage-teams` - the engine this skin labels.
- `starfleet`, `olympus`, ... - peer skins (same structure, different metaphor).
