# Contributing

Thanks for helping. Keep a change small and about one problem, and show the command and output (or Fab job numbers) that prove the change works.

## Before you start

You need Linux (x86-64 or ARM64) or macOS (Apple silicon or Intel), Git 2.41 or newer, Python 3, the OpenSSH client (`ssh-keygen`), a C compiler, a stable Rust toolchain (tested with 1.100) and Go 1.23 or later (tested with 1.27). Not tried on Linux ARM64 or an Intel Mac. The [README](README.md#quickstart) and [docs/install.md](docs/install.md) cover using a built release; this page is for building from a checkout.

## Build and install from a checkout

From the root of the repository:

```sh
sh scripts/install
```

The script names any missing tool before it writes anything, builds the server and Fab, builds the command line and stages it with the rules and guides under `~/.fleet/_global/artifacts/fleet/runtime`. It then links `live` to that release and prints three lines for your shell profile. After a change, commit it, run the script again and restart `fleetd`. Without a new commit it builds nothing new.

To build only the server, Fab and the landing engine by hand:

```sh
( cd rust && cargo build --locked --features fleetd-infra/text-compiled-in -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd -p fleetd-gates --bin fleet-land )
```

[docs/build-from-source.md](docs/build-from-source.md) shows how to stage and link these programs yourself. It also says how the running server keeps the clone you installed from on `main`, and how to stop that. Use a second clone for your own branches, or turn it off.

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

## Where things are

| Path | What is there |
|---|---|
| `rust/crates/fleetd-front` | the server: socket, identity checks, routing |
| `rust/crates/fleetd-seats` | agents: start, stop, resume, fold, keys |
| `rust/crates/fleetd-chat` | rooms, direct messages, melds |
| `rust/crates/fleetd-tasks` | tasks, lanes, questions for a person |
| `rust/crates/fleetd-hooks` | runs the hook rules |
| `rust/crates/fleetd-store` | saved facts and settings |
| `rust/crates/fleetd-planner` | accounts, quota, capacity |
| `rust/crates/fleetd-gates` | testing and landing a lane |
| `rust/crates/fleetd-land` | landing many changes at once, with their tests behind them |
| `rust/crates/fleetd-fab` | Fab: queue, machines, jobs, logs |
| `rust/crates/fleetd-console` | the web console |
| `rust/crates/fleetd-release` | installing and updating releases |
| `rust/crates/fleetd-bones` | timers and background checks |
| `rust/crates/fleetd-housekeeping` | health checks and disk cleanup |
| `rust/crates/fleetd-actuators` | phone messages, secrets, automatic fixes |
| `rust/crates/fleetd-infra` | shared low-level code |
| `go/client` | the Go command line, built as `fleetc` |
| `rules/` | hook rules (TypeScript), listed in `rules/files.txt` |
| `culture/`, `contrib/cultures/` | rule sets and team styles. `plain`, seven short engineering rules, is the default |
| `docs/` | guides for people who use Fleet |
| `go/kept-client/routes.json` | the route table for routed `fleet` and `fab` commands (a few commands, such as `fab init-local`, are handled directly in Go in `go/client/cmd/fleet/route.go`). `scripts/routes-client` makes the small copy an installed client reads |
| `ledger/` | the JSONL tables the server embeds at build time: routes, jobs and verbs, settings and verbs, one per duty |
| `checks/` | the push scan the Git hooks run (`checks --pushed`) and its policy in `settings.json`; the rest of the internal checks stay out of this copy |
| `blackbox/` | one expected-answer fixture the chat boundary lib tests read at build time; the other recordings stay out of this copy |
| `scripts/` | the install, release-packing and staging scripts the guides run: `install`, `package-release`, `stage-fleetd` |

## Test a change

Run the tests of the crate you changed. From the repository root:

```sh
( cd rust && cargo test --locked -p fleetd-infra --lib )
```

The full development test suites are kept with the private sources; this copy ships one end-to-end Fab smoke test. It starts a real `fabd` and runs a live job:

```sh
( cd rust && cargo test --locked -p fleetd-fab --test suite -- fab_contract::fabd_binary_lifecycle_settings_and_live_job_execution --exact )
```

Add `--nocapture` to see its output. The test builds Fab first, which takes a few minutes the first time.

The same checks through an installed Fleet: after `sh scripts/install` and starting `fleetd`, set up Fab once with `fab init-local`, then run a command in an isolated copy of your working tree (including uncommitted changes; pass `--no-snapshot` or `--ref HEAD` to test committed files only) with `fab test -- <your test command>`. `fab test -- sh -c 'echo hello from fab'` prints `hello from fab` when Fab works. To see a job's log, read its id from `fab job list` and print it with `fab logs <job id>`.

## Retire a setting

A setting is retired by moving its line from `keys` to `retired` in
`rust/crates/fleetd-store/src/settings/shipped_fleet.json` (or `shipped_fab.json`) and taking out its reader.

Before you retire a key, `git grep` it in the public notes and docs too:

```sh
git grep -n "some.setting.key" -- README.md AGENTS.md CONTRIBUTING.md docs culture contrib
```

A key a public page names as coming or staying is not retired without a new public note saying so. A promise on a
release page is a promise to whoever installed that version, and a setting that disappears without a word reads as one
that never worked. When the key is back, its shipped default is the value the inlined constant already carried, so
nobody who sets nothing changes.

## Change the command line

The `fleet` and `fab` commands live in `go/client`. Edit them there, then build the command line with:

```sh
( out="$PWD/out" && cd go/client && go build -o "$out/fleetc" ./cmd/fleet )
```

To build both programs, `out/fleet` and `out/fabc`:

```sh
( out="$PWD/out" && mkdir -p "$out" && cd go/client && go build -o "$out/" ./cmd/fleet ./cmd/fabc )
```

Then run your change and note the result in the pull request. `go/README.md` describes the command line folders and the protocol between the command line and the servers.

## Send a change

- Open a pull request against the default branch, one problem per pull request.
- Say what was wrong, what you changed and how you tested it. Paste the command you ran and its result.
- Show the failure before your change and the pass after (with `fab test --patch FILE` inside Fleet, or the command and output outside it). Commit a new test only for money, logins, secrets, lost data, refusals, reverts, releases, or a fault that reached people.
- Do not commit keys, tokens, personal data or anything under `~/.fleet` or `~/.fab`; those folders belong to one machine.
- Keep the public guides (`README.md`, `AGENTS.md`, `CONTRIBUTING.md` and the pages in `docs/`) true: if you rename a command or a script, update the page that names it.

For a bug report, open an issue with the command you ran, what you expected and what happened.
