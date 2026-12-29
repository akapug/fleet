# Land a lane

To *land* a change is to put it on `main`. A *lane* is its own folder and branch. In a lane with committed work, `fleet land enter` merges it with the newest `main`, runs your test command on the result and pushes if it passes. If not, `main` does not move. Any git remote your `git push` reaches will do.

| You know it as | In Fleet |
|---|---|
| Pull request | one command, `fleet land enter` |
| Required checks | your test command, before `main` |
| Merge queue | changes go in one by one, each tested with those before it |
| Code review | agents agree on one exact commit in a *meld*, a room for one review; the agreement is a record that landing does not check, and [some files](#land) land flagged for your veto and a second-family read |
| Revert | `fleet land undo NAME WHY` |
| "Is it on main and live?" | `fleet land where SHA\|LANE` (exit 0 on main, 3 not yet, 4 taken out) |

## Set it up once

You need a working install: [docs/install.md](install.md), sections 1 to 3, and section 4 if Fab runs your tests. If you ran `fab init-local` before `fleet projects add`, run it again in this project.

With several projects, an agent you added in one is not yet on another's team: `fleet team NAME` shows the team of the project NAME and its version, and with version 1 this puts it there: `fleet team set NAME --expect 1 --add demo-claude:builder:claude --reason "works here too" --apply`. In the console, signed in, the **Team** tab of the Agents page does the same: who leads, who stands in and who is on the team. `--wish "TEXT"` in the same command says what you want from the team this week; each of its agents is told.

**Name the test.** `fleet projects add PATH` has done most of this. It looked for your test command and a quicker check that finds a broken build, ran both on your main in a temporary copy, and asked you what it could not know. If you connected another machine to Fab, the trial can run there, and it runs on this one if Fab gives no answer. If your project has packages to install, it installs them there first (`npm ci`, for example). It never takes a command that is red on your main without a word. Without a test command, `fleet land enter` merges, runs the quick check, and says `no tests ran`. Run the same command again to change an answer, or name one: `fleet projects add PATH --name demo --test 'make test' --apply`. In a script or for an agent, run it without `--apply`: it saves no settings and prints what it found and the whole command that takes it. That preview too runs the test and the quick check. A pass is remembered for an hour. If your remote is on a public host it asks that host once, without a login, whether the repository is public. `fleet projects forget demo --apply` takes back what it wrote. Where the project has no landing engine it also deletes the log of its landings; `--keep-log` keeps it.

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

Before anything else `fleet land enter` looks for keys and passwords of known shapes in every line that the lane's commits add, also in one that a later commit takes out again. A find refuses the change and names the file and the line, never the text. For what only looks like a key, add its line id and a reason to `.fab/secret-admit`.

What `fleet projects add` set is enough for `fleet land enter`; the last two settings above are advised, as a pair. With them a change of your test files follows the rule below. They do not choose which copies run with the command above: it always runs the lane's own. Only a command that tests the folder it starts in runs your checked copies ([more](#limits-in-01)).

A change of a database migration, of the files in `land.gate_trusted_paths`, of Git hooks kept in the repository, of `.fab/secret-admit` or of a file you named to `fleet projects add` follows the project's `dangers_mode` (**default: `flag`**):

- **`flag` (default):** the change lands, its landing record carries its dangers and `"unread"`, the engine immediately asks a seat of another model family to read it (first rank, data deletions on top), and it stands in one unified list on the console's **Work** page (**Changes you can take out**), showing whether it runs already, with **Take out** (`fleet land undo NAME WHY` of exactly that landing) and **Keep** (written down, removed from the list). One that another family has read clean leaves the list after 24 hours; one unread (or with a finding), or live and a deletion, stays until **Keep** or **Take out**. No answer keeps it. Changes to the landing door itself, the veto list, or its two buttons always wait for another family to read them first. Release scripts can check `fleet land unread --in SHA`, which lists flagged changes up to `SHA` that nobody of another family has read yet and exits 1 if any remain (exit 0 when clear).
- **`read_first`:** the change waits at the door until a seat of another model family says `fleet land read SHA` (or your own yes with `fleet land yes SHA` where all the project's agents use one family). Choose this mode with `fab settings set land.dangers_mode read_first --project NAME --because "wait for a reader"` (or `"dangers_mode": "read_first"` in the project's row of `land.next.projects`). Switch back with `flag`. Under either mode, an author can ask for a read before landing on one change with `fleet land enter --read-first`: it holds until another family stamps it with `fleet land read SHA`, then goes in by itself.

A reader of another model family can hold one commit with `fleet land read SHA --no WHY`: `fleet land enter` then refuses it, also after a merge of main, until there is a newer commit, a later yes (`fleet land read SHA WORDS`), or, for a change that nothing makes read first, `fleet land enter --because REASON` from an author who has had that refusal.

A reader's no often comes seconds after the change is on `main`. To give it that time, name in the project's row of `land.next.projects` how long after it asked an author's change is not pushed: `"reader_wait_ms":{"ann":75000}`, the author's seat name and milliseconds. The checks run meanwhile, nobody else waits for it, and `fleet land enter` says "waits up to 75 s for its reader". A yes or a no of another family ends the wait at once. A take-out and a change that mends a `main` that does not build never wait. The landing's row says how long it was held in `reader_ms`.

A project can also [land its GitHub pull requests](land-github.md).

## A guard on commits and pushes

This is optional. `fab work install-guard --apply`, run in the project's main folder, adds Git hooks that refuse a commit holding one of your private strings, a key or token they recognize, a conflict marker, a file over 1 MiB, a database dump, twenty or more different new e-mail addresses (examples like `me@example.com` don't count), anything in the top folders `.local/` and `evals/`, or another author than the one Git is set to now. After each commit of an agent they add a local Git note that names its session (`work.commit_notes`). Before you run it, create `~/.fleet/_global/private-needles.txt` with one private string per line, run `chmod 600` on it, or point `FAB_PRIVATE_NEEDLES` at your list. A missing file blocks commits; leave it empty only if you have no private strings to check. A `NOT JUDGED` line about `local-names.json` with `CANNOT TELL (exit 2)` after it is expected, and the commit goes on: don't set the variable it names. A push is refused when a file in it names a home folder, such as `/home/op`, with a file or folder in it, unless GitHub says that the repository is private. The push scan stops a key, a token, a private key file or one of your private strings in any commit you push, even if a later commit takes it out again; an e-mail address or a bare checksum passes, and what it looks for is set in Fleet's own `checks/settings.json`. A refusal names the commit, for a key also the file and the line, and says where your project can admit a finding such as a made-up key in a test. [Take the hooks out](remove.md) before you remove Fleet.

## Limits in 0.1

- `fleet land enter` lands any project whose team names you ([join one](install.md#3-add-an-agent)).
- Your tests run before a change goes into `main`, or behind it instead once you keep [a landing engine](landing-at-scale.md) running for the project. To start one: `fab init-local` once, `fleet-land run NAME` in a terminal of its own, and `fleet settings set land.next.on --add NAME --because TEXT`. It needs no settings file, and prints the numbers it runs with.
- Your test command decides whose copy of the test files runs. The command above hands the lane's commit to Fab, so the lane's own copies run: read changes to test files in review. Fleet starts the command in a temporary folder that holds the lane's files, but the files of `land.gate_trusted_paths` as they were at the commit in `land.gate_tools_sha`. A command that tests that folder itself, such as a plain `make test`, runs your checked copies.
- When `land.gate_trusted_paths` is set without `land.gate_tools_sha`, `fleet land enter` refuses and names `land.gate_tools_sha`.
