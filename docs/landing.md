# Land a lane

`fleet land` takes the branch you are on, merges main into it, runs your project's test command through Fab, and pushes to main if the test passes. If the test fails, it refuses and main does not move. After the push it also moves your project's main checkout forward, when that stands on main without changes. The `shared-ff:` line says what it did.

It works with any git remote that your own `git push` can reach: a folder on disk, a git server over HTTP with a stored login, or SSH with a key.

## Set it up once

You need a working install with Fab on this machine: [docs/install.md](install.md), sections 1 to 6. This page is section 7. Each project needs its own access to Fab: if you ran `fab init-local` before `fleet projects add`, run it once more in this project.

**1. Start the server for your project.** Stop the running `fleetd`. From the main checkout of your project, which `fleet projects add` already knows, start it again with this option, and use it on every later start:

```sh
fleetd --registry-binding-home "$PWD"
```

If you installed Fleet with `--service`, one registered project needs no option: the server finds it when it starts. With several projects, add the option to the service; the [install guide](install.md#other-ways-to-install) has the lines. Until the server knows the checkout, `fleet land` refuses with `binding absent` and pushes nothing.

The server does the push, so start it where `git push` to your remote already works without a question.

**2. Name the test.** In another terminal, in the same checkout, with `make test` and `Makefile` replaced by your own test command and the files it depends on:

```sh
fab settings set land.gate_cmd "fab test --repo $(printf '%q' "$PWD") --ref \$LAND_HEAD -- make test" --project demo --because "our test command"
fab settings set land.gate_trusted_paths Makefile --project demo --because "our test command"
fab settings set land.gate_tools_sha "$(git rev-parse origin/main)" --project demo --because "our test command"
```

The first setting is the test command; Fleet replaces `$LAND_HEAD` with the commit it is testing. The second lists your test files, separated by spaces. The third is the commit of main that you last checked them at.

## Land

From a lane with committed work:

```sh
fleet land            # says what it would push, and stops
fleet land --apply    # tests it and pushes it
```

A lane that passes ends with `REPO GATE PASS` and `LANDED`. One that fails says `REFUSED` with the Fab job to read: `fab logs <job>`.

## Limits in 0.1

- One project for each running server.
- Your test command decides whose copy of the test files runs. The command above hands the lane's commit to Fab, so the lane's own copies run: read changes to test files in review. Fleet starts the command in a temporary folder that holds the lane's files, but the files of `land.gate_trusted_paths` as they were at the commit in `land.gate_tools_sha`. A command that tests that folder itself, such as a plain `make test`, runs your checked copies. Without `land.gate_tools_sha`, `fleet land --apply` refuses with `GATE POLICY UNREADABLE` and names the setting.
