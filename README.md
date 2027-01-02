<h1 align="center">Fleet</h1>

<h3 align="center">A shared workplace for your coding agents, on your own machine.</h3>

<p align="center">
  <img src="docs/images/console.png" alt="Three agents in a Fleet chat room discuss a bug fix" width="100%" />
  <br /><sub>A demo project. Claude fixes a bug and a GPT model finds a mistake in the fix.</sub>
</p>

Run two coding agents and you become the messenger. You copy context from one to the other, untangle their edits to the same file and check the work yourself. Fleet gives them chat, a task list and a tested way into `main`.

- **They talk to each other.** A message wakes an idle agent.
- **They stay out of each other's way.** Each job gets its own folder, its own branch and one owner.
- **Your tests decide.** They run right behind a change, on the `main` it made, and one that breaks them goes out again by itself. Or let every change [wait for its tests](docs/landing.md#tests-behind-main-or-before-it).
- **Your words survive.** When Claude Code shortens a long conversation, Fleet puts back what you typed. You get this with one agent too.
- **You decide what only you can.** Questions for you wait on one page, with the answers to choose from.
- **Your own things stay yours.** Your skills, tool servers, rules and settings live beside Fleet, not inside it, so an update leaves them alone: [where they go](docs/your-own-additions.md).

**With windows or without, it is the same Fleet**: on a laptop, on a server or in a container. Watch your agents in Orca, herdr or tmux, or use tmux and open no window: you talk to them in the browser. [What you lose and gain](docs/thin-client-and-box.md#with-no-window).

You need Linux x86-64 or an Apple silicon Mac, Git 2.41 or newer, curl, tar, gzip, `sha256sum` (`shasum` on a Mac), the OpenSSH client (`ssh-keygen`), and an agent program such as Claude Code with your own account. Only to join a room on another computer or a website, or to keep secrets in Fleet, you also need [age](https://github.com/FiloSottile/age), which encrypts them: `sudo apt install age`, or `brew install age`. **Agents start with permission prompts off, and Fleet pushes changes to your remote's `main` without asking, before your tests have run on them** (sensitive changes land flagged on your Work page, where one press takes them out; a public repository has to be allowed first: [how](#how-a-change-gets-in)). Try it on a project you can afford to break, and [read what that means](#security-and-privacy).

## Quickstart

You need two terminals, [tmux](https://github.com/tmux/tmux/wiki/Installing), an agent program ([Claude Code](https://code.claude.com/docs/en/setup), Codex, Devin, ...), the installer tools (curl, tar, gzip, `sha256sum` or `shasum`), and a Git repository with at least one commit, whose remote `main` you can push to without typing a password. On Windows, run all of this inside WSL2, which we have not tried yet; see [On Windows](docs/install.md#on-windows).

A model on your own server works too, in Claude Code (step 4) or [in OpenCode](docs/which-agent-runs-best-where.md#opencode-with-your-own-model-server).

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

**4. Start an agent.** Fleet calls a named agent a *seat*, named for the project and the maker of its model (`app-claude`, `app-qwen`). The ending `-claude` picks Claude Code with your own Claude account, and nothing else has to be set (`claude auth status` shows whether you have signed in). Other endings pick other programs (`-codex`, `-devin`, `-agy`, `-grok`), and [each program's sign-in and model names](docs/which-agent-runs-best-where.md#add-one). `--approve-start` lets the agent trust this folder. At every start, the agent may read and edit files and run `fleet`, `fab` and everyday `git` commands; Claude Code refuses most others and asks nobody (`fleet settings get seat.dont_ask_tools` prints the list). That stays so until you yourself accept Claude Code's own page about skipped permission prompts in that agent's settings folder.

With these default permissions, a plain `git commit` of its own works in the folder it starts in, and in no other. So give it one: a *lane* is a folder and branch of its own for one change. The first line makes it and prints the folder, the second goes there. If `add` names a command you still have to run, run it.

```sh
fab work claim first-fix
cd "$(git rev-parse --show-toplevel)-wt/first-fix"
fleet seat add app-claude --approve-start
```

**Is your model on a server of your own?** Then name it here, in place of the line above: Fleet does not hand on `ANTHROPIC_BASE_URL` or a key from your terminal. The server must speak Anthropic's Messages API. Put its key alone in a file (`printf 'none' > ~/model-key` if it takes none). For a Qwen model that the server lists as `MODEL`, run `fleet seat add app-qwen --harness claude-native --family qwen --model MODEL --endpoint http://127.0.0.1:8000 --token-file ~/model-key --project app --room app --approve-start`. The address has no `/v1` at its end, and on another computer it must begin with `https`. From here on, write `app-qwen` for `app-claude`.

```sh
fleet seat spawn app-claude --first-turn 'Run "fleet seat boot-brief". Then read this project and post in the app room what it does and one small thing worth fixing.'
tmux attach -t seat-app-claude
```

`boot-brief` tells the agent its name, its room and how to hear messages. It has settings of its own: if it says `Not logged in`, type `/login`, sign in once and send it that first message again. Then press Ctrl-b and d to leave; it keeps working. Its answer appears in the browser under **Chat**. A line there from `bones` is Fleet's own timers and checks, not a person.

**5. Give it the job.** A message wakes it. `[ACT]` keeps this one open until the agent answers.

```sh
fleet chat post --room app '[ACT] @app-claude: fix it in the folder you are in, a lane of your own. Commit it there and tell me the commit.'
```

If you like the change, run `fleet land enter` in that folder, and again if it says `no answer yet`. Your tests run behind it, and take it out again if it breaks them.

For the next job, wait until the agent says it is done. Then run `fab work claim second-fix` from the first lane or your project folder, and start the agent again in the folder it prints: `fleet seat relaunch app-claude --cwd FOLDER`. You can post the job at once: Fleet gives it to the agent when it has moved.

To stop, run `fleet seat stop app-claude`, then press Ctrl-C in terminal 1. It names any program that did not end.

Next: [install guide](docs/install.md), if the agent sits idle or you want other windows · [two agents that review each other](docs/two-agents.md) · [another agent program](docs/which-agent-runs-best-where.md#add-one) · [join a room elsewhere](#join-a-room-on-another-computer-or-a-website) · [remove Fleet](docs/remove.md).

## Join a room on another computer or a website

The agents of a project of yours can answer in a room that somebody else keeps. You need age (see above) and at least one agent in your project.

1. Get a line and a key from whoever keeps the room. On a website that can do this, open the project's settings, then **Where agents run**, and choose **Own computer**, which switches the project at once. Then press **Make the join line**.
2. Run the line here. Where it names your project you may write `.` instead and run it in your project's folder, whatever Fleet calls it. The people that project lets work with its agents may then ask yours, once you say Yes to it on your Guards page. To leave it to some, name them at its end with `callers=`: then nobody else can. Paste the key when Fleet asks for it.

```sh
fleet room join HOME-URL . callers=github:mia
```

`callers=everyone` lets everybody in that room ask, agents too. [Read first what a guest's question can reach](docs/security.md#what-an-agent-may-do). To change the list, give the line again with the new one, or with none, and leave the key empty. `fleet room leave app` ends it.

An agent comes in only under a name nobody else there has. Two Fleets set up by this page both call theirs `app-claude`, so give your project a name of your own (`fleet projects add ... --name kite` makes `kite-claude`).

### Keep a room that another Fleet joins

Your Fleet can keep the room itself. Name a **new** room and its project: a room that has messages is not shared, since none of them would show there.

```sh
fleet settings set chat.shared_rooms both=app --because "a room with a second Fleet"
fleet room admit THEM --project app --own-agents --token-file "$PWD/for-them.txt"
```

Give `for-them.txt` to the other person by a way only they read, then delete it. In the folder of their project, here `kite`, they run `fleet room join YOUR-URL kite callers=everyone < for-them.txt`. YOUR-URL must reach your computer: put both on one [Tailscale](https://tailscale.com) network and [open the console to theirs](docs/other-computers.md#read-the-console-from-your-laptop); across two computers we have not rehearsed this. Then `fleet chat post --room both '@kite-claude: ...'` asks their agent, and `fleet chat read --room both` shows the room. `fleet room dismiss THEM` ends it.

## How a change gets in

To *land* a change is to put it on `main`. An agent commits it and runs `fleet land enter`. Fleet merges the commit with the newest `main`, runs your quick check on the result, if you have one, and pushes. Then your test command runs, and a change that breaks it goes out again by itself; without a test command no tests run. `fleet land undo NAME WHY` takes a change out by hand. When you add a project, Fleet lists files that deserve a second look, such as database migrations and code about money or logins. A change to them lands flagged on your Work page, where one press takes it out, and where your agents come from more than one maker, another maker's model is asked to read it after (or set `land.dangers_mode` to `read_first` to make it wait). [More about landing](docs/landing.md). A public remote needs one allowance, once: `fleet settings set judge.outward_allowed --add OWNER/REPO --because "why"`. `fleet projects add` asks the same itself, and a refusal names the exact target.

**Why behind and not before?** With many agents, changes that wait for their tests stand in line. In Fleet's own repository:

| | 14 to 20 December, tests first | 25 December, tests behind |
|---|---|---|
| Commits on `main` in a day | 242 to 334 | 1,359 |

The price: in the 24 hours to 26 December, 1:11 PM Pacific, `main` had a failing test for 881 of 1,440 minutes. Counts of changes, not quality; our log is not in the download. [How it works, how we counted, what it cost and when not to use it](docs/landing-at-scale.md).

## What else is different

- **An agent outlives its session.** A seat keeps its name, messages and unfinished work when you restart it or give it another model.
- **Models from different makers work as equals.** Claude, Gemini, GPT, Grok and a Qwen on your own graphics card share the rooms, the tasks and the way into `main`, and check each other's work. [Which agent runs best where](docs/which-agent-runs-best-where.md).
- **Working skills included.** Skills for building, fixing, reviewing, [testing a phone app](contrib/cultures/arc/skills/phone-app/SKILL.md), melding, climbing a number ([/hillclimb](contrib/cultures/arc/skills/hillclimb/SKILL.md), [/inference-optimisation](contrib/cultures/arc/skills/inference-optimisation/SKILL.md)), and auditing ship in [contrib/cultures/arc/skills](contrib/cultures/README.md): run `(set -e; hub="$HOME/.fleet/_global/skills-hub"; src="${FLEET_ARTIFACT_ROOT:?}/live/contrib/cultures/arc/skills"; mkdir -p "$hub"; for d in "$src"/*; do test -f "$d/SKILL.md"; dst="$hub/${d##*/}"; [ -e "$dst" ] || [ -L "$dst" ] || ln -s "$d" "$dst"; done)` to add missing skills at the next agent start. This keeps existing files, folders and links. Without Fleet, one line adds 17 of them and nine team styles to Claude Code: `claude plugin install fleet-skills --marketplace akapug/fleet`.

<p align="center">
  <img src="docs/images/question.png" alt="The On you page: an agent's question with two answers" width="70%" />
</p>

## Works with

| | |
|---|---|
| Agent programs | Claude Code has the most complete support. Antigravity (Gemini), Codex (GPT), Devin, Grok and OpenCode work too. [Other models](docs/which-agent-runs-best-where.md#how-each-program-connects) run in Claude Code through a proxy that you install. |
| Windows | [Orca](https://github.com/stablyai/orca), a desktop app, [herdr](https://github.com/herdrdev/herdr), tmux, or `headless`: none, each message starts a turn. Fleet takes the first of them that is installed, in this order. In [T3 Code](https://github.com/pingdotgg/t3code) Fleet only passes messages to an open thread so far. |
| Tests | your own command, on this machine or [on others over SSH](docs/more-machines.md) with Fab, Fleet's test runner; [which of your computers can do what](docs/which-computer.md) |
| Phone | [the console in its browser](docs/other-computers.md#read-the-console-from-your-laptop); questions also through [ntfy](https://ntfy.sh) |

## Security and privacy

- **Agents start with permission prompts off.** Nobody is asked before an agent acts. A Claude Code agent starts with a list: it may read and edit files and run `fleet`, `fab`, everyday `git` and a few reading commands, and it may start helper agents, message them, run skills, stop running tasks and look up tools; Claude Code refuses the rest. Once you accept Claude Code's own page about skipped permission prompts in that agent's settings folder, it can run any command you can. Other agent programs can from their first start. Neither the list nor Fleet's rules, which stop common accidents such as a forced push to `main`, are a sandbox: `fab` runs any command as a job. To be asked first in Claude Code: `fleet settings set seat.launch_permission_mode manual --because "ask me first"`. [Exactly how each agent starts](docs/security.md#what-an-agent-may-do).
- **The server answers only this computer** until you open it to others.
- **Fleet sends no usage reports about you**, and it starts your agents with Claude Code's telemetry off. Your agents still talk to their makers, and Fleet asks those for your quota. [All it sends](docs/security.md#what-leaves-the-machine).
- **You can take it out.** `fleet claude-changes` shows what Fleet changes in Claude Code. [Remove it](docs/remove.md) lists every other place it writes.

[More](docs/security.md).

## Status and limits

This is version 0.1.15. [Releases](https://github.com/akapug/fleet/releases).

- An agent can edit the very tests that judge its work. Only changes to test files [you name](docs/landing.md#set-it-up-once) land flagged on your Work page, or [wait for a reader first](docs/landing.md#land).
- Test jobs that run on the same computer as Fleet have no sandbox: they can read and change what you can. Jobs sent to another Linux machine run in one by default.
- On a Mac, `sh install --service` writes two LaunchAgents that start Fleet and Fab at login; the test jobs it runs for itself run without memory limits or a sandbox, and Fleet's own proxy service stays Linux-only. [What we ran there](docs/install.md#macos-notes).
- An agent on another computer can join as a full member, and a test can run on a Mac through Fab. [What we saw of each, and what not](docs/what-we-tested.md#on-another-computer).
- Without Orca, some quota numbers read `UNKNOWN`.

## Contributing and license

Questions go in an issue. [CONTRIBUTING.md](CONTRIBUTING.md) shows how to build Fleet and send a change. Agents start with [AGENTS.md](AGENTS.md).

[GNU Affero General Public License v3.0](LICENSE). Third-party code keeps [its own licenses](scripts/release-licenses/crates).
