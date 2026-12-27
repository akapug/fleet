# Agent guide

You are an agent working in the Fleet repository and you may not know anything about it yet. This page is the short map: what the parts are, how to build and test them, and how to fix a small bug.

## What this is

Fleet has two programs and a command line:

- **fleetd**, the server, and **fabd**, the Fab job runner, are written in Rust under `rust/crates`. The console is a crate there too.
- The **`fleet`** and **`fab`** commands are one Go program, `fleetc`, in `go/client`.
- **Hook rules** are TypeScript files in `rules/`. Cultures, skills and the Claude Code plugin are under `culture/`, `contrib/` and `plugins/`.

`docs/install.md` installs a release, and `docs/build-from-source.md` builds one. `CONTRIBUTING.md` explains where a change goes and how to build and test it.

## First steps

1. Read `CONTRIBUTING.md` for the build and test commands. A checkout needs Rust (stable, tested with 1.100), Go 1.23 or later, a C compiler and git.
2. Read `docs/fleet/NEW_AGENT_GUIDE.md` if you will run inside an installed Fleet: it explains seats, lanes, tasks and `fleet seat boot-brief`.
3. `fleet --help` and `fab --help` list the commands by topic once you have installed Fleet. `sh scripts/install` builds and installs one from a source checkout and prints three lines to add to your shell profile.

## Fix a small bug

1. Search the message or word the bug names: `git grep -n '<the word>'`. Messages for the Go command line are in `go/client`; messages for the server are in `rust/crates`.
2. Make a branch and change the smallest thing that fixes it. Show the failure before your change and the pass after (`fab test --patch FILE` runs a test that stays out of the tree, or use the test command CONTRIBUTING.md gives); commit a new test only for money, logins, secrets, lost data, refusals, reverts, releases, or a fault that reached people.
3. Run the test and the build. For a change in `rust/crates`, from the repository root:

```sh
( cd rust && cargo build --locked --features fleetd-infra/text-compiled-in -p fleetd-front --bin fleetd -p fleetd-fab --bin fabd )
( cd rust && cargo test --locked -p fleetd-infra --lib )
```

4. Commit and send a pull request that names the bug, the fix and the test output. `CONTRIBUTING.md` lists what a pull request should say.

In an installed Fleet the same loop runs through Fleet's own commands:

```sh
fleet seat boot-brief
fab task add "Fix rounding" --act "fix round() and test it" --due 2d
fab task list
fab work claim fix-rounding --task task/1
fab test -- <your test command>
fleet chat meld invite <reviewer> 'review the fix' --tip <full commit id>
fleet chat meld agree <room> <full commit id> --author --bar 'tests stay green' --falsifiers 'unit tests' --findings none
fleet land enter
```

`docs/fleet/NEW_AGENT_GUIDE.md` explains each step: a seat, a lane, a meld and a land. Outside an installed Fleet, `git checkout -b`, `cargo test` and a pull request do the same.

## Rules here

- Do not commit keys, tokens or anything from `~/.fleet` or `~/.fab`; those folders are local data of one machine.
- Keep a change to one problem. If a test was already failing before your change, say so in the pull request.
- A limit anybody might change is a setting with a default, never a literal in the code.
- A reading that fails says so; it is never shown as zero.
- A command that refuses names the reason and the way out.
