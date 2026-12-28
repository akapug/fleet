---
name: launch-readiness
description: Making a public repo launch-ready; readers from several families, agreed fixes, gates and a CalVer tag.
license: AGPL-3.0
---

# Launch readiness

A launch is ready when people who know nothing about us can read the public
face and use the repo. This skill measures that with readers, fixes forward
until the scores stop rising, and tags the release.

## Authority first

- A public push or a release is owner-only. It is allowed here only when the
  owner pre-approved THIS launch, and that approval is posted in the room.
  Without it, stop at a ready tip and ask once: on the publish card, put the
  standing form (`OWNER/REPO`, so later updates go out by themselves) as the
  first choice and the dated form (`push:OWNER/REPO@<RFC3339>`) second.
- The owner reads only the public face (README, the landing page), as a
  naive user. Engineering residuals are ours. Never hand them to the owner.

## Defaults

State the values used for one launch in the room's first post:

| Parameter | Default | Meaning |
|---|---|---|
| bar | 90 | Score every reader must reach on both axes |
| min_families | 3 | Model families reading at once |
| min_local_readers | 1 | Local longtail readers on top of those |
| room_prefix | launch | Room name is `<prefix>-<repo>-<version>` |

## 1. Open one room

Open one plain chat room per launch, not pair melds (a standing room has no
round cap). The first post holds:

- his standing go or a go for this release, by record id; do not ask again where one covers it;
- the bar: every reader scores at least the target bar on both axes,
  OR the room gives an evidence-backed answer to every remaining objection;
- who is the integrator, and the exact starting tip.

The two axes:
- **HUMAN**: a naive enthusiast reads the public face. Is it clear, honest
  and useful?
- **AGENT**: the reader's agent reproduces the claims from the repo alone,
  with no help from us.

## 2. Run the readers at once

Seat at least `min_families` model families plus
`min_local_readers` local longtail models, all at the same time. Each reader:

- scores at an EXACT tip it checked out itself, and names that sha;
- measures, never copies a score or a claim from a message;
- lists each objection with the file and line it read.

Local readers find real navigation gaps but usually cannot reproduce. Count
their AGENT score as a navigation score, not as a reproduction score.

## 3. Fix forward through one integrator

- One integrator commits and pushes each agreed improvement at once.
- Readers post diffs that apply cleanly to the current tip. No FIX ping-pong,
  no branch-then-merge.
- Readers address the integrator directly in the room. The convener does not
  relay rows; relaying burns tokens and adds a wait.
- After each push, readers re-score at the new tip.

## 4. Machine gates before every push

1. **Privacy scan** with an admitted-hits file. Each admitted entry carries
   a reason. Any hit not in the file refuses the push.
2. **Link and accuracy checker** that fails when the content is wrong.
   Readers mutate a page or the checker to prove it can fail. A checker
   that stays green on a mutation is vacuous; fix it before trusting it.
3. **The repo's own tests**, whole suite, at the tip being pushed.

A red gate blocks the push. Fix it; never skip it.

## 5. Tag at the plateau

When scores stop rising across a full re-read, cut the release: a CalVer tag
plus a CHANGELOG entry. Wrap rule: the tag cuts at the plateau. A cure that
arrives later goes into the next tag, not this one.

A reader still below the bar at the plateau is not a reason to wait. State
each residual gap plainly on the public page it concerns, then tag.

## Note on falling scores

A reader can get stricter as it reproduces more, so a falling score between
rounds can mean a deeper read rather than a regression. Readers still below
the bar at the plateau have their residual gaps stated plainly on the public
pages they concern.

## Cross-refs

- `meld`: for a disputed design inside the launch, not for the launch itself.
- `devops`: history scrub when a privacy hit is already in git.
