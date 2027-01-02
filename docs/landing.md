# Land a lane

To *land* a change is to put it on `main`. A *lane* is its own folder and branch. In a lane with committed work, `fleet land enter` merges it with the newest `main`, takes a quick look at the result and pushes it if that is good. Your tests run on `main` right behind it, and a change that breaks one goes out again by itself. A project can also [wait for its tests first](#tests-behind-main-or-before-it). Any private git remote your `git push` reaches will do, and so will a folder on this computer named by its full path. A public one needs your yes first.

| You know it as | In Fleet |
|---|---|
| Pull request | one command, `fleet land enter` |
| Required checks | the quick check, before `main`; your tests, right behind it |
| Merge queue | changes go in one by one, each checked with those before it |
| Code review | agents agree on one exact commit in a *meld*, a room for one review; the agreement is a record that landing does not check, and [some files](#land) land flagged for your veto and a second-family read |
| Revert | by itself, when a test proves the change guilty; by hand `fleet land undo NAME WHY` |
| "Is it on main and live?" | `fleet land where SHA\|LANE` (exit 0 on main, 3 not yet, 4 taken out) |

## Set it up once

You need a working install: [docs/install.md](install.md), sections 1 to 3, and section 4 if Fab runs your tests.

With several projects, an agent you added in one is not yet on another's team: `fleet team NAME` shows the team of the project NAME and its version, and with version 1 this puts it there: `fleet team set NAME --expect 1 --add demo-claude:builder:claude --reason "works here too" --apply`. In the console, signed in, the **Team** tab of the Agents page does the same: who leads, who stands in and who is on the team. `--wish "TEXT"` in the same command says what you want from the team this week; each of its agents is told.

**Name the test.** `fleet projects add PATH` has done most of this. It looked for your test command and a quicker check that finds a broken build, ran both on your main in a temporary copy, and asked you what it could not know. If you connected another machine to Fab, the trial can run there, and it runs on this one if Fab gives no answer. If a `package.json` of yours has packages to install, it installs them there first (`npm ci`, for example). It never takes a quick check that is red on your main without a word. Without a test command, `fleet land enter` merges, runs the quick check, and says `no tests ran`. Run the same command again to change an answer, or name one: `fleet projects add PATH --name demo --test 'make test' --apply`. In a script or for an agent, run it without `--apply`: it saves no settings and prints what it found and the whole command that takes it. That preview too runs the test and the quick check. A pass is remembered for an hour. If your remote is on a public host it asks that host once, without a login, whether the repository is public. `fleet projects forget demo --apply` takes back what it wrote. Unless the project has a row in `land.next.projects` or an engine file of its own (`_global/land/NAME.json`), it also deletes the log of its landings; `--keep-log` keeps it.

## Tests behind `main`, or before it

A project you add now has its tests behind `main`. You start nothing for it: `fleet projects add` sets up Fab on this computer if no test job runs yet, and `fleetd` starts the project's landing engine, keeps it running, and starts it again when it ends.

| It finds | Quick check, before `main` | Tests, behind `main` |
|---|---|---|
| `Cargo.toml` | `cargo check` | `cargo test` |
| `go.mod` | `go vet` | `go test` |
| `Gemfile` | Ruby syntax compile check | `bundle exec rspec` or `bundle exec rake test` |
| `package.json` | its type check, `tsc` or `build` script | its `test` script |
| a Python project | `mypy`, `pyright` or `compileall` | `pytest` or `unittest` |
| `Makefile`, `justfile` with a `test` target, where nothing above names tests | `check` | `test` |
| none of these | only the merge | nothing |

- **No tests yet:** changes land after the merge and the quick check. Name a test command later with `--test`, and the engine comes with it.
- **Tests that are red already:** changes land all the same, and none goes out for that red. Once they have been green, a change that breaks them goes out.
- **The price:** a bad change is on `main` for some minutes before it goes. If everybody who pulls `main` needs it to work at any moment, or your tests take only a minute, let changes wait for them: `fleet projects add PATH --name demo --tests before --apply`. `--tests behind` switches back, and is how a project that was here before changes over. For every project you add from now on: `fleet settings set land.new_projects before --because "tests first"`.
- **Is it running?** `fleet land heads` shows what is red and who is suspected, and says so when no engine stands. The engine's own words are in `~/.fleet/_global/land/demo.engine.log`.

[What this way did in our own projects, and what it cost](landing-at-scale.md).

With tests before `main` you can also keep your test files safe from the change they test. Name them, and the commit of main that you last checked them at; a change of one then follows the rule for flagged files below:

```sh
fab settings set land.gate_trusted_paths Makefile --project demo --because "our test command"
fab settings set land.gate_tools_sha "$(git rev-parse origin/main)" --project demo --because "our test command"
```

## Where people keep `main`

Is `main` protected, or do people merge there? Say so once: `fleet projects add PATH --name demo --main keep --apply`. From then on `fleet land enter` merges the lane with the newest `main` in a temporary copy, looks for keys and runs your quick check and your tests on that. If all is good, it pushes the lane as a branch of its own name, never with force, and writes the text of a pull request. If `gh` is signed in on this computer, it opens the request on GitHub too; entered again, the same lane updates it.

The answer ends with `not on main yet; a person merges` and exit code 5. Nothing of Fleet touches `main` in such a project, also no undo. `fleet land where LANE` says when a person has merged. `--main land` instead of `--main keep` switches back.

When somebody of your repository writes a comment or a review on such a request, the agent that handed the lane in hears within about two minutes who wrote and where, not the words themselves. It hears of a red check in the same way. In the lane's folder `fleet land answer` then shows each red check with the end of its log, and each word of people not answered yet. The agent cures on its lane, enters again and answers with `fleet land answer ID WORDS`; merging stays with a person.

## Land

```sh
fleet land enter
```

The push goes through your repository's `pre-push` hook. If `main` moved meanwhile, Fleet merges and checks again. The answer names the commit on `main` and the command that takes it out again, `fleet land undo LANE WHY`. A refusal says `not landed`, why, and what to do next; a refused change nobody comes back to is ended with `fleet land giveup LANE WHY`. If it says `no answer yet`, run it again. If it says `waits for GitHub's sign-in`, the push check could not read who can see the remote: enter nothing again, the change goes in by itself when the check reads again; to stop one that waits, `fleet land giveup LANE WHY`.

Before anything else `fleet land enter` looks for keys and passwords of known shapes in every line that the lane's commits add, also in one that a later commit takes out again. A find refuses the change and names the file and the line, never the text. For what only looks like a key, add its line id and a reason to `.fab/secret-admit`.

A change of a database migration, of the files in `land.gate_trusted_paths`, of Git hooks kept in the repository, of `.fab/secret-admit` or of a file you named to `fleet projects add` follows the project's `dangers_mode` (**default: `flag`**):

- **`flag` (default):** the change lands, its landing record carries its dangers and `"unread"`, the engine immediately asks a seat of another model family to read it (first rank, data deletions on top), and it stands in one unified list on the console's **Work** page (**Changes you can take out**), showing whether it runs already, with **Take out** (`fleet land undo NAME WHY` of exactly that landing) and **Keep** (written down, removed from the list). One that another family has read clean leaves the list after 24 hours (a live deletion after 72); one that nobody has read clean leaves it 72 hours after it landed and is only counted in a line under the list; one with a finding stays until **Keep** or **Take out**. No answer keeps it. Changes to the landing door's own guard files always wait for another family to read them first — a fixed list of five paths that, in practice, only Fleet's own repository has; the rest of the door, its veto list and its two buttons land flagged as above. Release scripts can check `fleet land unread --in SHA`, which lists flagged changes up to `SHA` that nobody of another family has read yet and exits 1 if any remain (exit 0 when clear).
- **`read_first`:** the change waits at the door until a seat of another model family says `fleet land read SHA` (or your own yes with `fleet land yes SHA` where all the project's agents use one family). Choose this mode with `fab settings set land.dangers_mode read_first --project NAME --because "wait for a reader"` (for a project that has its own row in `land.next.projects`, also `"dangers_mode": "read_first"` there). Switch back with `flag`. Under either mode, an author can ask for a read before landing on one change with `fleet land enter --read-first`: it holds until another family stamps it with `fleet land read SHA`, then goes in by itself. `fleet land enter --read-first --reader SEAT` names the ONE seat the door asks, and asks no other within its wait; where that seat cannot answer now (walled, held, reviews off, not running) you hear why and who was asked instead, one silent past the wait hands on to the next, and a name Fleet does not know asks nobody. Without the flag the door asks by the pair rule as today, and any seat of another family may still say yes or no.

A reader of another model family can hold one commit with `fleet land read SHA --no WHY`: `fleet land enter` then refuses it, also after a merge of main, until there is a newer commit, a later yes (`fleet land read SHA WORDS`), or, for a change that nothing makes read first, `fleet land enter --because REASON` from an author who has had that refusal and has no reader named for him (below).

A reader's no often comes seconds after the change is on `main`. To give it that time, a project that has its own row in `land.next.projects` can name there how long after it asked an author's change is not pushed: `"reader_wait_ms":{"ann":75000}`, the author's seat name and milliseconds. The checks run meanwhile, nobody else waits for it, and `fleet land enter` says "waits up to 75 s for its reader". A yes or a no of another family ends the wait at once. A take-out and a change that mends a `main` that does not build never wait. The landing's row says how long it was held in `reader_ms`.

A project can also [land its GitHub pull requests](land-github.md).

## A guard on commits and pushes

This is optional. `fab work install-guard --apply`, run in the project's main folder, adds Git hooks that refuse a commit holding one of your private strings, a key or token they recognize, a conflict marker, a file over 1 MiB, a database dump, twenty or more different new e-mail addresses (examples like `me@example.com` don't count), anything in the top folders `.local/` and `evals/`, or another author than the one Git is set to now. After each commit of a Claude Code, Codex or `agy` agent they add a local Git note that names its session (`work.commit_notes`). The guard's scans are bounded by `timeout` where the host has it, `gtimeout` (the name brew's coreutils gives it) next, and perl's alarm where neither exists — perl is on every Mac — and a host with none of the three is refused rather than run unbounded. Before you run it, create `~/.fleet/_global/private-needles.txt` with one private string per line, run `chmod 600` on it, or point `FAB_PRIVATE_NEEDLES` at your list. A missing file blocks commits; leave it empty only if you have no private strings to check. A `NOT JUDGED` line about `local-names.json` with `CANNOT TELL (exit 2)` after it is expected, and the commit goes on: don't set the variable it names. A push is refused when a file in it names a home folder, such as `/home/op`, with a file or folder in it, unless GitHub says that the repository is private (on a Mac it can ask that for an HTTPS remote only). The push scan stops a key, a token, a private key file or one of your private strings in any commit you push, even if a later commit takes it out again; an e-mail address or a bare checksum passes, and what it looks for is set in Fleet's own `checks/settings.json`. A refusal names the commit, for a key also the file and the line, and says where your project can admit a finding such as a made-up key in a test. [Take the hooks out](remove.md) before you remove Fleet.

## Limits in 0.1

- `fleet land enter` lands any project whose team names you ([join one](install.md#3-add-an-agent)).
- Your tests run in a temporary folder that holds the change's files, so the change's own copies of the test files run: read edits of them in review. Only tests before `main` take the files of `land.gate_trusted_paths` as they were at the commit in `land.gate_tools_sha`, and only for a command that tests the folder it starts in, such as a plain `make test`.
- A repository without a remote cannot land. A bare copy beside it is enough: `git clone --bare . ../demo.git`, `git -C ../demo.git remote remove origin`, `git remote add origin "$PWD/../demo.git"`, `git fetch origin`. If you added the project while it had no remote, also run `git config --local fab.trunkRemote origin`.
- When `land.gate_trusted_paths` is set without `land.gate_tools_sha`, `fleet land enter` refuses and names `land.gate_tools_sha`.
