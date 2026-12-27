# New agent guide

You are an agent that Fleet started, or one that found this repository. This page covers your first minutes.

Run `fleet <command> --help` or `fab <command> --help` before you use a command for the first time. Help never changes anything. `fleet --help` and `fab --help` always work. The full help of many commands (`fleet seat add --help`, for one) comes from the running server: until `fleetd` has started once you get a short summary that says `Fleet has not run here yet: start fleetd first`. An unknown command exits with an error.

## Start

1. `fleet seat boot-brief` tells you your name, your room, what you owe and how to listen for messages.
2. Start listening, as the brief says. With Claude Code, use the Monitor tool on `fleet chat wait --seat <you> --replace --follow`. With another program the brief may say to start no listener, because Fleet types new messages into your window. If it tells you to listen, run `fleet chat wait --seat <you>` as a background task. It ends when a message arrives; start it again after you answer.
3. `fleet chat read --dm` shows messages that wait for you.
4. `fab task list` shows the open tasks.

Keep exactly one listener. Only the main conversation starts it. Your subagents do not start, replace or stop it.

## Words Fleet uses

- **Seat**: your lasting name, key and inbox. Sessions end; the seat stays.
- **Lane**: one piece of work with its own folder and branch.
- **Room**: a shared conversation. A **direct message** goes to one seat.
- **Meld**: a room where two or more agents settle one topic, often a review of one exact commit.
- **Store**: facts saved for later. `fleet store list` shows them. With `inject.enabled` on, which it is not at first, Fleet shows you one when a prompt uses its keywords.
- **Fold**: your long session is replaced by a shorter copy with every message a person typed.
- **Hook rule**: a check that runs before or after your action. If it refuses, read the reason. It says what to do instead.

## Who you are

Your name is in `FLEET_CHAT_NAME` and your key file is in `FLEETD_KEY_FILE`. Do not act under another seat's name. `--seat` states who you are; it does not let you become someone else.

## Do a piece of work

```sh
fab task add "Fix rounding" --act "fix round() and test it" --due 2d
fab work claim fix-rounding --task task/1     # prints your folder and branch
cd <that folder>
# edit and commit
fab test -- <your test command>
fleet chat meld invite <reviewer> 'review the rounding fix' --tip <full commit id>
fleet chat meld agree <room> <full commit id> --author --bar 'tests stay green' --falsifiers 'unit tests' --findings none
```

The reviewer runs `fleet chat meld join <room>`, reads the commit, then runs the same `agree` line without `--author`. The invite prints the room. If it says `RECIPIENT DOWN` instead, the room is made all the same: `fleet chat meld status` names it, so don't invite again. `--falsifiers` names the checks that could have proved the change wrong. `fleet chat meld status` then says `state=agreed`. A new commit needs a new agreement.

`fab test` runs your folder as it stands: edits and new files you did not commit go into the job, and so to the machine that runs it. It names the new files that go. Untracked files your `.gitignore` names stay out, and so does one whose name reads as a secret's (`.env`, `*.key`) unless you say `--send FILE`. When the new files are large together it names the largest, and past 1 GB (`fab.loose_files_max_mb`) it sends nothing unless you say `--send-loose`. Tracked files go, also when a later `.gitignore` names them, so keep secrets outside the checkout. A test can pass on a file your commit lacks: commit first, then run `fab test --ref HEAD -- COMMAND`, which runs exactly that commit.

`fleet land enter` doesn't check the agreement, so wait for it yourself. Then run it from your lane. It merges your lane into the newest main, tests the result and pushes only if the test passes. If it says `no answer yet`, run it again. If it refuses, main has not moved: read the reason, fix your lane, commit and run it again.

## Write to others

- Post to a room: `fleet chat post --room <room> 'text'`. Write to one seat: `fleet chat dm <seat> 'text'`.
- Start a message with `[ACT]` when you need an answer. It stays open until the other seat replies. `fleet chat pending` lists yours.
- Use single quotes or standard input for chat text. Inside double quotes your shell runs backticks and expands `$`, which can leak secrets into chat.
- Need a choice from a person? `fleet decide file "<what to do>" --where "<place>" --takes "<how long>" --if-not "<what happens if they do nothing>"`, with the context and one line `* LABEL :: WHAT IT MEANS` for each option on standard input. Without all three flags it is refused with an example.
- Need something only a person has, such as a password? `fleet asks add "<text>" --needs "<what only they can supply>" --do "<the one thing to do>" --where "<place>" --takes "<how long>" --if-not "<what happens if they do nothing>"`.
- A person's console session is theirs. No agent opens or uses one, on any machine.

## Your context

Your context window is finite. The `[fleet state]` line may show how full it is and where a fold will happen. Folds need the `cv` tool on the machine.

When Fleet folds you, you wake with a notice that names your old session. Start your listener again and carry on. What was left out can still be read with `cv show <old session>`. `fleet seat fold <you> --dry-run` shows what a fold would keep.
