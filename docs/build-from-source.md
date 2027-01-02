# Build Fleet from source

For Linux on ARM64, for an Intel Mac, or because you want to. The [install guide](install.md) has the ready-made release.

You need:

- Linux (x86-64 or ARM64), or macOS (Apple silicon or Intel).
- Git 2.41 or newer, a C compiler, OpenSSH, curl and Python 3.
- Current stable Rust and Go 1.23 or later. The [release build](../scripts/release-built-with) uses Rust 1.100.0 and Go 1.27.1.
- A few GB of free disk for the first build.

## Build the programs

In terminal 1, start in a folder where `fleet` does not yet exist. Stop if any command fails.

```sh
git clone https://github.com/akapug/fleet.git && cd fleet
```

**Recommended:** run `sh scripts/install` here. It builds and stages Fleet and prints three `export` lines. Paste them into the two terminals you will use, then [start the server](../README.md#quickstart).

**Fleet looks after this clone.** A server built from source fetches the clone's remote every 5 minutes and moves its `main` forward. If the clone has no changes and its branch is already on the remote, Fleet also switches the clone back to `main`. Work you haven't committed or pushed stays as it is. To stop this: `fleet settings set shared_ff.interval_s 0 --because "I update it myself"`.

**By hand instead:** from the same checkout, run:

```sh
( cd rust && cargo build --locked --features fleetd-infra/text-compiled-in -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd -p fleetd-gates --bin fleet-land )
```

The first build downloads Rust packages from crates.io. It takes several minutes. The Go command line needs no downloads.

**If the first build seems stuck:** on a cold cache it takes several minutes and can stay quiet. Press Ctrl-C, check that you can reach crates.io and that your C/C++ compiler works, and repeat the command above with `--verbose` after `cargo build`.

## Run the tests

They need more programs than the build: `cc`, `curl`, `git`, `go`, `jq`, `node` (Node.js), `python3` and `ssh-keygen`. On Ubuntu:

```sh
sudo apt-get install -y build-essential curl git golang-go jq nodejs python3 openssh-client
```

Without Node.js many tests fail, and none of them for the code. The tests that pack for a Mac or for ARM64 also need `zig`.

## Put them in place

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

A message that `bin/fab-gate-mint` is missing is expected here and harmless: that program only says that the old `fab gate` command is gone. You can still test and push your changes with `fleet land enter`.

To upgrade, pull, build and run this step again, then restart the server. To go back, point `live` at the earlier folder and restart.

Then paste these lines into both terminals, and [start the server](../README.md#quickstart):

```sh
export FLEET_ARTIFACT_ROOT="$HOME/.fleet/_global/artifacts/fleet/runtime"
export PATH="$FLEET_ARTIFACT_ROOT/live/entry-points:$FLEET_ARTIFACT_ROOT/live/bin:$PATH"
export FLEETD_KEY_FILE="${FLEETD_KEY_FILE:-$HOME/.fleet/_global/fleetd-front/admin-key.json}"
```

## Pack your own release

`sh scripts/package-release TAG OUT` builds the Linux x86-64 release from this repository: `fleet-linux-x86_64.tar.gz`, `install` and `SHA256SUMS`. It runs on Linux and needs musl (`musl-gcc`), Rust's `x86_64-unknown-linux-musl` target and Python 3.11 or newer for the packaging check; the [container below](#check-a-release-yourself) has all it needs. For a `TAG` of ours it stops unless your compilers are those in `scripts/release-built-with`; with `FLEET_RELEASE_URL` set to a page of your own it takes yours.

You can pack more platforms than the release page offers:

- `--target aarch64-unknown-linux-musl` builds the Linux ARM64 release with `aarch64-linux-musl-gcc` or `zig`. It writes `fleet-linux-aarch64.tar.gz`, `install` and `SHA256SUMS`.
- `--target aarch64-apple-darwin` and `--target x86_64-apple-darwin` build a Mac archive with `zig cc`: `fleet-darwin-arm64.tar.gz` for Apple silicon or `fleet-darwin-x86_64.tar.gz` for Intel. Each build writes `SHA256SUMS` but no `install`.

To make one installer for several platforms, put the archives beside the Linux build's `install` and run `sh scripts/package-release --stamp-install DIR` on that folder. Signing `SHA256SUMS` for a single Linux build, as the script's header shows, adds a fourth file, `SHA256SUMS.sig`. Installing a prebuilt release needs none of these steps.

The packer builds `THIRD-PARTY-LICENSES` from [reviewed inputs](../scripts/release-licenses/crates) and checks the locked sources and bundle digest, even for a staged build. After a dependency change, run `python3 -I scripts/release-notices.py --crates > notices.new` and review the differences before replacing `scripts/release-licenses/crates`. Check the separate upstream texts in that directory, then run `python3 -I scripts/release-notices.py > notices.new && sha256sum < notices.new > scripts/release-licenses/bundle.sha256`. Commit the updated inputs and digest, not `notices.new`. Without a local vendor directory, Cargo may download the locked sources.

## Check a release yourself

You don't have to trust the published files: the same commit, packed with the same compilers, gives the same bytes. The release names those compilers in `BUILT-WITH`; a container with the same ones is enough. For Linux x86-64, on an x86-64 computer, check out the release tag in a clean clone. If `git describe --tags --exact-match` fails, fetch the tags with `git fetch --tags` and check out the published tag before continuing:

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
