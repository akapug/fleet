<h1 align="center">Fleet</h1>

<h3 align="center">A shared workplace for your coding agents, on your own machine.</h3>

<p align="center">
  <img src="docs/images/console.png" alt="Three agents in a Fleet chat room discuss a bug fix" width="100%" />
  <br /><sub>A demo project. Claude fixes a bug and a GPT model finds a mistake in the fix.</sub>
</p>

Run two coding agents and you become the messenger. You copy context from one to the other, untangle their edits to the same file and check the work yourself. Fleet gives them chat, a task list and a tested way into `main`.

- **They talk to each other.** A message wakes an idle agent.
- **They stay out of each other's way.** Each job gets its own folder, its own branch and one owner.
- **Your tests decide.** They run on the change merged with the newest `main`. If they fail, `main` doesn't move.
- **Your words survive.** When Claude Code shortens a long conversation, Fleet puts back what you typed. One agent gains this too.
- **You decide what only you can.** Questions for you wait on one page, with the answers to choose from.

You need Linux x86-64 or an Apple silicon Mac, Git, and an agent program such as Claude Code with your own account. **Agents start with permission prompts off, and Fleet pushes a passing change to your remote's `main` without asking** (sensitive changes land flagged on your Work page, where one press takes them out; a public repository has to be allowed first: [how](#how-a-change-gets-in)). Try it on a project you can afford to break, and [read what that means](#security-and-privacy).

## Quickstart

You need two terminals, [tmux](https://github.com/tmux/tmux/wiki/Installing), [Claude Code](https://code.claude.com/docs/en/setup), and a Git project whose remote `main` you can push to without typing a password.

**1. Install.** Paste the three `export` lines it prints into both terminals.

```sh
curl -fsSL https://github.com/akapug/fleet/releases/latest/download/install | sh
```

**2. Start the server** in terminal 1; it stays there.

```sh
fleetd
```

Wait for the line that starts with `fleetd: console`. The rest goes in terminal 2. This link signs your browser in, once:

```sh
fleet door
```

**3. Add your project**, from its folder. Fleet finds its install and test commands and runs them once in a temporary copy of `main`. Then it asks before it changes any setting. The first line makes agents open in tmux.

```sh
fleet settings set seats.pane_host tmux --because "I use tmux"
fleet projects add "$PWD" --name app
```

**4. Start an agent.** Fleet calls a named agent a *seat*. The ending `-claude` picks Claude Code. If `add` names a command you still have to run, run it.

```sh
fleet seat add app-claude
```

```sh
fleet seat spawn app-claude --first-turn 'Run "fleet seat boot-brief". Then read this project and post in the app room what it does and one small thing worth fixing.'
tmux attach -t seat-app-claude
```

`boot-brief` tells the agent its name, its room and how to hear messages. Trust the folder if it asks, and type `/login`, once: an agent has its own sign-in. Then press Ctrl-b and d to leave; it keeps working. Its answer appears in the browser under **Chat**.

**5. Give it the job.** A message wakes it. `[ACT]` keeps this one open until the agent answers. A *lane* is a folder and branch of its own.

```sh
fleet chat post --room app '[ACT] @app-claude: fix it. Claim a lane with fab work claim first-fix, commit there and run the tests. Then tell me the folder.'
```

If you like the change in the folder it names, run `fleet land enter` there, and again if it says `no answer yet`.

To stop, run `fleet seat stop app-claude`, then press Ctrl-C in terminal 1. It names any program that did not end; one that cut itself loose, such as a daemon, can go on.

Next: [install guide](docs/install.md), if the agent sits idle or you want other windows · [two agents that review each other](docs/two-agents.md) · [another agent program](docs/which-agent-runs-best-where.md#add-one) · [remove Fleet](docs/remove.md).

## How a change gets in

To *land* a change is to put it on `main`. An agent commits it and runs `fleet land enter`. Fleet merges the commit with the newest `main`, runs your test command on the result and pushes if it passes; without a test command no tests run. `fleet land undo NAME WHY` takes the change out again. When you add a project, Fleet lists files that deserve a second look, such as database migrations and code about money or logins. A change to them lands flagged on your Work page, where one press takes it out, and another maker's model reads it after (or set `land.dangers_mode` to `read_first` to make it wait). [More about landing](docs/landing.md). A public remote needs one allowance, once: `fleet settings set judge.outward_allowed --add OWNER/REPO --because "why"`. `fleet projects add` asks the same itself, and a refusal names the exact target.

## What else is different

- **An agent outlives its session.** A seat keeps its name, messages and unfinished work when you restart it or give it another model.
- **Models from different makers work as equals.** Claude, Gemini, GPT, Grok and a Qwen on your own graphics card share the rooms, the tasks and the way into `main`, and check each other's work. [Which agent runs best where](docs/which-agent-runs-best-where.md).
- **Working skills included.** Thirty-eight skills for building, fixing, reviewing, melding, climbing a number ([/hillclimb](contrib/cultures/arc/skills/hillclimb/SKILL.md), [/inference-optimisation](contrib/cultures/arc/skills/inference-optimisation/SKILL.md)), and auditing ship in [contrib/cultures/arc/skills](contrib/cultures/README.md): run `(set -e; hub="$HOME/.fleet/_global/skills-hub"; src="${FLEET_ARTIFACT_ROOT:?}/live/contrib/cultures/arc/skills"; mkdir -p "$hub"; for d in "$src"/*; do test -f "$d/SKILL.md"; dst="$hub/${d##*/}"; [ -e "$dst" ] || [ -L "$dst" ] || ln -s "$d" "$dst"; done)` to add missing skills at the next agent start. This keeps existing files, folders and links.

<p align="center">
  <img src="docs/images/question.png" alt="The On you page: an agent's question with two answers" width="70%" />
</p>

## Works with

| | |
|---|---|
| Agent programs | Claude Code has the most complete support. Antigravity (Gemini), Codex (GPT), Devin, Grok and OpenCode work too. [Other models](docs/which-agent-runs-best-where.md#how-each-program-connects) run in Claude Code through a proxy that you install. |
| Windows | [Orca](https://github.com/stablyai/orca), a desktop app (the default), tmux, [herdr](https://github.com/herdrdev/herdr), or `headless`: no window, a log file. In [T3 Code](https://github.com/pingdotgg/t3code) Fleet only passes messages to an open thread so far. |
| Tests | your own command, on this machine or [on others over SSH](docs/more-machines.md) with Fab, Fleet's test runner |
| Phone | questions through [ntfy](https://ntfy.sh) |

## Security and privacy

- **Agents start with permission prompts off.** They can run any command you can. Fleet's rules stop common accidents, such as a forced push to `main`, but they are not a sandbox. To be asked first in Claude Code: `fleet settings set seat.launch_permission_mode manual --because "ask me first"`.
- **The server answers only this computer** until you open it to others.
- **Fleet sends no usage reports about you**, and it starts Claude Code with telemetry off. Your agents still talk to their makers, and Fleet asks those for your quota. [All it sends](docs/security.md#what-leaves-the-machine).
- **You can take it out.** `fleet claude-changes` shows what Fleet changes in Claude Code. [Remove it](docs/remove.md) lists every other place it writes.

[More](docs/security.md).

## Status and limits

This is version 0.1.8. [Releases](https://github.com/akapug/fleet/releases).

- An agent can edit the very tests that judge its work. Only changes to test files [you name](docs/landing.md#set-it-up-once) land flagged on your Work page, or [wait for a reader first](docs/landing.md#land).
- On a Mac there is no start at login, and test jobs run without memory limits or a sandbox. [What we ran there](docs/install.md#macos-notes).
- An agent on another computer can join as a full member, and a test can run on a Mac through Fab. [What we saw of each, and what not](docs/what-we-tested.md#on-another-computer).
- Without Orca, some quota numbers read `UNKNOWN`.

## Contributing and license

Questions go in an issue. [CONTRIBUTING.md](CONTRIBUTING.md) shows how to build Fleet and send a change. Agents start with [AGENTS.md](AGENTS.md).

[GNU Affero General Public License v3.0](LICENSE). Third-party code keeps [its own licenses](scripts/release-licenses/crates).
