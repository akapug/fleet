# Land a lane

To *land* a change is to put it on `main`. A *lane* is its own folder and branch. In a lane with committed work, `fleet land enter` merges it with the newest `main`, runs your test command on the result and pushes if it passes. If not, `main` does not move. Any git remote your `git push` reaches will do.

## Set it up once

You need a working install with Fab on this machine: [docs/install.md](install.md), sections 1 to 6. This page is section 7. If you ran `fab init-local` before `fleet projects add`, run it again in this project.

**1. Only with several projects.** `fleet land` then needs `fleetd --registry-binding-home "$PWD"`, started from that project's checkout; for `--service` see the [install guide](install.md#other-ways-to-install). Until the server knows the checkout, `fleet land` and `fleet land --apply` are refused with `binding absent`. `fleet land enter` needs none of this: it works in every project whose team names you. An agent you added in one project is not yet on another's team: `fleet team NAME` shows that team and its version, and with version 1 this puts it there: `fleet team set NAME --expect 1 --add demo-claude:builder:claude --reason "works here too" --apply`. The server does the push, so start it where `git push` already works without a question.

**2. Name the test.** `fleet projects add PATH` has done most of this. It looked for your test command and a quicker check that finds a broken build, ran both once on your main in a clean copy, and asked you what it could not know. It never takes a command that is red on your main without a word. Without a test command, `fleet land enter` merges, runs the quick check, and says `no tests ran`. Run the same command again to change an answer, or name one: `fleet projects add PATH --name demo --test 'make test' --apply`. In a script or for an agent, run it without `--apply`: it writes nothing and prints what it found and the whole command that takes it. That preview too runs the test and the quick check, and if your remote is on a public host it asks that host once, without a login, whether the repository is public. `fleet projects forget demo --apply` takes back what it wrote.

The same by hand, in the same checkout, with `make test` and `Makefile` replaced by your own test command and the files it depends on:

```sh
fab settings set land.gate_cmd "fab test --repo $(printf '%q' "$PWD") --ref \$LAND_HEAD -- make test" --project demo --because "our test command"
fab settings set land.gate_trusted_paths Makefile --project demo --because "our test command"
fab settings set land.gate_tools_sha "$(git rev-parse origin/main)" --project demo --because "our test command"
```

The first setting is the test command; Fleet replaces `$LAND_HEAD` with the commit it is testing. The second lists your test files, separated by spaces. The third is the commit of main that you last checked them at.

## Land

```sh
fleet land enter
```

The push goes through your repository's `pre-push` hook. If `main` moved meanwhile, Fleet merges and tests again. The answer names the commit on `main` and the command that takes it out again, `fleet land undo LANE WHY`. A refusal says `not landed`, why, and what to do next. If it says `no answer yet`, run it again.

What `fleet projects add` set is enough; the last two settings above are advised, as a pair. Without `land.gate_trusted_paths` the lane's own copies of the test files run.

While the project's agents are all of one model family, nothing waits for a reader. With two or more, a change to the files in `land.gate_trusted_paths`, to Git hooks kept in the repository, under `migrations/` or to a file you named to `fleet projects add` waits until another family says `fleet land read SHA`.

A reader of another model family can hold one commit with `fleet land read SHA --no WHY`: `fleet land enter` then refuses it, also after a merge of main, until there is a newer commit, a later yes (`fleet land read SHA WORDS`), or, for a change that nothing makes read first, `fleet land enter --because REASON` from an author who has had that refusal.

## Limits in 0.1

- `fleet land --apply` lands one project for each running server; `fleet land enter` lands any project whose team names you.
- The release you install runs your tests before `main`, never afterwards.
- Your test command decides whose copy of the test files runs. The command above hands the lane's commit to Fab, so the lane's own copies run: read changes to test files in review. Fleet starts the command in a temporary folder that holds the lane's files, but the files of `land.gate_trusted_paths` as they were at the commit in `land.gate_tools_sha`. A command that tests that folder itself, such as a plain `make test`, runs your checked copies.
- A second command, `fleet land --apply`, also tests and pushes. Without `land.gate_tools_sha`, `fleet land --apply` refuses with `GATE POLICY UNREADABLE` and names the setting.
