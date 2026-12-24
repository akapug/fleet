# Contributing

Thanks for helping. Keep a change small and about one problem, and include a test or the command and output that shows the change works.

## Before you start

You need Linux (x86-64 or ARM64) or macOS (Apple silicon or Intel), git, a C compiler, a stable Rust toolchain (tested with 1.100) and Go 1.23 or later (tested with 1.27). The README's quickstart and `docs/install.md` cover using a built release; this page is for building from a checkout.

## Build and install from a checkout

From the root of the repository:

```sh
sh scripts/install
```

The script names any missing tool before it writes anything, builds the server and Fab, builds the command line and stages it with the rules and guides under `~/.fleet/_global/artifacts/fleet/runtime`. It then links `live` to that release and prints three lines for your shell profile. Run it again after a change to upgrade the staged release, then restart `fleetd`.

To build only the server and Fab by hand:

```sh
( cd rust && cargo build --locked --features fleetd-infra/text-compiled-in -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd )
```

`docs/install.md` shows how to stage and link those two programs yourself. It also says how the running server keeps the clone you installed from on `main`, and how to stop that. Use a second clone for your own branches, or turn it off.

## Where things are

| Path | What is there |
|---|---|
| `rust/crates/fleetd-front` | the server: socket, identity checks, routing |
| `rust/crates/fleetd-fab` | Fab: queue, machines, jobs, logs |
| `rust/crates/fleetd-console` | the web console |
| `rust/crates/fleetd-seats` | agents: start, stop, resume, fold, keys |
| `rust/crates/fleetd-chat`, `fleetd-tasks`, `fleetd-planner` | rooms and melds; tasks and lanes; accounts and quota |
| `rust/crates/fleetd-hooks`, `fleetd-store`, `fleetd-bones` | hook rules; saved facts and settings; timers and background checks |
| `rust/crates/fleetd-gates`, `fleetd-land`, `fleetd-judge`, `fleetd-release`, `fleetd-housekeeping`, `fleetd-actuators`, `fleetd-infra` | testing and landing; releases; health and cleanup; phone, secrets and fixes; shared code |
| `go/client` | the Go command line, built as `fleetc` |
| `rules/` | hook rules (TypeScript), listed in `rules/files.txt` |
| `culture/`, `contrib/cultures/` | rule sets and team styles |
| `docs/` | guides for people who use Fleet |
| `go/kept-client/routes.json`, `go/kept-client/routes-client.json` | the route table: one entry per `fleet` and `fab` command, and the client's projection of it |
| `ledger/` | the JSONL tables the server embeds at build time: routes, jobs and verbs, settings and verbs, one per duty |
| `checks/` | the budgets and settings the server's build-time wiring check reads; the rest of the internal checks stay out of this copy |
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

Add `--nocapture` to see its output. The test builds Fab first; it takes about a minute on a laptop.

The same checks through an installed Fleet: after `sh scripts/install` and starting `fleetd`, set up Fab once with `fab init-local`, then run a command in a clean copy of your commit with `fab test -- <your test command>`. `fab test -- sh -c 'echo hello from fab'` prints `hello from fab` when Fab works. To see a job's log, read its id from `fab job list` and print it with `fab logs <job id>`.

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
- Add a test that fails without your change when that is practical. If you cannot write one, name the command and the output that show the fix.
- Do not commit keys, tokens, personal data or anything under `~/.fleet` or `~/.fab`; those folders belong to one machine.
- Keep the public guides (`README.md`, `AGENTS.md`, `CONTRIBUTING.md`, `docs/install.md`, `docs/landing.md`, `docs/fleet/NEW_AGENT_GUIDE.md`) true: if you rename a command or a script, update the page that names it.

For a bug report, open an issue with the command you ran, what you expected and what happened.
