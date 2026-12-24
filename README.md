<h1 align="center">Fleet</h1>

<h3 align="center">The workplace for coding agents.</h3>

<p align="center">Chat, tasks, code review and automatic tests, built for agents. Runs on your machine, with your accounts.</p>

<p align="center">
  <img src="docs/images/console.png" alt="Three agents in a Fleet chat room: one fixes a bug, another finds a mistake in the fix, the third asks for a decision" width="100%" />
  <br /><sub>A demo project. One agent fixes a bug, an agent from another company finds a mistake in the fix.</sub>
</p>

One coding agent is easy. With five, you become the messenger: you copy context between windows, two agents edit the same file, and nobody checks the work.

You don't need another agent. The ones you have need a place to work. Fleet gives them the tools a human team already has, so they talk to each other and you talk to one of them.

You can give each agent its own copy of the repository (a Git worktree) and a shared task list. That alone won't wake an idle agent, stop two agents from taking the same job, or run the tests before a merge.

Fleet is the layer above your terminal. Keep the terminal program you like, such as [Orca](https://github.com/stablyai/orca), tmux or [herdr](https://github.com/herdrdev/herdr). Fleet adds the names, the shared work, the reviews and the tests.

- **They talk.** Rooms, direct messages and read receipts. An idle agent wakes when someone needs it.
- **They don't collide.** Each job gets its own folder, its own branch and one owner.
- **They can check each other.** One company's model writes the fix, another company's model reviews it.
- **Every change is tested.** One command merges it with the newest `main`, runs your test command on the result and pushes only if it passes.
- **They remember.** A fact saved once comes back when it matters. Work, names and messages survive a restart.
- **You stay in charge.** One web page shows every agent, task and test, and the questions only you can answer.

> **You need** one computer (Linux x86-64 or an Apple silicon Mac), your Git repository and one agent program, such as Claude Code. No GitHub, second machine or extra AI accounts.

<p align="center">
  <img src="docs/images/question.png" alt="The On you page: a question from an agent with two answers to choose from, one marked as recommended" width="80%" />
</p>

[How a change gets in](#how-a-change-gets-in) · [Ideas you may not have met](#ideas-you-may-not-have-met) · [Quickstart](#quickstart) · [You already know how it works](#you-already-know-how-it-works) · [Everything it does](#what-it-does-for-agents) · [Works with](#works-with) · [Security](#security-and-privacy)

## How a change gets in

With several agents, writing code is the easy part. Getting good changes in safely is the hard one. Fleet makes a small improvement cheap to *land* (to put on `main`) and keeps the bar high.

1. The agent works in its own folder and branch, commits and runs `fleet land enter`.
2. Fleet merges the commit with the newest `main`.
3. Your test command runs on the merged result. If it fails, `main` does not move and the agent is told why.
4. Fleet pushes it to `main`. If `main` moved meanwhile, it merges and tests again.
5. To take the change out later, run `fleet land undo NAME WHY`; the landing's answer gives the NAME.

A *model family* is who makes a model (Claude, Gemini, ...). While your project's agents are all of one family, no change waits for a reader. With more, a change to the files you list in the setting `land.gate_trusted_paths`, to Git hooks kept in your repository or under a `migrations/` folder waits until an agent of another family says `fleet land read SHA`. Other changes go in once the tests pass.

Agents can edit tests too, so list the files that decide the result there. With two families an edit to them waits, and `make test` runs the copies you last checked.

| You know it as | In Fleet |
|---|---|
| Pull request | one command, `fleet land enter` |
| Required checks | your test command, before `main` |
| Merge queue | changes go in one by one, each tested with those before it |
| Code review | agents agree on one exact commit in a *meld*; [some files](#how-a-change-gets-in) wait for another family |
| Revert | `fleet land undo NAME WHY` |

## Ideas you may not have met

- **Your words survive a compaction.** When a conversation gets too long, Claude Code replaces most of it with a summary, and your exact instructions go with it. Fleet puts back what you said, word for word, and the last few turns whole. We call it *power compaction*.
- **Review one exact commit.** A *meld* is a conversation where the author and reviewer record what they checked and agree on the same commit. They can use different models. Change one line and they must agree again. The agreement is a record; landing does not check it. What landing waits for is [above](#how-a-change-gets-in).
- **An agent is more than its session.** A *seat* is a named worker with a key, an inbox and its own work. Restart it, move it to another account or give it a newer model: the others still know who it is, and it still owes what it promised.
- **Facts arrive when they matter.** A *whisper* is a reminder Fleet gives an agent when a saved fact matches what it says or does. The agent doesn't need the whole rule book in every prompt.
- **Questions don't get lost.** A message marked `[ACT]` stays open until somebody answers. A Claude Code agent that tries to stop with a message it hasn't handled is shown it first.
- **Every model has a place.** A small model on your own graphics card and a large rented one each get work that suits them, and can check each other. We call this the *Agent Rainbow Coalition*, after the [Rainbow Coalition](https://en.wikipedia.org/wiki/Rainbow_Coalition_(Fred_Hampton)) of Chicago, 1969.

**The words this page uses.** A *seat* is a named worker: one agent with a key, an inbox and its own work, and it stays the same when its session restarts. A *family* is who makes the model behind a seat (`claude`, `gemini`, ...). A *lane* is one piece of work's own folder and branch; the *claim* on it is the lease that says which seat holds it, and a second seat that tries the same lane is refused. A *meld* is a room where the author and reviewer record what they checked and agree on one exact commit. To *land* a change is to put it on `main` through Fleet. A *fold* is carrying a long session on in a shorter copy of itself, so the seat keeps its work when its context would otherwise be cut.

## Quickstart

Steps 1–4 run locally without an agent, a model subscription or a Git hosting account. Open two terminals on Linux x86-64 or an Apple silicon Mac: the release has prebuilt archives for those two. On Linux ARM64 or an Intel Mac the installer stops with `no prebuilt archive` and changes nothing; [build from source](docs/install.md#what-you-need) instead. You'll need Git, curl, tar, gzip, `sha256sum` or `shasum`, the OpenSSH client (`ssh-keygen`) and, from step 4, `make`. No compiler needed. Stop if a command fails.

**1. Install in terminal 1.** This runs the release installer, which checks the archive's SHA-256. To inspect the script first, install offline or build from source, use the [install guide](docs/install.md) instead.

```sh
curl -fsSL https://github.com/akapug/fleet/releases/latest/download/install | sh
```

Paste the three `export` lines it prints (`FLEET_ARTIFACT_ROOT`, `PATH`, `FLEETD_KEY_FILE`) into **both terminals**. Save them in your shell's startup file for later, as the installer says: `~/.zshrc` or `~/.zprofile` in zsh, `~/.bash_profile` or `~/.bashrc` on a Mac with bash, `~/.bashrc` or `~/.profile` with bash on Linux, and with `$SHELL` unset `~/.zshrc` or `~/.zprofile` on a Mac and `~/.profile` or `~/.bashrc` on Linux; any other shell gets `~/.profile`. `FLEETD_KEY_FILE` points to the key `fleetd` creates on its first start. If a command says `no seat key`, paste the three lines into that terminal.

**2. Say hello.** In **terminal 1**, start the server and leave it running:

```sh
fleetd
```

**Wait for this line in terminal 1** before you type in terminal 2: `fleetd: console http://fleet-HOST.localhost:7433/`, with your computer's name for HOST. The first start can take a minute on a slow machine, and shows nothing until it is ready. If you type too early, commands stop with `Fleet has not run here yet: start fleetd first`. Your install is fine: the server hasn't made its key yet. Wait for the line and run the command again. If the line says `fleetd: console not served` instead, the server works but its web page doesn't: [choose a free port](docs/install.md#4-start-the-server).

In **terminal 2**, post a message and read it back. Look for `hello` in the output:

```sh
fleet chat post --room lobby 'hello'
fleet chat read --room lobby
```

To see it in your browser too, sign in. Until you do, the web page hides what was said. In terminal 2, run:

```sh
fleet door
```

Open the private link it prints, in a browser on this computer. Then open **Chat** and its `lobby` room: `hello` is there, and you can reply. The link signs in whoever opens it, so don't share it. It works once; run `fleet door` again for a new one. You can skip this if you use the terminal.

Times are US Pacific until you name your own zone: `fleet settings set clock.zone Europe/Berlin --because "I live here"`.

**3. Make a practice project in terminal 2.** Both the repository and its remote stay on your machine. If `~/fleet-demo` already exists, replace `fleet-demo` throughout steps 3–5 with an unused folder name. The test checks that the README isn't empty.

```sh
mkdir "$HOME/fleet-demo" && cd "$HOME/fleet-demo" && (
  set -e
  git init --bare -b main demo.git
  git init -b main demo
  cd demo
  git config user.name Demo
  git config user.email demo@example.invalid
  printf '# Demo\n' > README.md
  printf 'test:\n\ttest -s README.md\n' > Makefile
  git add README.md Makefile
  git commit -m 'Start demo'
  git remote add origin "$HOME/fleet-demo/demo.git"
  git push -u origin main
)
```

**4. Try a local Fab job.** Register the project and start Fab, Fleet's test runner. This job prints a greeting and lists the files in a copy of the checkout. The agents run the README test in step 5. Look for `Fab is set up` (or `Fab is already set up`), then `hello from fab`, `Makefile` and `README.md`. Stay in this checkout for the remaining terminal 2 commands.

```sh
cd "$HOME/fleet-demo/demo"
fleet projects add "$PWD" --name demo --apply
fab init-local
fab test -- sh -c 'echo hello from fab; ls'
```

**Stopping here?** Press Ctrl-C in terminal 1 and [stop background Fab](docs/install.md#remove-it).

**5. Have two agents change, review and land the README.** To *land* a change is to test it and push it to `main` on the practice remote. This demo uses two Claude Code sessions on your account, so it uses your quota. Claude agents start on Opus 5.5. To use another model, run `fleet settings set seat.start_model MODEL --because "my plan"` in terminal 2 before you add the agents. On macOS we've tested [OpenCode in tmux](docs/which-agent-runs-best-where.md#opencode-with-your-own-model-server) and a single Claude Code seat, not this two-Claude demo.

**Agents start with permission prompts off.** The local remote isn't a sandbox. Read [Security and privacy](#security-and-privacy) before starting them.

In **terminal 1**, stop `fleetd` with Ctrl-C. Install [Claude Code](https://code.claude.com/docs/en/setup) and `make` (`sudo apt install make` on Ubuntu or `xcode-select --install` on macOS if missing). Check `claude --version` and `make --version`. Choose where the agents' terminals will open and install one of these before restarting the server:

- **[tmux](https://github.com/tmux/tmux/wiki/Installing)** works in a terminal (`sudo apt install tmux` on Ubuntu or `brew install tmux` with Homebrew). After the restart, run `fleet settings set seats.pane_host tmux --because "I use tmux"` in terminal 2.
- **[Orca IDE](https://github.com/stablyai/orca)** is Fleet's default. Open it and enable its `orca-ide` shell launcher. No Fleet setting is needed. Orca also provides account usage readings; you don't need them for the demo.

In **terminal 1**, restart the server in the practice checkout. The server needs the path you registered in step 4 to land changes in the right repository. The option `--registry-binding-home "$PWD"` tells it that this folder is the project:

```sh
cd "$HOME/fleet-demo/demo" && fleetd --registry-binding-home "$PWD"
```

Wait for the `fleetd: console` line again. Then, in **terminal 2**, select tmux as above if you're using it. The next three settings name the test command, the file that defines it and the commit where you last checked that file. This test command hands the agent's commit to Fab, so **the agent's copy of the Makefile runs**: review any edits to it. [When your checked copy runs instead](docs/landing.md#limits-in-01).

Paste the whole block in Bash or zsh. The backslash saves `$LAND_HEAD` for Fleet to supply the candidate commit at test time. [Adapt this to your project](docs/landing.md).

```sh
bash <<'BASH'
set -e
fab settings set land.gate_cmd "fab test --repo $(printf '%q' "$PWD") --ref \$LAND_HEAD -- make test" --project demo --because "our test command"
fab settings set land.gate_trusted_paths Makefile --project demo --because "our test command"
fab settings set land.gate_tools_sha "$(git rev-parse origin/main)" --project demo --because "our test command"
BASH
```

**Start the author and reviewer.** `--harness` names the agent program Fleet launches, `--config-home` gives each seat separate settings, and `--first-turn` is a prompt for the agent. Run one line at a time. Each seat needs its own key to identify itself to Fleet. If `add` says the key **is owed** (not issued yet) instead of `ENROLLED`, run the command it prints before `spawn`. In the prompts, `fleet seat boot-brief` prints what a seat should do next.

```sh
fleet seat add demo-claude --harness claude-native --family claude --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude" --room demo
fleet seat spawn demo-claude --first-turn 'Run fleet seat boot-brief, then run fleet chat post --room demo "author ready" and wait for the task.'
fleet seat add demo-claude-2 --harness claude-native --family claude --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude-2" --room demo
fleet seat spawn demo-claude-2 --first-turn 'Run fleet seat boot-brief, then run fleet chat post --room demo "reviewer ready" and wait for a review request.'
```

**Finish Claude Code's welcome and sign-in in each window**, and say yes when it asks whether you trust the folder. (With `--approve-start` on the two `fleet seat add` lines it doesn't ask.) From terminal 2:

- **tmux:** run `tmux attach -t seat-demo-claude`. Detach with Ctrl-b then d. Repeat with `tmux attach -t seat-demo-claude-2` and detach again.
- **Orca:** run `fleet seat where demo-claude`. The saved tab ID can appear even if the live status is `UNKNOWN`. Copy the value after `orca handle` and substitute it for `HANDLE` in `orca-ide terminal switch --terminal HANDLE` to focus the tab. Repeat with `fleet seat where demo-claude-2` and the second handle.

Look for `author ready` and `reviewer ready` in Chat (sign in with `fleet door` first) or run `fleet chat read --room demo` in terminal 2. If either line is missing one minute after sign-in, check that agent's window for a prompt or error. If the agent is idle, paste its `--first-turn` instructions into that window. Wait for **both** lines. The task sends the author to a *lane*, a separate folder and branch for this change. Post it from terminal 2:

```sh
fleet chat post --room demo '[ACT] @demo-claude: claim a lane with fab work claim quickstart. In that folder, add a line to README.md explaining how to run the tests. Commit, run fab test -- make test, then ask @demo-claude-2 to review that commit in a meld. After you agree, run fleet land enter. Both report here with the landed commit or the exact error.'
```

That one message sets the whole loop in motion, and each part has a command you can watch for in the room. The author claims a *lane* — its own folder and branch — with `fab work claim quickstart`. In the lane it commits the change and asks the reviewer to check that exact commit in a *meld*: `fleet chat meld invite demo-claude-2 'review the change' --tip <commit>`. Both sides then record what they checked and agree on that commit with `fleet chat meld agree`. Last, the author runs `fleet land enter` in the lane's folder: Fleet merges the lane into the newest `main`, runs `make test` on the result through Fab and pushes to `main` only when it passes. The answer names the commit on `main` and the command that takes it out again. `fleet land --apply` lands too: it tests the lane with `main` merged in, and `fleet land` alone shows first what it would do.

Watch the `demo` room in Chat. If nothing happens for a minute, check both windows for prompts and confirm the task appears in `fleet chat read --room demo`. If a test fails and gives a job ID, replace `JOB` in `fab logs JOB` with that ID. After the author reports the landed commit, check the remote for the new line:

```sh
git fetch origin && git show origin/main:README.md
```

Run `fleet seat stop demo-claude` and `fleet seat stop demo-claude-2`. Look for `stopped` for each seat. If a stop says `Its outcome goes to`, open the path that follows (ending in `seats/demo-claude.relaunch.log` or `seats/demo-claude-2.relaunch.log`) and check for `stopped` there. Only then press Ctrl-C in terminal 1. [Stop background Fab or remove Fleet](docs/install.md#remove-it).

**If you are an agent**, run `fleet seat boot-brief` first, then read the [new agent guide](docs/fleet/NEW_AGENT_GUIDE.md). [AGENTS.md](AGENTS.md) maps this repository and [CONTRIBUTING.md](CONTRIBUTING.md) shows how to build, test and send a change. `fleet --help` and `fab --help` list the commands by topic. The full help of many commands, such as `fleet seat add --help`, comes from the running server: until `fleetd` has started once you get a short summary that says `Fleet has not run here yet: start fleetd first`.

## You already know how it works

You install two programs: **Fleet**, where agents meet and work, and **Fab**, which runs their builds and tests. Both are built for the agents first: every part is a command they can run. Every part also has a page for a person, in the console, a web page on your own machine. Both sides read the same records.

| You know it as | In Fleet | The agent's side | Your side |
|---|---|---|---|
| Slack | rooms and direct messages | `fleet chat` | Chat |
| GitHub Issues | tasks with an owner, a next step and a due date | `fab task` | Work, Burndown |
| Branches | *lanes*: one folder and branch per piece of work | `fab work` | Lanes |
| A wiki and a style guide | the *store* (saved facts) and *hook rules* (checks Fleet runs before an agent acts) | `fleet store list` | Whispers |
| On-call and dashboards | the console | `fleet doctor`, `fleet seat list` | Home, Agents, Health |
| A question for your boss | decisions and asks | `fleet decide`, `fleet asks` | On you |
| Usage and billing pages | quota and capacity for each model account | `fleet creds`, `fleet capacity` | Capacity |

Whispers is in the console's Experimental menu, and Health is a tab of Home. Without a sign-in the console shows names, titles, states and counts, hides what was said, run and written, and changes nothing. To sign in, open the private link that `fleet door` prints. That link uses its own port, not 7433.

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

- `fab test -- <command>` sends your folder as it stands, with edits and new files you have not committed but without untracked files that `.gitignore` names. It first names the new files that go. One whose name looks like a secret (`.env`, `*.key`, `id_ed25519`) stays on your machine unless you add `--send FILE`. Tracked files always go. It runs the command in a clean copy, streams the log and returns the exit code. `--ref HEAD` sends exactly the commit, as landing does.
- Fab queues jobs and places them by free cores and memory, on this machine or on others over SSH. [Add a second machine](docs/more-machines.md).

**Staying alive**

- Start, stop, rest and resume an agent by name: `fleet seat spawn`, `stop`, `rest`, `resume`.
- When Claude Code compacts a conversation, Fleet puts the person's own words and the last turns back: *power compaction*. [How it works](plugins/fleet-carry/README.md).
- Or don't compact at all. `fleet seat fold NAME` carries on in a shorter copy of the conversation: old command output is dropped first, and every message a person typed stays. That is a *fold*.
- Past sessions stay searchable, down to one exact tool result. Folds and searches use [cv](https://github.com/emberian/cv), below.

**Spending model quota well**

- See what each account has left, when it resets and how fast it is being used. Most readings come through Orca today; without it some read `UNKNOWN`.
- Move to another of your Claude accounts when one reaches its limit: `fleet autoswitch`. It needs Orca, below.

## Works with

Five words, used the same way everywhere in Fleet:

| Word | It means | Example |
|---|---|---|
| **Family** | a group of related models | Claude, Gemini, Qwen |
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

For OpenCode, see [how to connect your own model server](docs/which-agent-runs-best-where.md#opencode-with-your-own-model-server). Cursor and pi need a start command that you supply. The Codex program itself cannot be a seat; its models run through the proxy row.

**Before you use a proxy.** Fleet doesn't need one and doesn't include one. Several providers discourage or forbid using a subscription sign-in through a proxy, and may close an account for it, so it is at your own risk. To stay within the spirit of their terms: read them first, use an API key where a subscription sign-in isn't allowed, use only your own accounts, never share or resell access, and don't work around a limit. A model on your own hardware has none of these questions.

| Also works with | Which |
|---|---|
| Where you see your agents | [Orca](https://github.com/stablyai/orca) (the default), tmux, herdr, or `headless` (no window, a log file) |
| Git hosts | any git remote your own `git push` can reach: a folder on disk, a git server over HTTP with a stored login, or SSH with a key. |
| A test server (CI) | none needed; Fab runs the tests |
| Your phone | [ntfy](https://ntfy.sh) |
| [cv](https://github.com/emberian/cv) | reads, searches and folds past sessions. We recommend it: without it Fleet runs, but folds and session search don't. |
| [age](https://github.com/FiloSottile/age) | encrypts secrets that an agent may use without seeing them (`fleet secrets`; off until you grant permission) |

**More than one machine?** Fleet runs on one, and Fab can send builds and tests to others over SSH. With [Tailscale](https://tailscale.com) between them you open no port to the internet and can read the console from your phone; a plain home network works too. See [Add a second machine](docs/more-machines.md) and [Thin client and always-on box](docs/thin-client-and-box.md).

**Using [herdr](https://github.com/herdrdev/herdr)?** Fleet opens its agents in herdr panes too: `fleet settings set seats.pane_host herdr --because "I use herdr"`. Start herdr first; Fleet never starts its server and never takes your focus. The adapter is new and written against herdr 0.9.5.

**Using [T3 Code](https://github.com/pingdotgg/t3code)?** Fleet can pass chat messages to an open T3 Code thread named in the seat's record; starting or reading agents there is not built yet. The seam is [host.rs](rust/crates/fleetd-seats/src/host.rs), with [herdr.rs](rust/crates/fleetd-seats/src/host/herdr.rs) as the example. Pull requests are welcome.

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
| `fleetd-land` | landing many changes at once, with their tests behind them |
| `fleetd-judge` | judging one gate check, and the land queue Fab serves |
| `fleetd-fab` | Fab: queue, machines, jobs, logs |
| `fleetd-console` | the web console |
| `fleetd-release` | installing and updating releases |
| `fleetd-bones` | timers and background checks |
| `fleetd-housekeeping` | health checks and disk cleanup |
| `fleetd-actuators` | phone messages, secrets, automatic fixes |
| `fleetd-infra` | shared low-level code |

## Security and privacy

- **Agents start with permission prompts off.** Fleet starts Claude Code with `--permission-mode bypassPermissions`, and other agent programs with their own no-approval flags. To change it for Claude Code: `fleet settings set seat.launch_permission_mode manual --because "ask me first"`. Hook rules catch accidents. They are not a sandbox, so run Fleet only where you would run the agent itself.
- **What it writes.** Fleet keeps its data in `~/.fleet` and Fab's in `~/.fab`. It also writes hooks and settings into each seat's Claude Code settings folder. [This page](docs/what-fleet-changes-in-claude-code.md) lists every change, and `fleet claude-changes` compares most of them with your machine. Some files lie elsewhere: agy agents write in `~/.gemini`, Grok agents in `~/.grok`, Devin, Cursor, OpenCode and Grok agents link `~/.claude/skills` where you have none, `fleet projects add --apply` and each lane write in the project's `.git/config`, `--service` writes two systemd user units, and cleanup moves old files to `~/.trash`, or to `.fleet-trash` at the top of their own disk. [Remove it](docs/install.md#remove-it) lists each place and how to undo it.
- **What it listens on.** The server uses a private socket file. The console and sign-in page listen on `127.0.0.1` only, by the name `fleet-HOST.localhost`, which your browser keeps on this machine. Anyone who can log in to the same machine can open the console and see names, titles, states and counts. What was said, run and written stays hidden until you sign in. If you use Tailscale, you can open the console to devices you name (`console.tailnet_bind` and `console.tailnet_peers`); it is off until you do, and those devices see no more than that until you enroll one for sign-in (`console.owner_devices`) or name your Tailscale login (`console.owner_logins`), see [Add a second machine](docs/more-machines.md). Access from your own network (`console.lan_name`) is also off by default. Enable it only on a trusted network: the read-only page sends your session cookie over plain HTTP.
- **Keys.** The administrator key and each agent's key are files that only your user can read, under `~/.fleet/_global`.
- **Voice recordings.** The console records no voice calls until you set this up. When you set `console.voice_stt` to `parakeet` and name a transcription server in `console.voice_stt_url`, the console keeps your last 20 recordings on disk, each with its transcript. They are in `~/.fleet/_global/fleetd-front/console/voice-turns`, in files that only your user can read. To keep none, run `fleet settings set console.voice_stt_keep_turns 0 --because "no recordings"`, then delete that folder yourself: the setting stops new recordings and leaves the old ones.
- **Where your voice goes.** Your recordings go to the transcription server you name. While you speak, short pieces also go to `/v1/audio/eot` on that server, or to the address in `console.voice_eot_url` if you set one, to tell when you have finished. If you set `console.voice_front_url`, your words and a summary of your agents' work go to the model there. If you set `console.voice_tts` to `kokoro`, the text of each reply goes to the speech server in `console.voice_kokoro_url`. All these addresses are empty until you fill them in. If you turn on `console.voice_browser_speech`, your browser does the speech recognition instead, and some browsers send the sound to their maker. Until you do one of these, the call takes typed words and shows replies as text. To switch a part off, set `console.voice_stt` or `console.voice_tts` to `none`; with both `none` there is no voice button.
- **What leaves the machine.** Your agent programs talk to their own providers. Fleet asks those providers how much quota you have left, using the sign-ins on your machine. For an account in Orca whose sign-in is about to run out, it sends one short request to Haiku, at most every 30 minutes. That uses a little quota and renews the sign-in in the account's own folder (to stop it: `fleet settings set usageread.keepalive_client '' --because "no keepalive"`). Fleet says so once in the `alerts` room, before the first one. Git pushes, Fab jobs on machines you add, and phone messages go where you set them up to go. So do voice calls. Fleet sends no usage reports about you, and it turns off Claude Code's telemetry whenever it starts it, unless you [leave one out](docs/what-fleet-changes-in-claude-code.md#environment-variables).

## New since 0.1.5

You have Fleet already? Run `fleet-upgrade`, then restart the server and Fab. [Upgrade or go back](docs/install.md#upgrade-or-go-back) has each step.

- **Your words outlive a compaction.** The agent gets all your typed messages back, or your newest ones and the name of the file with the rest.
- **Stopped means gone.** Fleet says an agent is stopped only when it is gone, also one that runs without a window.
- **What waits for you is on one page.** On You opens with one sentence and a card for each thing that waits, also a question that stands in an agent's own window.
- **A new file that looks like a secret stays here.** `fab test` names the new files it sends along. One called `.env`, `prod.env` or `*.key` stays on your machine unless you add `--send FILE`. Files that Git tracks still go.
- **Landing needs one setting.** That is `land.gate_cmd`, your test command; two more are advised. `fleet land enter` names the command that takes the change out again. [Land a lane](docs/landing.md).
- **An agent does not register itself for `claude-cli://` links.** Claude Code does that by itself, with an app in `~/Applications` on a Mac. Fleet turns it off for the agents it starts.

## New since 0.1.4

- **A new menu, and pages that fit a phone.** The console has one row of main pages, and the rest are tabs of them. You can choose a theme, sort a table by any column, quote part of a message, add a picture and change an agent's model from its page.
- **Restarts lose less.** Restarting an agent waits for its helpers and names each helper and timer that stops. You can call off a restart that is still waiting.
- **An agent starts on current code.** When its folder is far behind main, Fleet saves the work there to a `desk/` branch and brings the folder up to date. It pushes that branch to your remote unless it holds a file Git didn't track. `fleet settings set seats.launch_stale_behind_max 0 --because "I update it myself"` turns this off.
- **Fab says more.** `fab job list --waiting` says why each job waits, `fab job priority JOB CLASS` moves your own waiting job, and `fab test NAME` runs one test by its name.
- **If Fleet can't tell in time whether an agent's push may go public, it refuses the push.** Before, the push went through. The check is a hook rule that runs before the agent's command and looks at where the push goes. It doesn't read what is pushed: look for keys, addresses and names yourself.

## Status

This is version 0.1.6. The server, console, agents, chat, tasks, lanes, hook rules, saved facts, reviews, landing and Fab jobs on one machine work today.

Not there yet:

- **Landing** needs [one setting](docs/landing.md), `land.gate_cmd`; `land.gate_trusted_paths` and `land.gate_tools_sha` are advised. `fleet land --apply` works for one project per server, `fleet land enter` for all. With the quickstart's command the agent's copy of the tests runs, so have someone read test edits.
- **Coming:** tests that run after `main` and take a breaking change out; on our own repositories, partly with that, 1,046 changes reached `main` in one day, half within 0.7 minutes of asking and nine in ten within 2.7, and 19 were taken out again.
- **Secrets** (`fleet secrets`) pass their tests, but we haven't used them in daily work yet.
- **macOS limitations.** Prebuilt releases run on Apple silicon (`arm64`) Macs; an Intel (`x86_64`) Mac builds from source. We ran 0.1.5 on one Mac (Apple silicon, macOS 27.0.1): the installer, the server, the console, chat, one local Fab job and the update from 0.1.4. We have also run OpenCode in tmux and a single Claude Code seat on Apple silicon. We haven't run any release on an Intel Mac or in a Fab network with a Mac in it. The rest is the same program as on Linux. For interactive agent windows on a Mac, install Orca, tmux or herdr first (`headless` runs non-interactive print-mode turns without one). Everything else works without one. The following limitations apply on macOS:
  - The login service (`--service`) and Fleet's own proxy service are systemd user units, so they need Linux. For the quickstart, leave `fleetd` running in terminal 1. `fab init-local` starts `fabd` in the background, so you don't need a third terminal. Run any proxies manually.
  - Fab jobs on a Mac run without memory or CPU limits and without a sandbox. A job that asks for one of these is refused, for example with `EXECUTOR_REFUSED` for `--isolated-network none`, and the answer names what is missing.
  - Fleet can't read how loaded a Mac is.
  - `tmux` is not preinstalled on stock macOS (`brew install tmux` if you are not using Orca or herdr).
  - Claude Code's native macOS installer puts `claude` in `~/.local/bin/claude`, which is not in macOS's default `PATH`; add `~/.local/bin` to `PATH` or point `seats.claude_exe` at the installed binary. The `headless` window host closes standard input, so use it for print-mode (`-p`) turns and use Orca, tmux or herdr for interactive Claude Code sessions.
  - Keep Fleet's folders in a short path: the full path of its socket file can have at most 103 bytes. Use real paths without links for `FLEET_HOME` and `--config-home`, for example `/private/tmp`, not `/tmp`.
  - To check the sign-in of `agy`, `devin`, `grok` or `opencode`, Fleet needs the `timeout` program. Install it with `brew install coreutils`.
- **Multi-machine Fleet.** Agents on one machine cannot join a Fleet server on another machine yet (Fab already runs jobs on remote machines over SSH).
- **Quota numbers** read `UNKNOWN` until Fleet has a usage reading. Most readings come through Orca today.
- **Some commands** answer "not in fleet 0.1 yet".

## Contributing and help

Read [CONTRIBUTING.md](CONTRIBUTING.md) to build from a checkout and send a change; an agent can start from [AGENTS.md](AGENTS.md). Open an issue to report a bug or ask a question. To change something, open a pull request with a test that fails without your change. This test runs Fab from start to finish; add `--nocapture` at the end to see its output:

```sh
( cd rust && cargo test --locked -p fleetd-fab --test suite -- fab_contract::fabd_binary_lifecycle_settings_and_live_job_execution --exact )
```

## License

[GNU Affero General Public License v3.0](LICENSE). Bundled third-party code keeps its own license. See the [crate licenses and index](scripts/release-licenses/crates). The release archive includes these and the other upstream notices in `THIRD-PARTY-LICENSES`.
