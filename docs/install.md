# Install guide

Start with the [Quickstart](../README.md#quickstart). This page has the rest: other machines, other windows, a step that stops. See also [upgrade or go back](running.md#upgrade-or-go-back) and [remove it](remove.md).

## 1. Install

You need Linux x86-64 or an Apple silicon Mac, with Git 2.41 or newer (Fleet installs with an older one, but landing a change may not work), curl, tar, gzip, `sha256sum` (`shasum` on macOS) and OpenSSH (`ssh-keygen`), but no compiler. On Linux ARM64 (`aarch64`) or an Intel Mac (`x86_64`), the installer stops with `no prebuilt archive` and changes nothing: [build from source](build-from-source.md) there. `uname -sm` names yours. Only to join a room on another computer or a website, or to keep secrets in Fleet, you also need [age](https://github.com/FiloSottile/age): `sudo apt install age`, or `brew install age` (we ran 1.2.1 and 1.4.0).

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
- **[Start at login](running.md#start-at-login)**, on Linux and macOS.
- **[In a container](https://github.com/akapug/fleet/tree/main/contrib/box#readme)**, by one command, with a small team of agents. It needs docker and a model server of your own.

## 2. Start the server

- **Wait for `fleetd: console http://fleet-HOST.localhost:7433/`**, the address of Fleet's web page, with your computer's name for HOST. Before that, commands stop with `Fleet has not run here yet: start fleetd first`. A slow machine can take a minute.
- **`fleetd: console not served`:** [choose another port](running.md#another-port).

## 3. Add an agent

**Agents start with permission prompts off**: read [Security and privacy](security.md) first. Choose the program for their windows:

- [Orca IDE](https://github.com/stablyai/orca), a desktop app: Fleet takes it by itself where it is installed, else herdr, else tmux, else `headless`. Open it and enable its `orca-ide` shell launcher.
- [tmux](https://github.com/tmux/tmux): `fleet settings set seats.pane_host tmux --because "I use tmux"`.
- [herdr](https://github.com/herdrdev/herdr): start it first. The same line, with `herdr`.
- `headless`: the same line; no window, a log file. A message starts the program's next turn, in the same session. [What it gives and takes](thin-client-and-box.md#with-no-window).

`fleet projects add` asks what to keep; with `--apply` it doesn't. [More](landing.md#set-it-up-once).

`fleet seat add app-claude --approve-start` takes the project, folder and chat room from the folder you are in. It prints [what it chose](which-agent-runs-best-where.md#what-fleet-chooses-for-you) and the flag that changes it; with `--dry-run` it only prints. A seat is a named agent; its name is the project and the maker of its model: `app-claude`, or `app-qwen` for a Qwen model in any program. Once the project has a second Claude agent, that one is named after its area, like `app-review-claude`. With Codex signed in (`codex login`), `fleet seat add app-codex` uses your own Codex login with no key or proxy needed, and `fleet seat spawn app-codex` starts it. Fleet looks for the program on your own `PATH` first, then on the server's, then in `~/.local/bin` and the usual install folders, so `add` finds one you installed after `fleetd` started. If the start then says it is not installed, start `fleetd` again from a terminal that finds it (if the login service runs it, [stop that first](running.md#start-at-login)). Our own release checks ran this wiring against a stand-in agent rather than a real Codex sign-in, so the first `codex login` run is the real test. Look at two things:

- **Its key**, which proves to Fleet who it is. `ENROLLED`: it has one. If the key **is owed** (not made yet), run the command that `add` names. With more than one project, also run the `fleet team set` command it names: it lets the agent land here.
- **Its model.** Claude agents start on Opus; `fleet seat add` says which version. For another, add `--model MODEL`, a full name in that form. For Claude agents that have no model of their own (not other agent programs, non-Claude model families, or seats pinned by `--model`, `fleet seat model`, `seat.model_optouts`, or `seat.models_by_name`): `fleet settings set seat.start_model MODEL --because "my plan"`.

**Somebody else pays for this project?** `fleet projects account app --sign-in --apply` gives it a Claude account of its own: somebody of that project types `/login` in the window of the first of its agents to start, and none of its local Claude Code agents starts on yours. This covers local Claude Code seats without a custom `--endpoint` (not other CLIs or remote seats), and agents already running are not stopped — they switch at their next start or `fleet seat relaunch`. With `--api-key` in place of `--sign-in` it asks for an API key instead; under the default `tool_secrets.backend` (`age`), Fleet keeps that key encrypted, for which [age](https://github.com/FiloSottile/age) has to be installed (the `file` backend stores unencrypted files instead).

### Look at the agent

- **`spawn` refuses because of folder trust?** `fleet seat add` had no `--approve-start`. Give the same line again with `--approve-start --replace`.
- **It sits idle waiting to sign in?** If the agent started on a fresh folder of its own (or an unsigned project account) rather than an already signed-in shared home, type `/login`, then paste its first message, the one after `--first-turn`.
- **In Orca**, `fleet seat where app-claude` prints a handle. Put it in place of `HANDLE` in `orca-ide terminal switch --terminal HANDLE`.
- **Without a browser:** `fleet chat read --room app`.

### Recommended: cv, the session search

[cv](https://github.com/emberian/cv) finds what earlier sessions said. Fleet runs without it, but its guides ask it first, and a *fold*, which carries a long session on in a shorter copy, needs it. Install it as the user who runs the agents, and [keep its index fresh](running.md#when-an-index-pass-ends-red):

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/emberian/cv/releases/latest/download/clustervision-installer.sh | sh
cv index
```

## 4. Optional: run tests as jobs

On one machine you can skip this: lanes and landing work without it. Fab runs builds and tests as jobs, here or on [other machines](more-machines.md): [which of your computers can do what](which-computer.md). In your project, after `fleet projects add` (before it, Fab names the project `scratch`; if you did that, run `fab init-local` again):

```sh
fab init-local
fab test -- sh -c 'echo hello from fab; ls'
```

You see `hello from fab`, your files and `exit=0`. `fab logs JOB` shows it again, with the job's id, `job_...`, for JOB.

## 5. Land a change

`fleet land enter` puts a lane on your remote's `main` after a quick check, and your tests run right behind it. The server does the push, so `git push` to `main` must work without a question. [Land a lane](landing.md) has the settings, what lands flagged for your veto and a second reader, and a guard for your commits.

Next: [two agents](two-agents.md), [other agent programs](which-agent-runs-best-where.md#add-one), or [an always-on machine](thin-client-and-box.md).

## Call your agents by phone

You ring from your phone's own calling app and talk to the voice of the Voice page. You bring three servers of your own, one to answer, one to hear and one to speak; Fleet ships none. No phone can call, and nothing listens for one, until you have set it up on that phone.

**You need:**

- Linux for Fleet, with `python3` 3.12 or later, `node` 22.13 or later (the first on `fleetd`'s `PATH`) and the library `libopus.so.0`.
- [Tailscale](https://tailscale.com) on the computer and on the phone. Calls go over that private network alone.
- Three servers: a model that answers (OpenAI-compatible chat completions, using the model name you set in `console.voice_front_model`), one that writes down speech (OpenAI-compatible `/v1/audio/transcriptions`; Fleet sends `model` as `nemo-parakeet-tdt-0.6b-v3`) and one that speaks ([Kokoro-FastAPI](https://github.com/remsky/Kokoro-FastAPI)'s `/v1/audio/speech`, answering in WAV; Fleet sends `model` as `kokoro`). [What leaves the machine](security.md#voice-calls) says what each one gets.
- A calling app on the phone. We tried [baresip](https://github.com/juha-h/baresip) **96.1.7** on Android, from the [Play Store](https://play.google.com/store/apps/details?id=com.tutpro.baresip), [F-Droid](https://f-droid.org/packages/com.tutpro.baresip/) or its [GitHub release](https://github.com/juha-h/baresip-studio/releases/tag/96.1.7). iPhone is untried, and so is every other SIP app. To check a file from GitHub, run `apksigner verify --print-certs app-release.apk` (from the Android SDK's build tools) on a computer: the SHA-256 digest of the certificate is `fecc79c20ab725b9b78bb16a75ba9a04092822cf52ba32e4a437170a68020602`, as the app's [README](https://github.com/juha-h/baresip-studio#readme) says. Fleet ships no calling app of its own. Where `_global/fleet-call/` in Fleet's folder holds a `FleetCall.apk` (a build of baresip, package `net.fleet.call`, that takes the set-up link), its `LICENSE.txt` and a one-line `version.txt`, **Calls** offers that one to a signed-in device first. Its set-up link is offered on the page's `https` address alone: each call is signed by that browser.

**On the computer:**

1. In a project's folder, run `fab init-local` ([section 4](#4-optional-run-tests-as-jobs)). A phone can only sign in when Fleet can read Fab's list of computers, which this makes.
2. [Open the console to the phone](other-computers.md#read-the-console-from-your-laptop): set `console.tailnet_bind`, `console.tailnet_peers` and `console.owner_logins` as told there, with the phone's address and your Tailscale login.
3. Name your three servers, with your own addresses, and the model's name as your server knows it:

```sh
fleet settings set console.voice_front_url http://127.0.0.1:8000 --because "my voice"
fleet settings set console.voice_front_model MODEL --because "my voice"
fleet settings set console.voice_stt parakeet --because "my voice"
fleet settings set console.voice_stt_url http://127.0.0.1:8001/v1/audio/transcriptions --because "my voice"
fleet settings set console.voice_tts kokoro --because "my voice"
fleet settings set console.voice_kokoro_url http://127.0.0.1:8880/v1/audio/speech --because "my voice"
```

   `parakeet` and `kokoro` choose how Fleet talks to those servers, and Fleet sends fixed model names in the requests (`nemo-parakeet-tdt-0.6b-v3` to the transcription server and `kokoro` to the speech server), so each server must accept or ignore that name.
4. Restart `fleetd`.

**On the phone:**

1. Open `http://A:7433/on-you`, with the computer's Tailscale address for A, and press **Sign in on this device**.
2. Open **Menu**, **Settings**, then **Calls** under **This device**, and do the three steps there: get the app and allow what it asks for, add the account `me@fleet` in it, press **Use this phone for calls**.
3. Press **Make a test call**. The app opens and the call connects. Speak, and the voice answers. The red button ends the call.

A plain `http` page is enough for these calls. HTTPS is needed only to talk in the page itself, and for the set-up link of Fleet's own calling app. If something is missing on the computer, **Calls** names it. **Turn calls off** there ends it.

## On Windows

Fleet runs inside WSL2. We have not run Fleet on Windows, so treat this as untested.

1. In PowerShell as administrator, run `wsl --install`, then restart.
2. Inside that Linux, install and start Fleet, with the part 1 install line and its three `export` lines:

```sh
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/akapug/fleet/releases/latest/download/install | sh
export FLEET_ARTIFACT_ROOT="$HOME/.fleet/_global/artifacts/fleet/runtime"
export PATH="$FLEET_ARTIFACT_ROOT/live/entry-points:$FLEET_ARTIFACT_ROOT/live/bin:$PATH"
export FLEETD_KEY_FILE="${FLEETD_KEY_FILE:-$HOME/.fleet/_global/fleetd-front/admin-key.json}"
fleetd
```

Wait for the `fleetd: console` line, then work in a second terminal that has the same three `export` lines.

To start Fleet at login, add `[boot]` and `systemd=true` to `/etc/wsl.conf`, run `wsl --shutdown` in Windows, then run the install line again, ending in `sh -s -- --service` in place of `sh`. Keep projects in the Linux home, not under `/mnt/c`: that file system is slow. More on WSL: <https://learn.microsoft.com/en-us/windows/wsl/>

## macOS notes

What we ran on a Mac, and what not, is on [What we tested](what-we-tested.md#on-a-mac). With an earlier version we also ran a single Claude Code seat there.

- **Services:** `sh install --service` (after the one-line install: that line, ending in `sh -s -- --service`) writes the login service on a Mac too: two LaunchAgents, `fleet-fleetd-current.plist` and `fleet-fabd.plist`, in `~/Library/LaunchAgents`. They load at your next login, or now with the `launchctl bootstrap gui/$(id -u)` lines the installer prints. On Linux the same flag writes the two systemd user units, unless systemd is not running there (a container): then it writes no unit and says so. Fleet's own proxy service stays a systemd user unit, Linux only. To keep a Mac from sleeping under an always-on front, `fleet settings set fleetd.keep_awake true --because "this Mac runs Fleet at login"` makes `fleetd`, from its next start, hold `caffeinate -i` while it runs (off by default).
- **Fab jobs** that this Mac runs for itself run without memory or CPU limits. They also run without a sandbox, as on every computer Fleet itself runs on. Fleet can't read how loaded a Mac is.
- **`brew install tmux coreutils`:** macOS has no window program. Some of Fleet's agent sign-in checks still name `timeout`; the [guard on commits and pushes](landing.md#a-guard-on-commits-and-pushes) does not — it bounds its scans with `timeout`, `gtimeout` (the name brew's coreutils gives it) or perl's alarm, and perl is on every Mac. If `command -v timeout` then prints nothing, put `$(brew --prefix coreutils)/libexec/gnubin` in your `PATH` for the checks that do.
- **Claude Code's own installer** puts `claude` in `~/.local/bin`, which is not in the default `PATH`. Add it, or point `seats.claude_exe` at the program.
- **Short, real paths:** the path of Fleet's socket file can have at most 103 bytes. For `FLEET_HOME` and `--config-home` use folders without links, such as `/private/tmp`, not `/tmp`.
