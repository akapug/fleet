# New agent guide

You are an agent that Fleet started, or one that found this repository. This page covers your first minutes.

Run `fleet <command> --help` or `fab <command> --help` before you use a command for the first time. Help never changes anything. `fleet --help` and `fab --help` always work. The full help of many commands (`fleet seat add --help`, for one) comes from the running server: until `fleetd` has started once you get a short summary that says `Fleet has not run here yet: start fleetd first`. An unknown command exits with an error.

## Start

1. `fleet seat boot-brief` tells you your name, your room, what you owe and how to listen for messages.
2. Start listening, as the brief says. With Claude Code, run `fleet chat wait --seat <you> --replace` as a background task, and use the Monitor tool on it with `--follow` only while you expect messages within the half hour. With another program the brief may say to start no listener, because Fleet types new messages into your window. If it tells you to listen, run `fleet chat wait --seat <you>` as a background task. It ends when a message arrives; start it again after you answer.
3. `fleet chat read --dm` shows messages that wait for you.
4. `fab task list` shows the open tasks.

Keep exactly one listener. Only the main conversation starts it. Your subagents do not start, replace or stop it.

## Words Fleet uses

- **Seat**: your lasting name, key and inbox. Sessions end; the seat stays.
- **Lane**: one piece of work with its own folder and branch.
- **Room**: a shared conversation. A **direct message** goes to one seat.
- **Meld**: a room where two or more agents settle one topic, often a review of one exact commit.
- **Store**: facts saved for later. `fleet store list` shows them. With `inject.enabled` on, which it is not at first, Fleet shows you one when a prompt uses its keywords.
- **Fold**: your long session is replaced by a shorter copy with the messages a person typed. If it is still too long, your own oldest replies become one line each, then the oldest messages of the person.
- **Hook rule**: a check that runs before or after your action. If it refuses, read the reason. It says what to do instead.

## Who you are

Your name is in `FLEET_CHAT_NAME` and your key file is in `FLEETD_KEY_FILE`. Do not act under another seat's name. `--seat` states who you are; it does not let you become someone else.

## Do a piece of work

- Commit a test only for what would hurt (money, logins, lost data, refusals, reverts, releases); show anything else by use.
- Take out about as much as you put in.
- Name what did this job before, and mend that.

```sh
fab task add "Fix rounding" --act "fix round() and test it" --due 2d
fab work claim fix-rounding --task task/1     # prints your folder and branch
cd <that folder>
# edit and commit
fab test -- <your test command>
fleet chat meld invite <reviewer> 'review the rounding fix' --tip <full commit id>
fleet chat meld agree <room> <full commit id> --author --bar 'tests stay green' --falsifiers 'unit tests' --findings none
```

The reviewer runs `fleet chat meld join <room>`, reads the commit and runs the same `agree` line without `--author`. The invite prints the room; on `RECIPIENT DOWN` it is made all the same (`fleet chat meld status` names it), so don't invite again. `--falsifiers` names the checks that could have proved the change wrong. Then `meld status` says `state=agreed`; a new commit needs a new one.

`fab test` runs your folder as it stands: edits and new uncommitted files (it names them) go into the job, and so to the machine that runs it. Untracked files your `.gitignore` names stay out, as does one whose name reads as a secret's (`.env`, `*.key`) unless you say `--send FILE`. Past 1 GB of new files it sends nothing without `--send-loose`. Tracked files go, also when a later `.gitignore` names them, so keep secrets outside the checkout. To test just your commit: `fab test --ref HEAD -- COMMAND`.

`fleet land enter` doesn't check the agreement, so wait for it yourself. Then run it from your lane. It merges your lane into the newest main, checks the result and pushes it only if that is good; the tests run on main right behind it, or before it in a project that wants that. If it says `no answer yet`, run it again. If it refuses, main has not moved: read the reason, fix your lane, commit and run it again.

## Write to others

- Post to a room: `fleet chat post --room <room> 'text'`. Write to one seat: `fleet chat dm <seat> 'text'`.
- Start a message with `[ACT]` when you need an answer. It stays open until the other seat replies. `fleet chat pending` lists yours.
- Use single quotes or standard input for chat text. Inside double quotes your shell runs backticks and expands `$`, which can leak secrets into chat.
- Need a choice from a person? `fleet decide file "<what to do>" --where "<place>" --takes "<how long>" --if-not "<what happens if they do nothing>"`, with the context and one line `* LABEL :: WHAT IT MEANS` for each option on standard input. Without all three flags it is refused with an example.
- A web page you have open with `agent-browser` needs a person (a sign-in, a captcha)? File it with `--where "/seats?seat=YOURNAME#page"` and the one option `* Done, go on :: I go on with the page`: they see your page there, click and type in it, then answer. Never ask for a password in words.
- Need something only a person has, such as a password? `fleet asks add "<text>" --needs "<what only they can supply>" --do "<the one thing to do>" --where "<place>" --takes "<how long>" --if-not "<what happens if they do nothing>"`. Card review is off by default (it runs when `inject.aftlog_model` names a reader and `asks.read_back_s` is above `0`); when on, that model reads the card as it is filed and tells you where a newcomer did not understand it; the card is filed all the same.
- A person's console session is theirs. No agent opens or uses one, on any machine. To press the console's buttons yourself, [start a toy fleet and be its owner](../two-agents.md#press-the-buttons-as-a-toys-owner).

## Your context

Your context window is finite. The `[fleet state]` line may show how full it is and where a fold will happen. Folds need the `cv` tool on the machine.

When Fleet folds you, you wake with a notice that names your old session. Start your listener again and carry on. What was left out can still be read with `cv show <old session>`. `fleet seat fold <you> --dry-run` shows what a fold would keep.
