# Other ways to install

The [quickstart](../README.md#quickstart) lets you try the console, chat and Fab (Fleet's test runner) without an agent. The installer needs Git, curl, tar, gzip, `sha256sum` (`shasum` on macOS) and the OpenSSH client (`ssh-keygen`), not a compiler.

For a [source build](#what-you-need), skip the release installer.

- **Read it first.** Download `install` from the [release page](https://github.com/akapug/fleet/releases/latest), inspect it and run `sh install` in the download folder. It checks the archive against the SHA-256 in the script. That checks the pair, not the publisher. For offline use, get both files from the same release. The release has prebuilt archives for two platforms: `fleet-linux-x86_64.tar.gz` for Linux x86-64 and `fleet-darwin-arm64.tar.gz` for Apple silicon Macs (the server, console and local Fab jobs run there; see [macOS notes](#macos-notes) for what does not). `uname -sm` names yours. On Linux ARM64 (`aarch64`) or an Intel Mac (`x86_64`), `sh install` stops with `no prebuilt archive` and changes nothing: use the [source build](#what-you-need).
- **Without a network, or from a private page.** Put `install` and your platform's archive (`fleet-linux-x86_64.tar.gz` or `fleet-darwin-arm64.tar.gz`) in one folder and run `sh install` there.
- **Start at login (Linux only).** `sh install --service` writes two systemd user units. It doesn't start them. For the quickstart, save the printed `systemctl` command for later: step 5 needs you to restart the server in the practice checkout. After the demo, with the foreground server stopped, run the saved command to enable the services.

Paste the three printed `export` lines into **both terminals**. Start at [section 4](#4-start-the-server).

### Upgrade or go back

Run `fleet-upgrade` for the newest release or `fleet-upgrade TAG` with a specific release tag. Restart `fleetd` and `fabd` afterwards. Fleet reuses releases already in `~/.fleet/_global/artifacts/fleet/runtime/releases`. If you go back to a version without `fleet-upgrade`, download the later release's `install` and run `sh install` in its folder to return.

`fleet-upgrade` checks the signature with the keys in your installed release before running anything from the next one. A signature says who made a release, not that it is good. If your release names no key yet, `fleet-upgrade` warns that it cannot verify the publisher. The first install has no trusted key.

## What you need

For a source build you need:

- Linux (x86-64 or ARM64), or macOS (Apple silicon or Intel).
- git, a C compiler, OpenSSH and curl.
- Current stable Rust and Go 1.23 or later. The [release build](../scripts/release-built-with) uses Rust 1.100.0 and Go 1.27.1.
- About 1 GB of disk for the first build.

### macOS notes

On Apple silicon (`arm64`) and Intel (`x86_64`) Macs, the server, console, chat, tasks, lanes, hook rules, melds, landing, live seat census (via Darwin `libproc`/`sysctl`) and local Fab jobs work. To start an agent, install Orca, tmux or herdr first: macOS comes with none of them, and the only agent setup tested on a Mac so far is OpenCode in tmux. Everything else works without one. The installer uses macOS's built-in `shasum -a 256` when `sha256sum` is absent.

These limitations apply on macOS:

- `--service` and managed `claude-proxy` systemd units require Linux. For the quickstart, leave `fleetd` running in terminal 1. `fab init-local` starts `fabd` in the background, so you don't need a third terminal. Run any proxies manually.
- Linux-only kernel isolation (`cgroups` v2 memory/CPU quotas and seat freezing, CPU affinity `sched_setaffinity`, `netlink`/`sock_diag` socket diagnostics, and `bwrap` bubblewrap sandboxing) is unavailable and returns `Unsupported` by name; local `fab` jobs run using process groups without CPU pinning.
- Linux `/proc/pressure` (PSI) stall readings and Linux `/proc` host vitals are unavailable (live process census for `fleet seat list`/`status`/`where`, `fleet seat relaunch`, and the `headless` pane host uses macOS `libproc`/`sysctl`).
- `tmux` is not preinstalled on stock macOS (`brew install tmux` if you are not using Orca or herdr).
- Unix socket paths are capped at 103 bytes (no `/proc/self/fd` bypass), and `FLEET_HOME` / `--config-home` must use real paths without symlinks (for example `/private/tmp`, not `/tmp`).
- Non-Claude vendor CLI login probes (`agy`, `devin`, `grok`, `opencode`) invoke `timeout` (install GNU `coreutils` via Homebrew if you use those harnesses).

## 1. Build the programs

In terminal 1, start in a folder where `fleet` does not yet exist. Stop if any command fails.

```sh
git clone https://github.com/akapug/fleet.git && cd fleet
```

**Recommended:** run `sh scripts/install` here. It builds and stages Fleet and prints the three lines in [section 3](#3-set-up-your-shell). Paste them into both terminals, then go to [section 4](#4-start-the-server).

**By hand instead:** from the same checkout, run:

```sh
( cd rust && cargo build --locked -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd )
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
  ln -sfn "releases/$SHA" "$RUNTIME/live"
)
```

`stage-fleetd` builds the command line and copies it, the server, Fab, the hook rules and the guides into a temporary folder. If staging fails, stop here. The block leaves `live` alone and never replaces an existing release.

The messages `this release ships no lander` and `this release ships no bin/fab-gate-mint` refer to optional tools for building Fleet itself. They are expected here. You can still test and push your changes with `fleet land`.

To upgrade, pull, build and run this step again, then restart the server. To go back, point `live` at the earlier folder and restart.

## 3. Set up your shell

Paste these three lines into **both terminals**: the server and the commands you run need the same release. Save them in your shell profile for future terminals, as the installer says: `~/.zshrc` or `~/.zprofile` on macOS, `~/.profile` or `~/.bashrc` on Linux.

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

The first start creates the administrator key. Open the console address `fleetd` prints when it starts: `http://fleet-HOST.localhost:7433/`, with your computer's name for HOST. If the port is busy, the server still runs without the console. In terminal 2, choose a free port, for example `fleet settings set console.port 7434 --because "7433 is busy"`. Restart `fleetd` and use the new port.

**To try a reviewed change**, go to [quickstart step 2](../README.md#quickstart) in **terminal 2**. Start with the chat commands, not a second `fleetd`. Steps 3–4 create a practice project and run a local Fab job without an agent. In step 5 two agents change the README, review it, then test and push the change to the practice project's `main` branch. Fleet calls that last step *landing*. You do not need to add the same seats or set up Fab again below.

## 5. Add an agent

For a single agent, install one of these window hosts and choose where the windows open:

- [Orca IDE](https://github.com/stablyai/orca): the default. Open it and enable its `orca-ide` shell launcher. No Fleet setting is needed.
- [tmux](https://github.com/tmux/tmux): `fleet settings set seats.pane_host tmux --because "I use tmux"`.
- [herdr](https://github.com/herdrdev/herdr): start herdr first, then run `fleet settings set seats.pane_host herdr --because "I use herdr"`.

Install [Claude Code](https://code.claude.com/docs/en/setup) and read [Security and privacy](../README.md#security-and-privacy) first: agents start with permission prompts off. In terminal 2, work inside the project you want the agent to change, **not the Fleet source checkout**. It needs a Git remote and a commit. Skip the first line if you already registered the practice project:

```sh
fleet projects add "$PWD" --name demo --apply
fleet seat add demo-claude --harness claude-native --family claude --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude" --room demo
fleet seat spawn demo-claude --first-turn 'Run "fleet seat boot-brief", then tell the demo room what this project does.'
```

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

The last line ends with `hello from fab`, your files and `exit=0`. Agents in this project can now use `fab test` too.

## 7. Set up landing

For the practice project, [quickstart step 5](../README.md#quickstart) takes you from a passing Fab job to checking the change on `origin/main`.

For your own project, restart `fleetd` with `--registry-binding-home "$PWD"` from the registered main checkout. The server must be able to push without a prompt. [Set the test command, test files and reviewed commit](landing.md#set-it-up-once) before landing. Review changes to the test files: the lane's copies run.

From a lane with committed work, preview with `fleet land`. Run `fleet land --apply` to test and push to `main` on success. Look for `REPO GATE PASS` (or `REPO GATE REUSED` for an earlier passing result), then `LANDED`.

## Pack your own release

`sh scripts/package-release TAG OUT` builds the Linux x86-64 release from this repository: `fleet-linux-x86_64.tar.gz`, `install` and `SHA256SUMS`. It needs musl (`musl-gcc`), Rust's `x86_64-unknown-linux-musl` target and Python 3.11 or newer for the packaging check.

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

**Just stopping?** Wait for jobs to finish and stop your seats first. Press Ctrl-C in the `fleetd` terminal or stop the user services if running. Even with services enabled, `fab init-local` can leave a separate Fab server running until your next login. Use `ps -ax -o pid,command` to find `fabd --state-root` with your `~/.fab/fabd` path and `serve`. Stop only that process with `kill PID`, replacing `PID` with its number.

**Uninstalling?** Back up anything you need first. Removing `~/.fleet`, `~/.fab` and `~/.local/share/fabd` erases chat, tasks and keys. Also remove the command line's cache folder: `~/.cache/fleet` on Linux (`$XDG_CACHE_HOME/fleet` if you set `XDG_CACHE_HOME`) or `~/Library/Caches/fleet` on macOS. Remove unwanted Git worktrees in `<project>-wt` with `git worktree remove` and remove the three `export` lines from your shell profile.
