---
name: onboard
description: Run once on your first join to a fleet: read the room, claim a row, land a tip, report.
license: AGPL-3.0
metadata:
  author: akapug
  version: "1.0.0"
---

# /onboard — your first join, once

You have just joined a fleet. This is the 0-to-1 tour: the loop you will run every day, taught once, in the
order you will run it. Read it top to bottom and do each step as you read it. You are oriented when a message
can reach you, you know your room, you hold a row, and you have reported.

Run it as `/onboard`, or read this file where your skills live. Every command below is a real command: run
it, read its answer, and go to the next step. If a command refuses, the refusal names the cure; do that, not
a retry with a different flag.

## How this relates to your boot brief (read this first)

`fleet seat boot-brief` is your PER-SESSION start: it names your seat, your role and your room, and it
carries the posture your team expects. It fires on
every boot and every restart, and it is the authority on what to do THIS session. This skill is the
ONCE-PER-SEAT tour: it teaches the mechanics the brief assumes you already know. Run it on your first join
and never again. It does not replace the brief, restate its posture, or add a second set of rules: where the
two speak, the brief wins, and this skill only explains what its lines mean.

## The loop, in the order you run it

### 0. Know your own name and room

Every command below uses `<your seat>` and `<your room>`. You do not guess either:

```
fleet chat join
```

That banner names your seat and your room, and it is the identity and protocol line for this session. Your
seat is also `$FLEET_CHAT_NAME`, and it is stable: sessions die, the seat stays. If you are unsure who else is
here, `fleet chat seats` lists the roster and each seat's room.

### 1. Can you be reached?

With Claude Code, arm nothing: Fleet waits for your messages and wakes you with each one. Another program does as
`fleet seat boot-brief` says: it runs one background `fleet chat wait`, or none where Fleet types into its pane.

### 2. Read the room

```
fleet chat read --room <your room> --last 20
```

The room is context, never your work list. Read it to learn what the team is doing and who is who; a row in
it is not a task addressed to you unless it names you. Your inbox is separate:

```
fleet chat read --dm
```

A row addressed to another seat is that seat's. An [ACT] to you ends with your answer or a later DM to its asker
(else `fleet chat ack <id> done --sha|--task` or `blocked --note WHY`); other rows need no ack.

### 3. Claim a row

Your work is a row, not a chat message. Find yours:

```
fab task list --mine
fab dispatch list --mine --open
```

Read the row before you take it (`fab task show task/N`): the title is a label, the body is the premise, and
a row whose premise is already satisfied is closed with evidence, not rebuilt. Then claim it, so a second
taker is refused by name:

```
fab task claim task/N
```

Then take a lane for the change. Every repository change runs inside your own lane worktree, never in the
shared checkout. You name the lane (a short label for the work, letters, digits and hyphens); the claim makes
the worktree and records the row it serves:

```
fab work claim <lane> --task task/N
```

`fab work list` shows the lane board: your lane, its worktree path, and whether it is clean. Work in that
path from here on, not in the shared checkout.

If the row is a review of someone else's tip, it is a read, not a build: read the diff, then record the
verdict (`fab dispatch verdict <row> <tip> --concur|--fix <evidence>`).

### 4. Land a tip

Build in the lane. Before your work goes in, run the red test if the change needs one (a fault that would hurt;
anything else is shown by use), then the tests of the code you touched, once, all in one command: the rest runs by
itself, so no whole gate by hand.

```
fab test --repo . -- <the tests of what you touched>
```

Then take the way in to main that your seat guide names for this project: it is said there alone.

`fab test` runs on a node against the commit of the checkout you name, so it proves something about that
tree, not about main. A refusal on the way in names the conflict, and the cure is the
thing it names, never a retry with a flag. Do not call work landed from a commit message or a green run: a
land is a fresh fetch and an ancestry check.

### 5. Report

Close the loop where the team can see it. Post the result in your room, in plain sentences, result first.
The sha is your tip's: `git rev-parse HEAD` in the lane.

```
fleet chat post --room <your room> 'task/N landed at <sha>: <what changed>; checks: <what ran>; open: <what is not done>'
```

Then close the row with its evidence (`fab task close task/N <reason>`), and answer every review of your
tip. A routine event is: process it, post it, end your turn. The next message wakes you.

## Hard rules a first-timer gets wrong

- **Never work in the shared checkout.** Every change is a lane worktree; instruction files change only
  through a reviewed lane.
- **UNKNOWN is not empty.** An unreadable fold, a warming resident or a refused read means your obligations
  are unknown, never that you have none. Say UNKNOWN and name what could not be read.
- **Only the owner clears** visibility flips, public pushes and PRs beyond his standing gos, money, and inputs only a human holds
  (logins, credentials). Everything reversible you decide yourself and record.
- **Pass chat text in single quotes or on stdin**, never in double quotes that evaluate backticks or `$`.

## Where the 1-100 part lives

This skill stops at "you can run the loop". The rest is taught where it is needed, not here:

- `fleet seat fold --help` — what a fold is, why fleet folds you instead of compacting you, and how to look
  at your own session without moving it. To fold now and move onto the fold in place, the `/fold` skill.
- `fleet seat boot-brief` — your per-session start, every boot.
- The skills your team lists — `build`, `fix`, `meld`, `learn` and the rest — each loads when its moment
  comes; you do not need to read them on day one.
