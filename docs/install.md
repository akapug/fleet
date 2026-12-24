# Other ways to install

The [quickstart](../README.md#quickstart) lets you try the console, chat and Fab (Fleet's test runner) without an agent. The installer needs Git, curl, tar, gzip, `sha256sum` (`shasum` on macOS) and the OpenSSH client (`ssh-keygen`), not a compiler.

For a [source build](#what-you-need), skip the release installer.

- **Read it first.** Download `install` from the [release page](https://github.com/akapug/fleet/releases/latest), inspect it and run `sh install` in the download folder. It checks the archive against the SHA-256 in the script. That checks the pair, not the publisher. For offline use, get both files from the same release. The release has prebuilt archives for two platforms: `fleet-linux-x86_64.tar.gz` for Linux x86-64 and `fleet-darwin-arm64.tar.gz` for Apple silicon Macs (the server, console and local Fab jobs run there; see [macOS notes](#macos-notes) for what does not). `uname -sm` names yours. On Linux ARM64 (`aarch64`) or an Intel Mac (`x86_64`), `sh install` stops with `no prebuilt archive` and changes nothing: use the [source build](#what-you-need).
- **Without a network, or from a private page.** Put `install` and your platform's archive (`fleet-linux-x86_64.tar.gz` or `fleet-darwin-arm64.tar.gz`) in one folder and run `sh install` there.
- **Start at login (Linux only).** `sh install --service` writes two systemd user units. It doesn't start them. For the quickstart, save the printed `systemctl` command for later: step 5 needs you to restart the server in the practice checkout. If you already started the Fleet service, stop it with `systemctl --user stop` and the unit name the installer printed before section 4. After the demo, with the foreground server stopped, run the saved command to enable the services.

  With one registered project the service needs no edit. After `fleet projects add`, `fleet land` and `fleet land enter` work there at once, without a restart.

  With more than one registered project, name the one whose changes `fleet land` lands; until you do, it is refused with `binding absent`. `fleet land enter` needs no such line: it works in every project whose team names you, and `fleet projects add` puts you, not your agents, on the team of the project you add ([add an agent](landing.md#set-it-up-once)). Run `systemctl --user edit fleet-fleetd-current.service`, add the lines below with that checkout's full path, then run `systemctl --user restart fleet-fleetd-current.service`.

  ```ini
  [Service]
  ExecStart=
  ExecStart=%h/.fleet/_global/artifacts/fleet/runtime/live/bin/fleetd --registry-binding-home /full/path/to/checkout
  ```

  Keep the empty `ExecStart=` line: without it systemd refuses the service.

Paste the three printed `export` lines into **both terminals**. Start at [section 4](#4-start-the-server).

### Upgrade or go back

Fleet doesn't look for new releases by itself. `fleet --version` says which one you have and [the release page](https://github.com/akapug/fleet/releases) lists them all.

1. Run `fleet-upgrade` for the newest release. You can leave `fleetd` and Fab running. If the shell can't find it, paste the three `export` lines from [section 3](#3-set-up-your-shell) first. A Fleet built from source has no `fleet-upgrade`: in your clone, run `git pull` and `sh scripts/install` instead, then go on with step 2.
2. Restart the server. Press Ctrl-C in its terminal and start it again with the same command as before. If you use the login service, run `systemctl --user restart fleet-fleetd-current.service`.
3. Restart Fab once its jobs have ended. Stop its process as [Remove it](#remove-it) shows, then run `fab init-local` in your project.
4. Run `fleet-upgrade` once more. It changes nothing now, and it names the server or Fab if one still runs the old release.

Your chat, tasks, settings, seats and projects stay. The installer of 0.1.3 and later prints the process numbers for steps 2 and 3. If a setting of yours no longer exists in the new version, `fleetd` says so when it starts and `fleet settings diff` names it.

**If the update stops,** you keep the release you had, and you can run `fleet-upgrade` again. Nothing is changed when there is no network or the disk is full. A download needs about 100 MB in `/tmp` (`TMPDIR=FOLDER fleet-upgrade` uses another folder) and an installed release about 220 MB in `~/.fleet`, plus the download while it unpacks.

**To go back,** run `fleet-upgrade TAG`, for example `fleet-upgrade v0.1.2`, then restart as in steps 2 and 3. We tested going back from 0.1.4 to 0.1.3 on Linux and forward again: chat, settings and projects stayed. On a Mac, skip 0.1.3: its installer stops with a syntax error and changes nothing. If you go back to a version without `fleet-upgrade`, download the later release's `install` and run `sh install` in its folder to return.

Old releases stay in `~/.fleet/_global/artifacts/fleet/runtime/releases`, so going back to one downloads only its small files. To free the space, delete a folder there that `live` does not point to and that nothing runs from.

`fleet-upgrade` checks the signature with the keys in your installed release before running anything from the next one. A signature says who made a release, not that it is good. If your release names no key yet, `fleet-upgrade` warns that it cannot verify the publisher. The first install has no trusted key.

## What you need

For a source build you need:

- Linux (x86-64 or ARM64), or macOS (Apple silicon or Intel).
- git, a C compiler, OpenSSH and curl.
- Current stable Rust and Go 1.23 or later. The [release build](../scripts/release-built-with) uses Rust 1.100.0 and Go 1.27.1.
- About 1 GB of disk for the first build.

### Recommended: cv, the session search

Agents in Fleet look up what earlier sessions said and decided with [cv](https://github.com/emberian/cv) (`cv search WORDS`, `cv show <id>`). Fleet runs without it, but the agent guides, the session commands and the meld's prior-asks row reach for it first. Install it for the user that runs the agents:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/emberian/cv/releases/latest/download/clustervision-installer.sh | sh
cv --version && cv index
```

Run `cv index` again every 15 to 30 minutes (a systemd user timer or cron entry): a search answers from that index. `cv search --batch`, which the meld's prior-asks row asks first because it answers in well under a second, arrives with cv 0.20; until a 0.20 release is out, build it from a clone of the repository with `cargo build --release && make install`. An older cv is asked the slower way. On a machine many agents share, Fleet runs each search from the index alone.

### macOS notes

We ran 0.1.6 on one Mac (Apple silicon): the installer, the server, the console, chat, an agent without a window at work for 30 minutes, its stop, the update from 0.1.5, and the first landing as a person and as an agent: a good change in, a bad one refused, a change taken out again. On 0.1.5 we ran one local Fab job there. We have also run OpenCode in tmux and a single Claude Code seat on Apple silicon (hooks, chat and `headless` print-mode turns). We haven't run any release on an Intel (`x86_64`) Mac or in a Fab network with a Mac in it. The rest is the same program as on Linux. For interactive agent windows, install Orca, tmux or herdr first: macOS comes with none of them (`headless` runs non-interactive print-mode turns without one). Everything else works without one. The installer uses macOS's built-in `shasum -a 256` when `sha256sum` is absent.

These limitations apply on macOS:

- The login service (`--service`) and Fleet's own proxy service are systemd user units, so they need Linux. For the quickstart, leave `fleetd` running in terminal 1. `fab init-local` starts `fabd` in the background, so you don't need a third terminal. Run any proxies manually.
- Fab jobs on a Mac run without memory or CPU limits and without a sandbox. A job that asks for one of these is refused, for example with `EXECUTOR_REFUSED` for `--isolated-network none`, and the answer names what is missing.
- Fleet can't read how loaded a Mac is.
- `tmux` is not preinstalled on stock macOS (`brew install tmux` if you are not using Orca or herdr).
- Claude Code's native macOS installer puts `claude` in `~/.local/bin/claude`, which is not in macOS's default `PATH`; add `~/.local/bin` to `PATH` or point `seats.claude_exe` at the installed binary. The `headless` window host closes standard input, so use it for print-mode (`-p`) turns and use Orca, tmux or herdr for interactive Claude Code sessions.
- Keep Fleet's folders in a short path: the full path of its socket file can have at most 103 bytes. Use real paths without links for `FLEET_HOME` and `--config-home`, for example `/private/tmp`, not `/tmp`.
- To check the sign-in of `agy`, `devin`, `grok` or `opencode`, Fleet needs the `timeout` program. Install it with `brew install coreutils`.

## 1. Build the programs

In terminal 1, start in a folder where `fleet` does not yet exist. Stop if any command fails.

```sh
git clone https://github.com/akapug/fleet.git && cd fleet
```

**Recommended:** run `sh scripts/install` here. It builds and stages Fleet and prints the three lines in [section 3](#3-set-up-your-shell). Paste them into both terminals, then go to [section 4](#4-start-the-server).

**Fleet looks after this clone.** A server built from source fetches the clone's remote every 5 minutes and moves its `main` forward. If the clone has no changes and its branch is already on the remote, Fleet also switches the clone back to `main`. Work you haven't committed or pushed stays as it is. To stop this: `fleet settings set shared_ff.interval_s 0 --because "I update it myself"`.

**By hand instead:** from the same checkout, run:

```sh
( cd rust && cargo build --locked --features fleetd-infra/text-compiled-in -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd )
```

The first build downloads Rust packages from crates.io. It takes two to four minutes on a large machine and longer on a laptop. The Go command line needs no downloads.

**If the first build seems stuck:** on a cold cache it takes several minutes and can stay quiet. Press Ctrl-C, check that you can reach crates.io and that your C/C++ compiler works, and repeat the command above with `--verbose` after `cargo build`.

## 2. Put them in place

Keep this layout: `live` points to `releases/<full commit>`, with `bin/fleetd` and `rules/` together inside that release. If you run the binary straight from the build folder, the server can start without its hook rules (checks that run when agents use tools) and cannot give agents keys.

```sh
(
  set -e
  umask 022
  SHA=$(git rev-parse HEAD)
  RUNTIME="$HOME/.fleet/_global/artifacts/fleet/runtime"
  mkdir -p "$RUNTIME/releases"
  STAGE=$(mktemp -d "$RUNTIME/releases/.stage.XXXXXX")
  sh scripts/stage-fleetd --client "$PWD/rust/target/debug/fleetd" "$STAGE" "$PWD/rust/target/debug/fabd"
  test -x "$STAGE/bin/fabd"
  test ! -e "$RUNTIME/releases/$SHA"
  test ! -L "$RUNTIME/releases/$SHA"
  mv "$STAGE" "$RUNTIME/releases/$SHA"
  "$RUNTIME/releases/$SHA/bin/fleetd" release-manifest "$RUNTIME/releases/$SHA"
  ln -sfn "releases/$SHA" "$RUNTIME/live"
)
```

`stage-fleetd` builds the command line and copies it, the server, Fab, the hook rules and the guides into a temporary folder. If staging fails, stop here. The block leaves `live` alone and never replaces an existing release.

A message that `bin/fab-gate-mint` is missing refers to an optional tool for building Fleet itself. It is expected here. You can still test and push your changes with `fleet land`.

To upgrade, pull, build and run this step again, then restart the server. To go back, point `live` at the earlier folder and restart.

## 3. Set up your shell

Paste these three lines into **both terminals**: the server and the commands you run need the same release. Save them in your shell profile for future terminals, as the installer says: `~/.zshrc` or `~/.zprofile` in zsh, `~/.bash_profile` or `~/.bashrc` on a Mac with bash, `~/.bashrc` or `~/.profile` with bash on Linux, and with `$SHELL` unset `~/.zshrc` or `~/.zprofile` on a Mac and `~/.profile` or `~/.bashrc` on Linux; any other shell gets `~/.profile`.

```sh
export FLEET_ARTIFACT_ROOT="$HOME/.fleet/_global/artifacts/fleet/runtime"
export PATH="$FLEET_ARTIFACT_ROOT/live/entry-points:$FLEET_ARTIFACT_ROOT/live/bin:$PATH"
export FLEETD_KEY_FILE="$HOME/.fleet/_global/fleetd-front/admin-key.json"
```

## 4. Start the server

Start the server in **terminal 1** and leave it running:

```sh
fleetd
```

**Wait for this line in terminal 1** before you type in terminal 2: `fleetd: console http://fleet-HOST.localhost:7433/`, with your computer's name for HOST. The first start creates the administrator key. It can take a minute on a slow machine, and shows nothing until it is ready. It then also names its log, `~/.fleet/_global/fleetd-front/fleetd.log`, where every other line goes; the run before it is kept beside it. If you type too early, commands stop with `Fleet has not run here yet: start fleetd first`. Your install is fine: wait for the line and run the command again.
Open the address in that line to see the console. If the port is busy, the line says `fleetd: console not served` and the server still runs without the console. In terminal 2, choose a free port, for example `fleet settings set console.port 7434 --because "7433 is busy"`. Restart `fleetd` and use the new port. To choose the port before the very first start, when `fleet settings` can't answer yet, write it into the settings file yourself: `mkdir -p ~/.fleet/_global && [ ! -e ~/.fleet/_global/settings.json ] && echo '{"console.port": 7434}' > ~/.fleet/_global/settings.json`.

**To try a reviewed change**, go to [quickstart step 2](../README.md#quickstart) in **terminal 2**. Start with the chat commands, not a second `fleetd`. Steps 3–4 create a practice project and run a local Fab job without an agent. In step 5 two agents change the README, review it, then test and push the change to the practice project's `main` branch. Fleet calls that last step *landing*. You do not need to add the same seats or set up Fab again below.

## 5. Add an agent

For a single agent, install one of these window hosts and choose where the windows open:

- [Orca IDE](https://github.com/stablyai/orca): the default. Open it and enable its `orca-ide` shell launcher. No Fleet setting is needed.
- [tmux](https://github.com/tmux/tmux): `fleet settings set seats.pane_host tmux --because "I use tmux"`.
- [herdr](https://github.com/herdrdev/herdr): start herdr first, then run `fleet settings set seats.pane_host herdr --because "I use herdr"`.

To compare running everything on one laptop against connecting a thin client to an always-on box (each with Orca, herdr, or tmux) and see the memory budgets for each side, read [Thin client, always-on box, and laptop-only setups](thin-client-and-box.md).

Install [Claude Code](https://code.claude.com/docs/en/setup) and read [Security and privacy](../README.md#security-and-privacy) first: agents start with permission prompts off. In terminal 2, work inside the project you want the agent to change, **not the Fleet source checkout**. It needs a Git remote and a commit. Skip the first line if you already registered the practice project. It finds your project's test command, tries it once on main, and sets it for `fleet land enter`; without `--apply` it runs those commands too and asks before it writes ([Land a lane](landing.md#set-it-up-once) says how). `fleet projects add` is an authenticated call: it proves with the key `FLEETD_KEY_FILE` names (the export from step 3, `~/.fleet/_global/fleetd-front/admin-key.json`, created when `fleetd` first starts). In a script or any shell without a terminal that does not read your shell profile, export `FLEETD_KEY_FILE` first or pass `--key-file PATH`; otherwise the client stops before any call with `no seat key (pass --key-file or set FLEETD_KEY_FILE)`, and a key that does not prove itself stops with `authentication_required: this call needs a seat key`:

```sh
fleet projects add "$PWD" --name demo --apply
fleet seat add demo-claude --harness claude-native --family claude --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude" --room demo
fleet seat spawn demo-claude --first-turn 'Run "fleet seat boot-brief", then tell the demo room what this project does.'
```

- Claude agents start on Opus 5.5. To use another model, run `fleet settings set seat.start_model MODEL --because "my plan"` before the first `spawn`.
- A seat is named `<project>-<family>`. A second Claude agent in the same project is `demo-claude-2`.
- `--config-home` keeps each seat's settings separate from `~/.claude`. Finish Claude Code's welcome and sign-in once per seat. Until then the agent waits. In tmux, attach with `tmux attach -t seat-demo-claude` and detach with Ctrl-b then d. In Orca, run `fleet seat where demo-claude`. A saved tab ID can appear even if live status is `UNKNOWN`. Use the value after `orca handle` in place of `HANDLE` in `orca-ide terminal switch --terminal HANDLE`.
- `fleet seat add` prints what it set up. The power compaction line means the agent will keep your own words when its conversation is compacted.
- `fleet seat add` issues the key that identifies the seat to Fleet and says `ENROLLED`. If it says the key **is owed**, Fleet hasn't issued it yet. Run the command it names before the first `spawn`.

### Another agent program

Keep the same window host and project. Instead of adding `demo-claude`, choose **one** example below. Install the program and sign in first, as the user who runs Fleet. Replace the example model with one your account offers.

| Program | Sign in once | Model names |
|---|---|---|
| Antigravity | `agy login`. Then run `agy` once in the project and answer yes when it asks whether you trust the folder. | `agy models` |
| Devin | `devin auth login` | the names Devin shows |
| Grok | `grok login` | `grok models` |
| Claude Code with a proxy | Sign the proxy in to its provider, as its own guide says. | the names your proxy serves |

```sh
# Antigravity
fleet seat add demo-neon --harness vendor-cli --cli agy --family gemini --model gemini-4-neon-high --project demo --cwd "$PWD" --room demo

# Devin
fleet seat add demo-devin --harness vendor-cli --cli devin --family devin --model swe-2-flash --project demo --cwd "$PWD" --room demo

# Grok
fleet seat add demo-grok --harness vendor-cli --cli grok --family grok --model grok-4.7 --project demo --cwd "$PWD" --room demo

# Claude Code with a proxy that you already run
fleet seat add demo-kimi --harness claude-proxy --family kimi --model kimi-k3 --proxy-dir "$HOME/my-proxy" --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-kimi" --room demo
```

- Then run the `fleet seat spawn` line above, with the new name.
- Fleet looks up the model in `seats.name_families`. For example, `gemini-4-neon-high` maps to `neon`, so the seat is `demo-neon`, not `demo-gemini`. If a name does not fit, Fleet refuses it and prints the one to use.
- `--proxy-dir` is your proxy's own folder. Fleet reads two files in it: `config.yaml`, for its `port:` line, and `token`, which holds only the key your proxy accepts from a client (`chmod 600` it). Start the proxy before you spawn the agent.
- `--family` says who makes the model. `fleet seat add` refuses a seat without it, or with `unknown` or the seat's own name, and records nothing.
- Fleet shows the agent's limits only if the proxy reports them. With a plain API key they read `UNKNOWN`.
- [Which agent runs best where](which-agent-runs-best-where.md) lists, for each model family we ran, the program that worked best for it and its recipe line.

## 6. Set up Fab on this machine

Run `fab init-local` inside the registered project. It keeps data in `~/.fab/fabd` and saves the client settings for you. If you ran it before registering the project, run it again here. No extra exports are needed.

**Manual alternative only:** give Fab a data folder of its own and leave the Fab server running:

```sh
fabd --state-root "$HOME/.local/share/fabd" init --if-absent
fabd --state-root "$HOME/.local/share/fabd" serve
```

In another terminal, inside the registered `demo` checkout, use the socket and administrator token only for setup. `me` is the identity (principal) for your client key. `*` grants it all capabilities on this repository. Unset both variables before testing with that key.

```sh
export FABD_SOCKET="$HOME/.local/share/fabd/run/fabd.sock"
export FABD_TOKEN_FILE="$HOME/.local/share/fabd/credentials/domain-admin.token"
fabd admin project.add '{"name":"demo"}'
fabd admin repo.add '{"project":"demo","name":"demo"}'
fabd admin principal.add '{"name":"me"}'
fabd admin grant.add '{"principal":"me","project":"demo","repo":"demo","capability":"*"}'
PUB=$(fabd client-init "$HOME/.fab/demo/fabd-client" --socket "$FABD_SOCKET" --project demo --repo demo)
fabd admin key.add "{\"principal\":\"me\",\"public_key\":\"$PUB\"}"
unset FABD_SOCKET FABD_TOKEN_FILE

fab test -- sh -c 'echo hello from fab; ls'
```

The last line ends with `hello from fab`, your files and `exit=0`. The path after `LOG:` names no file you can open: read the log with `fab logs JOB`. Agents in this project can now use `fab test` too.

## 7. Set up landing

For the practice project, [quickstart step 5](../README.md#quickstart) takes you from a passing Fab job to checking the change on `origin/main`.

With one registered project the server needs nothing more. With several, `fleet land` needs `fleetd` started with `--registry-binding-home "$PWD"` from the registered main checkout; if you use the login service, [give it the checkout's path](#other-ways-to-install) instead. The server must be able to push without a prompt. [Set the test command, test files and reviewed commit](landing.md#set-it-up-once) before landing. Review changes to the test files: with that test command, the lane's copies run.

From a lane with committed work, run `fleet land enter` to test and push to `main` on success. Look for `landed` and the commit. `fleet land --apply` lands too: preview it with `fleet land`, and look for `REPO GATE PASS` (or `REPO GATE REUSED` for an earlier passing result), then `LANDED`.

**Optional: a guard on commits and pushes.** `fab work install-guard --apply`, run in the project's main folder, adds Git hooks that refuse a commit holding one of your private strings, a key or token they recognize, a conflict marker, or another author than the one Git is set to now. After each commit of an agent they add a local Git note that names its session (`work.commit_notes`). Before you run it, create `~/.fleet/_global/private-needles.txt` with one private string per line, run `chmod 600` on it, or point `FAB_PRIVATE_NEEDLES` at your list. A missing file blocks commits; leave it empty only if you have no private strings to check. A `NOT JUDGED` line about `local-names.json` with `CANNOT TELL (exit 2)` after it is expected, and the commit goes on: don't set the variable it names. A push isn't searched for these. [Take the hooks out](#remove-it) before you remove Fleet.

## Pack your own release

`sh scripts/package-release TAG OUT` builds the Linux x86-64 release from this repository: `fleet-linux-x86_64.tar.gz`, `install` and `SHA256SUMS`. It needs musl (`musl-gcc`), Rust's `x86_64-unknown-linux-musl` target and Python 3.11 or newer for the packaging check. For a `TAG` of ours it stops unless your compilers are those in `scripts/release-built-with`; with `FLEET_RELEASE_URL` set to a page of your own it takes yours.

You can pack more platforms than the release page offers:

- `--target aarch64-unknown-linux-musl` builds the Linux ARM64 release with `aarch64-linux-musl-gcc` or `zig`. It writes `fleet-linux-aarch64.tar.gz`, `install` and `SHA256SUMS`.
- `--target aarch64-apple-darwin` and `--target x86_64-apple-darwin` build a Mac archive with `zig cc`: `fleet-darwin-arm64.tar.gz` for Apple silicon or `fleet-darwin-x86_64.tar.gz` for Intel. Each build writes `SHA256SUMS` but no `install`.

To make one installer for several platforms, put the archives beside the Linux build's `install` and run `sh scripts/package-release --stamp-install DIR` on that folder. Signing `SHA256SUMS` for a single Linux build, as the script's header shows, adds a fourth file, `SHA256SUMS.sig`. Installing a prebuilt release needs none of these steps.

The packer builds `THIRD-PARTY-LICENSES` from [reviewed inputs](../scripts/release-licenses/crates) and checks the locked sources and bundle digest, even for a staged build. After a dependency change, run `python3 -I scripts/release-notices.py --crates > notices.new` and review the differences before replacing `scripts/release-licenses/crates`. Check the separate upstream texts in that directory, then run `python3 -I scripts/release-notices.py > notices.new && sha256sum < notices.new > scripts/release-licenses/bundle.sha256`. Commit the updated inputs and digest, not `notices.new`. Without a local vendor directory, Cargo may download the locked sources.

## Check a release yourself

You don't have to trust the published files: the same commit packs to the same bytes. The release names the compilers it was built with in `BUILT-WITH`; a container with the same ones is enough. For Linux x86-64, check out the release tag in a clean clone. If `git describe --tags --exact-match` fails, fetch the tags with `git fetch --tags` and check out the published tag before continuing:

```sh
docker run --rm -v "$PWD":/src:ro ubuntu:26.04 bash -ec '
  apt-get update && apt-get install -y git curl ca-certificates gcc g++ make musl-tools openssh-client python3
  curl -fsSL https://go.dev/dl/go1.27.1.linux-amd64.tar.gz | tar -C /usr/local -xz
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.0 -t x86_64-unknown-linux-musl
  export PATH=/usr/local/go/bin:$HOME/.cargo/bin:$PATH
  git config --global --add safe.directory "*"
  git clone -q /src /root/fleet && cd /root/fleet
  tag=$(git describe --tags --exact-match)
  sh scripts/package-release "$tag" /root/page >/dev/null
  cat /root/page/SHA256SUMS'
```

The Linux x86-64 archive checksum must match the release's `SHA256SUMS`. For a Linux x86-64-only release, the `install` checksum must also match. A multi-platform installer includes other archives' checksums, so this build alone cannot verify it. If a required checksum differs, compare `BUILT-WITH` first: another build of the C compiler or linker gives other bytes.

## Remove it

**Just stopping?** Wait for jobs to finish and stop your seats first. Press Ctrl-C in the `fleetd` terminal. If you started the services from `--service`, run `systemctl --user stop fleet-fleetd-current.service fleet-fabd.service` instead. Even with services enabled, `fab init-local` can leave a separate Fab server running until your next login. Use `ps -ax -o pid,command` to find `fabd --state-root` with your `~/.fab/fabd` path and `serve`. Stop only that process with `kill PID`, replacing `PID` with its number.

**Installed with `--service`?** Remove the two services before you delete Fleet's folders. Otherwise they stay behind and try to start a program that is gone. These lines stop them, turn off their start at login and delete their files, with any change you made through `systemctl --user edit`:

```sh
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
systemctl --user disable --now fleet-fleetd-current.service fleet-fabd.service
rm -f "$units/fleet-fleetd-current.service" "$units/fleet-fabd.service"
rm -rf "$units/fleet-fleetd-current.service.d" "$units/fleet-fabd.service.d"
systemctl --user daemon-reload
```

**Agents or projects in use?** Then Fleet has also written outside its own folders. `fleet claude-changes` lists these places, says which are there now (`not looked for` where the place holds a `*` or a name of yours), and also lists what Fleet changed in your Claude Code folders. Run it while the server still runs. "That program" is agy for `~/.gemini`, Grok for `~/.grok`, and Devin, Cursor, OpenCode or Grok for `~/.claude`. While such an agent runs, Fleet looks every 15 minutes and puts a missing one back. A `skills` link that points nowhere counts as none. A name after "to stop it" is a setting: turn it off with `fleet settings set NAME false --because "WHY"`:

| Place | When Fleet writes it | How to remove it |
|---|---|---|
| `~/.gemini/config/hooks.json` | an agent of that program is added or starts | delete the entry named `fleet` |
| `~/.gemini/config/rules/fleet-seat-guide.md` | an agent of that program starts, and at each upgrade | `rm ~/.gemini/config/rules/fleet-seat-guide.md` |
| `~/.grok/rules/fleet-seat-guide.md` | an agent of that program starts, and at each upgrade | `rm ~/.grok/rules/fleet-seat-guide.md` |
| `~/.gemini/antigravity-cli/settings.json` | an agent of that program starts: its project folder is marked as trusted | delete your agents' folders from the list |
| `~/.grok/trusted_folders.toml` | an agent of that program starts: its project folder is marked as trusted | delete your agents' folders from the list |
| `~/.gemini/config/skills` | an agent of that program starts, and at each upgrade, only where you have no `skills` there: a link to Fleet's skills | `rm ~/.gemini/config/skills` if it is a link into `~/.fleet` |
| `~/.claude/skills` | an agent of that program starts, and at each upgrade, only where you have no `skills` there: a link to Fleet's skills | `rm ~/.claude/skills` if it is a link into `~/.fleet` |
| `<project>/.git/config` | `fleet projects add --apply`, and each lane an agent claims | `fleet projects forget NAME --apply` before you remove Fleet; after it `git config --unset fab.trunkRef; git config --unset fab.trunkRemote` in the project; `git branch -D lane/NAME` takes a lane's lines out with its branch |
| `~/.config/orca/claude-profiles/*` | only once you turn `precompute.force_all_homes` on, then every few minutes, in each Claude account Orca keeps, also one that no agent of yours uses: one flag in its `.claude.json` | nothing: it is Claude Code's own cache, and Claude Code fetches it again (to stop it: `precompute.force_all_homes`) |
| `~/.trash` | cleanup moves old logs and finished work here and deletes nothing | look through `gcloop`, `work-gc` and `fleet-disk` in it, then delete them; the setting stops the server's own cleanup, not a `fab work gc --apply` you run (to stop it: `gcloop.enabled`) |
| `<mount>/.fleet-trash` | the same cleanup, for a file on another disk or mount: the folder is at the top of that mount | look through it, then delete it (to stop it: `gcloop.enabled`) |
| `~/corpus-archive` | only when you run `fleet corpus backup`: copies of your agents' transcripts and your own | delete it if you do not want the copies |
| `~/.cache/fleet/config-backups` | Fleet changes a settings file of an agent program: copies of the file as it was before | delete it if you do not want the copies |
| `~/.local/bin/agent` | only when it is a broken link into `~/.grok`: it then leads to Grok's own `agent` again | nothing: it is Grok's link (to stop it: `incidents.effects_enabled`) |

In Orca, Fleet can leave a workspace for `~/.fleet/orca-panes` and a short note under a project's name: remove both in Orca. `fleet land --apply` also keeps the test results of what it pushed in the project's `.git/fleet-push-verdicts`. You can delete that folder.

**Uninstalling?** Back up anything you need first. If Fleet's hooks are in your own Claude Code settings (0.1.2 could add them, and so does a folder you list in `door.hook_homes`), take them out while the server still runs: `fleet seat supervise --remove-hooks ~/.claude` shows what would go, and `--apply` at the end does it. Your own hooks stay. A `settings.json.fleet-backup` beside the file is a copy Fleet made before it wrote there; 0.1.2 made none. Removing `~/.fleet`, `~/.fab` and `~/.local/share/fabd` erases chat, tasks and keys. Take any config backup you still need out of the folder named above. Then remove the cache with the lines below. Fleet locks the folder of each lane in `<project>-wt`: copy out what you still need, then `git worktree remove -f -f FOLDER` deletes it with every change you did not commit. Remove the three `export` lines from your shell profile.

The cache holds the server's usage readings, with the names of your accounts. It lies in `~/.cache/fleet`, and on a Mac also in `~/Library/Caches/fleet`. These lines delete the files Fleet makes there, each known by its name, also the config backups, and then the folder once it is empty. A file they don't know stays, and they print where it is:

```sh
for cache in "$HOME/.cache/fleet" "$HOME/Library/Caches/fleet" "${XDG_CACHE_HOME:-/dev/null}/fleet"; do
  if [ -L "$cache" ]; then echo "left, a link: $cache"; continue; fi
  [ -d "$cache" ] || continue
  ( cd "$cache" || exit
    find . -type f | grep -Ex '\./(vitals\.json|usage-reader\.json|native-usage-history\.jsonl|config-backups/([0-9]{8}T[0-9]{6}-[0-9]+__[0-9a-f]+(\.orig)?|\.write(-[0-9a-f]+)?\.lock)|chat-intents/([0-9a-f]{32}|\.tmp-[0-9]+)|printed-rings/[0-9a-f]{16}(\.tmp)?)' |
      while IFS= read -r made; do rm -f "$made"; done
    rmdir config-backups chat-intents printed-rings fab-ask-overlay 2>/dev/null )
  rmdir "$cache" 2>/dev/null || { echo "left, not made by Fleet:"; find "$cache" -mindepth 1 ! -type d; }
done
```

**Did you arm the guard with `fab work install-guard`?** Its hooks stay in the project, and without Fleet they refuse every commit and push. In each such project's main folder, take them out. Hooks of your own that the guard kept come back. If you have since written another hook of the same name, that one stays and the kept one keeps its `.fab-user` name:

```sh
( cd .git/hooks && chmod u+w . &&
  { grep -l '^# fab work managed hook:' * || true; } | xargs rm -f &&
  for f in *.fab-user; do [ ! -e "$f" ] || mv -n "$f" "${f%.fab-user}"; done ) &&
git config --unset fab.guard.profile
```

If the project keeps its own hooks in a folder Git tracks (`core.hooksPath`), the guard lies in `.git/fab-hooks` instead: delete that folder, and take the line that runs it out of your own hooks. If `git config merge.jsonl-keyed.driver` names a `fleetd`, unset it too.
