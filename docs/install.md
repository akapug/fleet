# Install guide

Start with the [Quickstart](../README.md#quickstart). This page has the rest: other machines, other windows, a step that stops. See also [upgrade or go back](running.md#upgrade-or-go-back) and [remove it](remove.md).

## 1. Install

You need Linux x86-64 or an Apple silicon Mac, with Git 2.41 or newer (Fleet installs with an older one, but landing a change may not work), curl, tar, gzip, `sha256sum` (`shasum` on macOS) and OpenSSH (`ssh-keygen`), but no compiler. On Linux ARM64 (`aarch64`) or an Intel Mac (`x86_64`), the installer stops with `no prebuilt archive` and changes nothing: [build from source](build-from-source.md) there. `uname -sm` names yours.

Install, set the three variables and start the server:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/akapug/fleet/releases/latest/download/install | sh
export FLEET_ARTIFACT_ROOT="$HOME/.fleet/_global/artifacts/fleet/runtime"
export PATH="$FLEET_ARTIFACT_ROOT/live/entry-points:$FLEET_ARTIFACT_ROOT/live/bin:$PATH"
export FLEETD_KEY_FILE="${FLEETD_KEY_FILE:-$HOME/.fleet/_global/fleetd-front/admin-key.json}"
fleetd
```

Wait for the `fleetd: console` line, then work in a second terminal that has the same three `export` lines.

Put the three `export` lines into the startup file that the installer names too. Other ways to install:

- **Read it first.** Download `install` from the [release page](https://github.com/akapug/fleet/releases/latest) and run `sh install` in its folder. It checks the archive against the SHA-256 in the script: the pair, not the publisher.
- **Without a network.** Put `install` and your archive from the same release, `fleet-linux-x86_64.tar.gz` or `fleet-darwin-arm64.tar.gz`, in one folder and run `sh install` there.
- **[Start at login](running.md#start-at-login)**, on Linux.

## 2. Start the server

- **Wait for `fleetd: console http://fleet-HOST.localhost:7433/`**, the address of Fleet's web page, with your computer's name for HOST. Before that, commands stop with `Fleet has not run here yet: start fleetd first`. A slow machine can take a minute.
- **`fleetd: console not served`:** [choose another port](running.md#another-port).

## 3. Add an agent

**Agents start with permission prompts off**: read [Security and privacy](security.md) first. Choose the program for their windows:

- [Orca IDE](https://github.com/stablyai/orca), a desktop app, is the default. Open it and enable its `orca-ide` shell launcher.
- [tmux](https://github.com/tmux/tmux): `fleet settings set seats.pane_host tmux --because "I use tmux"`.
- [herdr](https://github.com/herdrdev/herdr): start it first. The same line, with `herdr`.
- `headless`: the same line; no window, a log file. It closes standard input, so it is for print-mode (`-p`) turns only.

`fleet projects add` asks what to keep; with `--apply` it doesn't. [More](landing.md#set-it-up-once).

`fleet seat add app-claude --approve-start` takes the project, folder and chat room from the folder you are in. It prints [what it chose](which-agent-runs-best-where.md#what-fleet-chooses-for-you) and the flag that changes it; with `--dry-run` it only prints. A seat is a named agent; its name is the project and the maker of its model: `app-claude`, or `app-qwen` for a Qwen model in any program. A second Claude is `app-claude-2`. With Codex signed in (`codex login`), `fleet seat add app-codex` uses your own Codex login with no key or proxy needed, and `fleet seat spawn app-codex` starts it. Fleet looks for the program on your own `PATH` first, then on the server's, then in `~/.local/bin` and the usual install folders, so `add` finds one you installed after `fleetd` started. If the start then says it is not installed, start `fleetd` again from a terminal that finds it. Our own release checks ran this wiring against a stand-in agent rather than a real Codex sign-in, so the first `codex login` run is the real test. Look at two things:

- **Its key**, which proves to Fleet who it is. `ENROLLED`: it has one. If the key **is owed** (not made yet), run the command that `add` names. With more than one project, also run the `fleet team set` command it names: it lets the agent land here.
- **Its model.** Claude agents start on Opus; `fleet seat add` says which version. For another, add `--model MODEL`, a full name in that form. For all agents: `fleet settings set seat.start_model MODEL --because "my plan"`.

### Look at the agent

- **`spawn` refuses because of folder trust?** `fleet seat add` had no `--approve-start`. Give the same line again with `--approve-start --replace`.
- **It sits idle?** Type `/login`: it has settings of its own, without your sign-in. Then paste its first message, the one after `--first-turn`.
- **In Orca**, `fleet seat where app-claude` prints a handle. Put it in place of `HANDLE` in `orca-ide terminal switch --terminal HANDLE`.
- **Without a browser:** `fleet chat read --room app`.

### Recommended: cv, the session search

[cv](https://github.com/emberian/cv) finds what earlier sessions said. Fleet runs without it, but its guides ask it first, and a *fold*, which carries a long session on in a shorter copy, needs it. Install it as the user who runs the agents, and [keep its index fresh](running.md#when-an-index-pass-ends-red):

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/emberian/cv/releases/latest/download/clustervision-installer.sh | sh
cv index
```

## 4. Optional: run tests as jobs

On one machine you can skip this: lanes and landing work without it. Fab runs builds and tests as jobs, here or on [other machines](more-machines.md). In your project, after `fleet projects add` (before it, Fab names the project `scratch`; if you did that, run `fab init-local` again):

```sh
fab init-local
fab test -- sh -c 'echo hello from fab; ls'
```

You see `hello from fab`, your files and `exit=0`. `fab logs JOB` shows it again, with the job's id, `job_...`, for JOB.

## 5. Land a change

`fleet land enter` tests a lane and puts it on your remote's `main`. The server does the push, so `git push` to `main` must work without a question. [Land a lane](landing.md) has the settings, what lands flagged for your veto and a second reader, and a guard for your commits.

Next: [two agents](two-agents.md), [other agent programs](which-agent-runs-best-where.md#add-one), or [an always-on machine](thin-client-and-box.md).

## macOS notes

What we ran on a Mac, and what not, is on [What we tested](what-we-tested.md#on-a-mac). With an earlier version we also ran a single Claude Code seat there.

- **Services:** the login service and Fleet's own proxy service are systemd user units, for Linux only. Leave `fleetd` in terminal 1 and run any proxy yourself.
- **Fab jobs** that this Mac runs for itself run without memory or CPU limits, and without a sandbox, as on every computer Fleet itself runs on. Fleet can't read how loaded a Mac is.
- **`brew install tmux coreutils`:** macOS has no window program, and Fleet needs `timeout` to check the sign-in of `agy`, `codex`, `devin`, `grok` or `opencode`. If `command -v timeout` then prints nothing, put `$(brew --prefix coreutils)/libexec/gnubin` in your `PATH`.
- **Claude Code's own installer** puts `claude` in `~/.local/bin`, which is not in the default `PATH`. Add it, or point `seats.claude_exe` at the program.
- **Short, real paths:** the path of Fleet's socket file can have at most 103 bytes. For `FLEET_HOME` and `--config-home` use folders without links, such as `/private/tmp`, not `/tmp`.
