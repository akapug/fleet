# Other ways to install

The one-line install on the front page downloads a release that is already built. It needs git, curl, tar, gzip, sha256sum and the OpenSSH client (`ssh-keygen`), and no compiler; it names what is missing before it writes anything. The programs in it are static, so they run on any Linux distribution on x86-64.

- **Check it first.** `install` is a short shell script: download it, read it, then run `sh install`. It holds the SHA-256 of the release it was published with and refuses any other file. That proves both files came from the same release page, not who made them.
- **Without a network, or from a private page.** Put `install` and `fleet-linux-x86_64.tar.gz` in one folder and run `sh install` there.
- **Start it with the machine.** Run `sh install --service` to write two systemd user units as well.
- **Upgrade, or go back.** Run `fleet-upgrade` for the newest release or `fleet-upgrade TAG` for another one, then restart `fleetd` and `fabd`. It checks the new release's signature with the keys your installed release came with, before anything from the new one runs. A signature says who made a release, not that it is good. If your release names no key yet, `fleet-upgrade` says that the new one is not signed. The first install has nothing to check with. Every release you installed stays in `~/.fleet/_global/artifacts/fleet/runtime/releases`, so going back is the same command with the tag and the release on disk is reused. Going back to a release that came before `fleet-upgrade` leaves no `fleet-upgrade` in it: run the later release's `install` once to return.
- **Pack your own.** `sh scripts/package-release TAG OUT` builds the same three files from this repository. It needs musl (`musl-gcc`), Rust's `x86_64-unknown-linux-musl` target and Python 3.11 or newer for the packaging check. Installing a prebuilt release needs none of these. The packer builds `THIRD-PARTY-LICENSES` from [reviewed inputs](../scripts/release-licenses/crates) and checks the locked sources and bundle digest, even for a staged build. After a dependency change, run `python3 -I scripts/release-notices.py --crates > notices.new` and review the differences before replacing `scripts/release-licenses/crates`. Check the separate upstream texts in that directory, then run `python3 -I scripts/release-notices.py > notices.new && sha256sum < notices.new > scripts/release-licenses/bundle.sha256`. Commit the updated inputs and digest, not `notices.new`. Without a local vendor directory, Cargo may download the locked sources.

To build from source instead, `sh scripts/install` does sections 1 to 3 below for you, and `fab init-local` does section 6. Read on when you want to see each step, change it, or find out where it stopped.

## What you need

- Linux on x86-64.
- git, a C compiler, OpenSSH and curl.
- A current stable Rust toolchain (tested with 1.100) and Go 1.23 or later (tested with 1.27).
- tmux, herdr or Orca, to hold the agents' terminals.
- About 1 GB of disk for the first build.

## 1. Build the programs

From the root of this repository:

```sh
( cd rust && cargo build --locked -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd )
```

The first build downloads Rust packages from crates.io. It takes two to four minutes on a large machine and longer on a laptop. The Go command line needs no downloads.

**If the first build seems stuck:** on a cold cache it takes several minutes and can stay quiet. Press Ctrl-C, check that you can reach crates.io and that your C/C++ compiler works, and build again with `cargo build --verbose`.

## 2. Put them in place

```sh
SHA=$(git rev-parse HEAD)
RUNTIME="$HOME/.fleet/_global/artifacts/fleet/runtime"
mkdir -p "$RUNTIME/releases"
sh scripts/stage-fleetd --client "$PWD/rust/target/debug/fleetd" "$RUNTIME/releases/$SHA" "$PWD/rust/target/debug/fabd"
ln -sfn "releases/$SHA" "$RUNTIME/live"
```

`stage-fleetd` builds the command line and copies it, the server, Fab, the hook rules and the guides into one folder. That folder must sit in `releases` and be named after the full commit. Elsewhere, the server runs but hook rules stay off and agents cannot be given keys.

It prints two lines saying that this release ships no lander script and no gate minter. Both are expected; `fleet land` does not need them.

To upgrade, pull, build and run this step again, then restart the server. To go back, point `live` at the earlier folder and restart.

## 3. Set up your shell

Add these lines to your shell profile and open a new terminal. Start the server from that terminal so it can find the active release when it gives an agent its key.

```sh
export FLEET_ARTIFACT_ROOT="$HOME/.fleet/_global/artifacts/fleet/runtime"
export PATH="$FLEET_ARTIFACT_ROOT/live/entry-points:$FLEET_ARTIFACT_ROOT/live/bin:$PATH"
export FLEETD_KEY_FILE="$HOME/.fleet/_global/fleetd-front/admin-key.json"
```

## 4. Start the server

Leave it running in its own terminal:

```sh
fleetd
```

The first start creates the administrator key. The console is at the address `fleetd` prints, `http://fleet-<your computer's name>.localhost:7433`, or at <http://127.0.0.1:7433>. If another program uses that port, the server still runs without the console and says so; set `console.port` to another number and restart.

The server sets up the socket for agent hooks on first start. In another terminal, say where agents should open their windows: `tmux` as below, or `herdr`. If you use Orca, skip to step 5.

```sh
fleet settings set seats.pane_host tmux --because "I use tmux"
```

## 5. Add an agent

Run this inside a git repository that has a remote and at least one commit:

```sh
fleet projects add "$PWD" --name demo --apply
fleet seat add demo-claude --harness claude-native --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-claude" --room demo
fleet seat spawn demo-claude --first-turn 'Run "fleet seat boot-brief", then tell the demo room what this project does.'
```

- A seat is named `<project>-<family>`. A second Claude agent in the same project is `demo-claude-2`.
- `--config-home` gives the agent its own Claude Code settings folder. Your own `~/.claude` folder is not touched. The first start stops at Claude Code's first pages: run `tmux attach -t seat-demo-claude`, choose a theme, sign in, trust the folder, and leave with Ctrl-b, then d. The first task starts after that.
- `fleet seat add` prints what it set up. The power compaction line means the agent will keep your own words when its conversation is compacted.
- `fleet seat add` also gives the seat its own key and says `ENROLLED`. If it says the key is owed instead, run the command it names before the first `spawn`.

### Another agent program

Steps 1, 3 and 4 above stay the same. Only the `fleet seat add` line changes. Install the program and sign in first, as the user who runs Fleet.

| Program | Sign in once | Model names |
|---|---|---|
| Antigravity | `agy login`. Then run `agy` once in the project and answer yes when it asks whether you trust the folder. | `agy models` |
| Devin | `devin auth login` | the names Devin shows |
| Grok | `grok login` | `grok models` |
| Claude Code with a proxy | Sign the proxy in to its provider, as its own guide says. | the names your proxy serves |

```sh
# Antigravity
fleet seat add demo-neon --harness vendor-cli --cli agy --model gemini-4-neon-high --project demo --cwd "$PWD" --room demo

# Devin
fleet seat add demo-devin --harness vendor-cli --cli devin --model swe-2-flash --project demo --cwd "$PWD" --room demo

# Grok
fleet seat add demo-grok --harness vendor-cli --cli grok --model grok-4.7 --project demo --cwd "$PWD" --room demo

# Claude Code with a proxy that you already run
fleet seat add demo-kimi --harness claude-proxy --family kimi --model kimi-k3 --proxy-dir "$HOME/my-proxy" --project demo --cwd "$PWD" --config-home "$HOME/.fleet/homes/demo-kimi" --room demo
```

- Then run the `fleet seat spawn` line above, with the new name.
- The name follows the model's family: a Gemini Neon model is `demo-neon`. If a name does not fit, Fleet refuses it and prints the one to use.
- `--proxy-dir` is your proxy's own folder. Fleet reads two files in it: `config.yaml`, for its `port:` line, and `token`, which holds only the key your proxy accepts from a client (`chmod 600` it). Start the proxy before you spawn the agent.
- `--family` says who makes the model. Without it Fleet can't follow the agent's connection.
- Fleet shows the agent's limits only if the proxy reports them. With a plain API key they read `UNKNOWN`.
- [Which agent runs best where](which-agent-runs-best-where.md) lists, for each model family we ran, the program that worked best for it and its recipe line.

## 6. Set up Fab on this machine

`fab init-local` does this whole section in one command and keeps the data in `~/.fab/fabd`. To do it by hand, give Fab a data folder of its own and leave the Fab server running:

```sh
fabd --state-root "$HOME/.local/share/fabd" init --if-absent
fabd --state-root "$HOME/.local/share/fabd" serve
```

In another terminal, inside the same repository, create a project, give yourself access to it, and run a job:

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

`fleet land` tests a lane and pushes it to main. It needs one more server option and three settings: see [docs/landing.md](landing.md).

## Check a release yourself

You don't have to trust the published files: the same commit packs to the same bytes. The release names the compilers it was built with in `BUILT-WITH`; a container with the same ones is enough. From a clone of this repository, with the release's tag checked out:

```sh
docker run --rm -v "$PWD":/src:ro ubuntu:26.04 bash -ec '
  apt-get update && apt-get install -y git curl ca-certificates gcc g++ make musl-tools openssh-client python3
  curl -fsSL https://go.dev/dl/go1.27.1.linux-amd64.tar.gz | tar -C /usr/local -xz
  curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.100.0 -t x86_64-unknown-linux-musl
  export PATH=/usr/local/go/bin:$HOME/.cargo/bin:$PATH
  git config --global --add safe.directory "*"
  git clone -q /src /root/fleet && cd /root/fleet
  sh scripts/package-release "$(git describe --tags --exact-match)" /root/page >/dev/null
  cat /root/page/SHA256SUMS'
```

The two lines it ends with must match the release's `SHA256SUMS`. It takes about five minutes on 12 cores. If they differ, compare `BUILT-WITH` first: another build of the C compiler or linker gives other bytes.

## Remove it

Stop `fleetd` and `fabd`, then delete `~/.fleet`, `~/.fab` and `~/.local/share/fabd`. These hold all of Fleet's data, including chat, tasks and keys. Lanes are git worktrees beside your project, in `<project>-wt`; remove those with `git worktree remove`.
