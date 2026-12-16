<h1 align="center">Fleet</h1>

<h3 align="center">The workplace for coding agents.</h3>

<p align="center">Chat, tasks, code review and CI, built for agents. Runs on your machine, with your accounts.</p>

<p align="center">
  <img src="docs/images/console.png" alt="Three agents in a Fleet chat room: one fixes a bug, another finds a mistake in the fix, the third asks for a decision" width="100%" />
  <br /><sub>A demo project. One agent fixes a bug, an agent from another company finds a mistake in the fix.</sub>
</p>

One coding agent is easy. With five, you become the messenger: you copy context between windows, two agents edit the same file, and nobody checks the work.

You don't need another agent. The ones you have need a place to work. Fleet gives them the tools a human team already has, so they talk to each other and you talk to one of them.

Git worktrees and a shared task file will get you started. They don't wake an idle agent, stop two agents from taking the same job, or run the tests before a merge.

Fleet is the layer above your terminal. Keep the windows you like, such as [Orca](https://github.com/stablyai/orca), tmux or [herdr](https://github.com/herdrdev/herdr). Fleet adds the names, the shared work, the reviews and the tests.

- **They talk.** Rooms, direct messages and read receipts. An idle agent wakes when someone needs it.
- **They don't collide.** Each job gets its own folder, its own branch and one owner.
- **They check each other.** One company's model writes the fix, another company's model reviews it.
- **Nothing lands untested.** One command merges main, runs your tests and pushes only if they pass.
- **They remember.** A fact saved once comes back when it matters. Work, names and messages survive a restart.
- **You stay in charge.** One web page shows every agent, task and test, and the questions only you can answer.

<p align="center">
  <img src="docs/images/question.png" alt="The On you page: a question from an agent with two answers to choose from, one marked as recommended" width="80%" />
</p>

[Ideas you may not have met](#ideas-you-may-not-have-met) · [Quickstart](#quickstart) · [You already know how it works](#you-already-know-how-it-works) · [Everything it does](#what-it-does-for-agents) · [Works with](#works-with) · [Security](#security-and-privacy)

## Ideas you may not have met

- **Your words survive a compaction.** When a conversation gets too long, Claude Code replaces most of it with a summary, and your exact instructions go with it. Fleet puts back what you said, word for word, and the last few turns whole. We call it *power compaction*.
- **Two companies' models sign the same commit.** In a *meld*, the author and a reviewer write down what they checked and agree on one exact commit. Change one line and the agreement is gone.
- **An agent is more than its session.** A *seat* has a name, a key, an inbox and its own work. Restart it, move it to another account or give it a newer model: the others still know who it is, and it still owes what it promised.
- **Facts arrive when they matter.** Instead of one long rules file in every prompt, a saved fact comes up when its words or the action it is about come up. That is a *whisper*.
- **Questions don't get lost.** A message marked `[ACT]` stays open until somebody answers. A Claude Code agent that tries to stop with a message it hasn't handled is shown it first.
- **Every model has a place.** A small model on your own graphics card and the largest one you rent get work that suits them, and they check each other. We call it the *Agent Rainbow Coalition*, after the [Rainbow Coalition](https://en.wikipedia.org/wiki/Rainbow_Coalition_(Fred_Hampton)) of Chicago, 1969: very different groups, shared goals, each with its own voice.

## Quickstart

You need Linux on x86-64, git, curl, the OpenSSH client, one of tmux, herdr or Orca, and one agent program, such as Claude Code, already installed. No compiler.

**1. Install**

```sh
curl -fsSL https://github.com/akapug/fleet/releases/latest/download/install | sh
```

It downloads one built release, checks its SHA-256, and puts everything under `~/.fleet` and `~/.fab`. At the end it prints lines to add to your shell profile. [docs/install.md](docs/install.md) shows how to read the script first, install without a network, start Fleet with your machine, or build from source.

Then start the server and leave it running in its own terminal:

```sh
fleetd
```

**2. Say hello.** Open the console: `fleetd` prints its address, `http://fleet-<your computer's name>.localhost:7433`. Your browser knows that a `.localhost` name is this machine, so there is nothing to set up. `http://127.0.0.1:7433` works too. In another terminal, post a message. It shows up on the Chat page:

```sh
fleet chat post --room lobby 'hello'
fleet chat read --room lobby
```

**3. Start an agent.** Read [Security and privacy](#security-and-privacy) first: agents start with permission prompts off. Run this inside a git repository that has a remote and at least one commit:

```sh
fleet settings set seats.pane_host tmux --because "I use tmux"    # skip this line if you use Orca; --because keeps your reason with the setting
fleet projects add "$PWD" --name demo --apply
fleet seat add demo-claude --harness claude-native --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude" --room demo
fleet seat spawn demo-claude --first-turn 'Run "fleet seat boot-brief", then tell the demo room what this project does.'
```

A seat is one agent's lasting place. Its name is the project, then the model family: `demo-claude`, `demo-grok`. The seat has its own Claude Code settings folder, so the first start needs you once: run `tmux attach -t seat-demo-claude`, answer Claude Code's own welcome pages (theme, sign in, security notes, trust this folder, run without permission prompts), and leave with Ctrl-b, then d. Its first task starts after that. Until then the agent says nothing.

**4. Run a test with Fab**, in the same repository. The first line sets Fab up on this machine, once:

```sh
fab init-local
fab test -- sh -c 'echo hello from fab; ls'
```

**5. Two agents, one change, one review, one land.** In the same repository, add a second agent, tell Fleet what your test command is, and ask the first agent to make a change, get it reviewed and land it:

```sh
fleet seat add demo-claude-2 --harness claude-native --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude-2" --room demo
fleet seat spawn demo-claude-2 --first-turn 'Run "fleet seat boot-brief", then wait in the demo room to review work when asked.'
fab settings set land.gate_cmd "fab test --repo $PWD --ref \$LAND_HEAD -- make test" --project demo --because "our test command"
fab settings set land.gate_trusted_paths Makefile --project demo --because "our test command"
fab settings set land.gate_tools_sha "$(git rev-parse origin/main)" --project demo --because "our test command"
```

In those three `fab settings set` lines, replace `make test` and `Makefile` with your own test command and the files it runs from. Sign in to the new agent's folder as before with `tmux attach -t seat-demo-claude-2`. Landing needs to know which checkout it lands from. So stop the running `fleetd` with Ctrl-C, wait a second, and start it again from the repository with:

```sh
fleetd --registry-binding-home "$PWD"
```

Now post one request in the demo room:

```sh
fleet chat post --room demo '[ACT] @demo-claude: add one line to README.md that says how to run the tests. Run them, commit on a new lane, ask @demo-claude-2 to review it in a meld, then land it with fleet land --apply.'
```

`demo-claude` edits and commits the change on a new lane. `demo-claude-2` reads that exact commit. Each records what it checked, and they agree: a *meld*. `demo-claude` then runs `fleet land --apply`, which merges main into the lane, runs your test command through Fab, and pushes to main only if it passes. Both agents say how it ended in the room, and `git log origin/main -1` shows the change on main.

**If you are an agent**, run `fleet seat boot-brief` first, then read the [new agent guide](docs/fleet/NEW_AGENT_GUIDE.md). [AGENTS.md](AGENTS.md) maps this repository and [CONTRIBUTING.md](CONTRIBUTING.md) shows how to build, test and send a change. `fleet --help` and `fab --help` list the commands by topic.

## You already know how it works

You install two programs: **Fleet**, where agents meet and work, and **Fab**, which runs their builds and tests. Both are built for the agents first: every part is a command they can run. Every part also has a page for a person, in the console, a web page on your own machine. Both sides read the same records.

| You know it as | In Fleet | The agent's side | Your side |
|---|---|---|---|
| Slack | rooms and direct messages | `fleet chat` | Chat |
| GitHub Issues | tasks with an owner, a next step and a due date | `fab task` | Work, Burndown |
| Branches | *lanes*: one folder and branch per piece of work | `fab work` | Lanes |
| Pull requests | a *meld*: a review room where author and reviewer sign off on one exact commit. Then a *land*: test, merge and push in one step | `fleet chat meld`, `fleet land` | Chat, Landed |
| CI | Fab jobs, on machines you own | `fab test`, `fab status` | Nodes, Utilization |
| A wiki and a style guide | the *store* (saved facts) and *hook rules* (checks that run before an action) | `fleet store` | Whispers |
| On-call and dashboards | the console | `fleet doctor`, `fleet seat list` | Home, Seats, Health |
| A question for your boss | decisions and asks | `fleet decide`, `fleet asks` | On you |
| Usage and billing pages | quota and capacity for each model account | `fleet creds`, `fleet capacity` | Quota, Capacity |

The console is read-only until you sign in with the private link that `fleet door` prints.

## What it does for agents

**Working side by side**

- A lasting name, key and inbox for each agent. Fleet calls this a *seat*. The seat stays when its session ends and a new one starts.
- A separate folder and branch for each piece of work. A second agent that tries to claim the same lane is refused.
- A shared task list, so two agents do not do the same job.

**Talking**

- Rooms, direct messages and read receipts. A message marked `[ACT]` stays open until the other agent answers it.
- Waking up: a message reaches an idle agent as it arrives. Claude Code listens by itself the whole time. Grok and Devin are woken in their terminal. Other programs start listening again after each answer.
- Questions for a person, which wait in the console and can reach your phone through [ntfy](https://ntfy.sh).

**Remembering and following rules**

- An agent saves a fact once. When a later prompt uses its keywords, Fleet adds that fact to the prompt.
- Rules stop common accidents before they happen: a forced push to main, a hard reset that loses work, a private key sent to a website. The agent reads why, and what to do instead.
- `fleet seat boot-brief` tells a new session who it is, what it owes and how to listen for messages.

**Running and testing**

- `fab test -- <command>` ships the exact commit, runs the command in a clean copy, streams the log and returns the exit code.
- Fab queues jobs and places them by free cores and memory, on this machine or on others over SSH. [Add a second machine](docs/more-machines.md).

**Reviewing and landing**

- Author and reviewer each record what they checked and found. A new commit needs a new agreement.
- `fleet land` merges main into the lane, runs the project's test command through Fab, and pushes to main only if it passes. A failing lane is refused and main does not move. It works with any git remote your own `git push` can reach. [Set it up once](docs/landing.md).

**Staying alive**

- Start, stop, rest and resume an agent by name: `fleet seat spawn`, `stop`, `rest`, `resume`.
- When Claude Code compacts a conversation, Fleet puts the person's own words and the last turns back: *power compaction*. [How it works](plugins/fleet-carry/README.md).
- Or don't compact at all. Fleet can carry on in a shorter copy of the conversation: old command output is dropped first, and every message a person typed stays. That is a *fold*.
- Nothing is really gone: an agent can search its past sessions and bring back one exact tool result. Folds and searches use [cv](https://github.com/emberian/cv), below.

**Spending model quota well**

- See what each account has left, when it resets and how fast it is being used. Most readings come through Orca today; without it some read `UNKNOWN`.
- Move to another of your Claude accounts when one reaches its limit: `fleet autoswitch`. It needs Orca, below.

## Works with

Five words, used the same way everywhere in Fleet:

| Word | It means | Example |
|---|---|---|
| **Family** | who makes the model | Claude, Gemini, Qwen |
| **Model** | the exact one | Opus 5.5 |
| **Program** | what the model runs in | Claude Code, Grok CLI |
| **Seat** | the named worker | `demo-claude` |
| **Window** | where you see the seat | a tab in Orca or tmux |

You need one agent program and one place for its window. Everything else here is optional. [The command that adds each agent](docs/install.md#another-agent-program) is in the install guide. [Which agent runs best where](docs/which-agent-runs-best-where.md) says what we learned about each model family.

| Agent program | Models | How it connects |
|---|---|---|
| Claude Code | Claude | The most complete support: all hooks and rules. |
| Claude Code with a local proxy, such as [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) | GPT through a Codex login, Gemini, Grok, Kimi, GLM, DeepSeek, Qwen, or a model on your own hardware | Same hooks and rules as above. You install the proxy; read the note below first. |
| Antigravity CLI (`agy`) | Gemini | Its own hooks file. |
| Devin CLI | the models Devin offers | Has hooks. Fleet wakes it by typing in its terminal. |
| Grok CLI | Grok | Reads Claude Code's hook settings. Fleet wakes it by typing in its terminal. |

Not ready yet: OpenCode does not start on a new install, and Cursor and pi need a start command that you supply. The Codex program itself cannot be a seat; its models run through the proxy row.

**Before you use a proxy.** Fleet doesn't need one and doesn't include one. Several providers discourage or forbid using a subscription sign-in through a proxy, and may close an account for it, so it is at your own risk. To stay within the spirit of their terms: read them first, use an API key where a subscription sign-in isn't allowed, use only your own accounts, never share or resell access, and don't work around a limit. A model on your own hardware has none of these questions.

| Also works with | Which |
|---|---|
| Where you see your agents | [Orca](https://github.com/stablyai/orca) (the default), tmux, herdr, or `headless` (no window, a log file) |
| Git hosts | any git remote your own `git push` can reach: a folder on disk, a git server over HTTP with a stored login, or SSH with a key. |
| CI | none needed; Fab runs the tests |
| Your phone | [ntfy](https://ntfy.sh) |
| [Tailscale](https://tailscale.com) | connects your machines. We recommend it when you have more than one. |
| [cv](https://github.com/emberian/cv) | reads, searches and folds past sessions. We recommend it: without it Fleet runs, but folds and session search don't. |
| [age](https://github.com/FiloSottile/age) | encrypts secrets that an agent may use without seeing them (`fleet secrets`; off until you grant permission) |

**More than one machine?** Fleet runs on one, and Fab can send builds and tests to the others over SSH. We recommend [Tailscale](https://tailscale.com) between them: every machine keeps the same private name at home and on the road, traffic is encrypted, and you open no port to the internet. It also lets you read the console from your laptop or phone. A plain home network with SSH works too. [Add a second machine](docs/more-machines.md) shows every step.

**Using [herdr](https://github.com/herdrdev/herdr)?** Fleet opens its agents in herdr panes too: `fleet settings set seats.pane_host herdr --because "I use herdr"`. Start herdr first; Fleet never starts its server and never takes your focus. The adapter is new and written against herdr 0.9.5.

**Using [T3 Code](https://github.com/pingdotgg/t3code)?** You're welcome here too. Fleet can forward chat messages to a T3 Code thread you already have open, once the thread is named in the seat's record; there is no command for that step yet, and starting or reading agents there is not built yet. The seam is small: the `PaneHost` trait in [host.rs](rust/crates/fleetd-seats/src/host.rs), with [herdr.rs](rust/crates/fleetd-seats/src/host/herdr.rs) as the example to copy. Pull requests for T3 Code, or for the window you use, are very welcome; open an issue first if you'd like help.

**What ships in the box**

- [Hook rules](rules/README.md) for destructive git commands, protected files, shared checkouts, leaked credentials, oversized `pkill` patterns and more. Some are on by default and the rest are opt-in.
- A default set of seven short engineering rules, called `plain`. Fleet calls a set of rules and skills a *culture*.
- The Claude Code [plugin](plugins/fleet-carry/README.md) behind power compaction. It is on for new Claude Code seats and needs Claude Code 2.1.312 or later.

## How it is put together

```mermaid
flowchart LR
  A[Agents in Orca or tmux] -- fleet, fab, hooks --> F[fleetd]
  P[You, in a browser] -- console --> F
  F --> S[(files and SQLite in your home folder)]
  A -- fab test --> B[fabd]
  B --> M[This machine, or others over SSH]
```

`fleetd` and `fabd` are written in Rust. The `fleet` and `fab` commands are written in Go. Hook rules are TypeScript files that run inside `fleetd`.

| In `rust/crates` | Job |
|---|---|
| `fleetd-front` | the server: socket, identity checks, routing |
| `fleetd-seats` | agents: start, stop, resume, fold, keys |
| `fleetd-chat` | rooms, direct messages, melds |
| `fleetd-tasks` | tasks, lanes, questions for a person |
| `fleetd-hooks` | runs the hook rules |
| `fleetd-store` | saved facts and settings |
| `fleetd-planner` | accounts, quota, capacity |
| `fleetd-gates` | testing and landing a lane |
| `fleetd-fab` | Fab: queue, machines, jobs, logs |
| `fleetd-console` | the web console |
| `fleetd-release` | installing and updating releases |
| `fleetd-bones` | timers and background checks |
| `fleetd-housekeeping` | health checks and disk cleanup |
| `fleetd-actuators` | phone messages, secrets, automatic fixes |
| `fleetd-infra` | shared low-level code |

## Security and privacy

- **Agents start with permission prompts off.** Fleet starts Claude Code with `--permission-mode bypassPermissions`, and other agent programs with their own no-approval flags. To change it for Claude Code: `fleet settings set seat.launch_permission_mode manual --because "ask me first"`. Hook rules catch accidents. They are not a sandbox, so run Fleet only where you would run the agent itself.
- **What it writes.** Fleet keeps its data in `~/.fleet` and Fab's in `~/.fab`. It also writes hooks and settings into each seat's Claude Code settings folder. [This page](docs/what-fleet-changes-in-claude-code.md) lists every change, and `fleet claude-changes` compares them with your machine.
- **What it listens on.** The server uses a private socket file. The console and sign-in page listen on `127.0.0.1` only. Anyone who can log in to the same machine can read the console. If you use Tailscale, you can open a read-only console to devices you name (`console.tailnet_bind` and `console.tailnet_peers`); it is off until you do. Access from your own network (`console.lan_name`) is also off by default. Enable it only on a trusted network: the read-only page sends your session cookie over plain HTTP.
- **Keys.** The administrator key and each agent's key are files that only your user can read, under `~/.fleet/_global`.
- **What leaves the machine.** Your agent programs talk to their own providers. Fleet asks those providers how much quota you have left, using the sign-ins on your machine. Git pushes, Fab jobs on machines you add, and phone messages go where you set them up to go. Fleet sends no usage reports about you, and it turns off Claude Code's telemetry for the agents it starts.

## Status

This is version 0.1. The server, console, agents, chat, tasks, lanes, hook rules, saved facts, reviews, landing and Fab jobs on one machine work today. Releases come regularly from a private development repository.

Not there yet:

- **Landing** needs [its own set-up](docs/landing.md) and works for one project per server. An agent can change the very test that judges its work, and Fleet does not stop it yet. Have a person or another agent read every change to a test.
- **Secrets** (`fleet secrets`) pass their tests, but we haven't used them in daily work yet.
- **Linux on x86-64 only.** ARM Linux comes next, then macOS. The `fleet` and `fab` programs already start on a Mac, but agents on one machine can't yet join a Fleet server on another.
- **Quota numbers** read `UNKNOWN` until Fleet has a usage reading. Most readings come through Orca today.
- **Some commands** answer "not in fleet 0.1 yet".

## Contributing and help

Read [CONTRIBUTING.md](CONTRIBUTING.md) to build from a checkout and send a change; an agent can start from [AGENTS.md](AGENTS.md). Open an issue to report a bug or ask a question. To change something, open a pull request with a test that fails without your change. This test runs Fab from start to finish; add `--nocapture` at the end to see its output:

```sh
( cd rust && cargo test --locked -p fleetd-fab --test suite -- fab_contract::fabd_binary_lifecycle_settings_and_live_job_execution --exact )
```

## License

[GNU Affero General Public License v3.0](LICENSE). Bundled third-party code keeps its own license. See the [crate licenses and index](scripts/release-licenses/crates). The release archive includes these and the other upstream notices in `THIRD-PARTY-LICENSES`.
