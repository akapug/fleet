# Keep Fleet running

Upgrade it, go back, start it at login, and the settings you may need once.

## Upgrade or go back

Fleet doesn't look for new releases by itself. `fleet --version` says which one you have and [the release page](https://github.com/akapug/fleet/releases) lists them all.

1. Run `fleet-upgrade` for the newest release. You can leave `fleetd` and Fab running. If the shell can't find it, paste the three `export` lines of the installer first. A Fleet built from source has no `fleet-upgrade`: in your clone, run `git pull` and `sh scripts/install` instead, then go on with step 2, and in step 4 run `sh scripts/install` again.
2. Restart the server. Press Ctrl-C in its terminal and start it again with the same command as before. If you use the login service, run `systemctl --user restart fleet-fleetd-current.service`, on a Mac `launchctl kickstart -k gui/$(id -u)/fleet-fleetd-current`.
3. Restart Fab once its jobs have ended. Stop its process as [Stop or remove Fleet](remove.md) shows, then run `fab init-local` in your project.
4. Run `fleet-upgrade` once more. It changes nothing now, and on Linux it names the server or Fab if one still runs the old release.

Your chat, tasks, settings, seats and projects stay. The installer of 0.1.3 and later prints the process numbers for steps 2 and 3. If a setting of yours no longer exists in the new version, `fleetd` says so when it starts and `fleet settings diff` names it.

**If the update stops,** for example without a network or with a full disk, you keep the release you had, unless it stopped at the very end: `fleet --version` tells. Then run `fleet-upgrade` again. A download needs about 120 MB in `/tmp` (`TMPDIR=FOLDER fleet-upgrade` uses another folder) and an installed release about 310 MB in `~/.fleet`, plus the download while it unpacks. On a Mac both are a little smaller.

**To go back,** run `fleet-upgrade TAG`, for example `fleet-upgrade v0.1.9`, then restart as in steps 2 and 3. Don't go back to 0.1.2 or older: it changes `~/.claude/settings.json` and `~/.local/bin/agent` without asking. We try this on Linux before each release, back to the release before and forward again: chat, settings and agents stay. On a Mac, skip 0.1.3: its installer stops with a syntax error and changes nothing. If you go back to a version without `fleet-upgrade`, download the later release's `install` and run `sh install` in its folder to return.

Old releases stay in `~/.fleet/_global/artifacts/fleet/runtime/releases`, so going back to one downloads only its small files. To free the space, delete a folder there that `live` does not point to and that nothing runs from.

Releases are not signed yet. `fleet-upgrade` compares the files with the checksums on the release's page before running anything from them, and says that nothing shows who made them. The first install checks its download against a checksum too, and can show no more. Once a release you installed names a key, `fleet-upgrade` takes the next one only when that key signed it. That needs OpenSSH 8.1 or newer. A signature says who made a release, not that it is good.

## Back up, or move to another computer

Keep the disk, not a copy of it, and push often. We copied `~/.fleet` and `~/.fab` to an empty Linux computer with 0.1.11, the same user and paths. Stop Fleet before you copy, and don't start it again on the old computer: two copies that both go on are two Fleets with one name.

After a power cut, the newest chat messages between agents can be missing.

- **Came back:** chat messages, what agents had said and done, the agents' records, projects, teams, settings, keys and Fab's job history.
- **Came back after one command:** tasks, open questions, seat check-ins, the lane order and dispatches, from 0.1.12 on. Run it once, before Fleet starts for the first time on the new computer:

  ```sh
  ~/.fleet/_global/artifacts/fleet/runtime/live/bin/fleetd moved-in
  ```

  It checks every record first. A copy with a changed or missing record is refused, with the number of the record, and nothing is written; so is a folder in which Fleet has already started, so copy it again then. It can't see one loss: the newest questions gone together with their entries in `owner-decisions.jsonl.chain` or `owner-asks.jsonl.chain`. Compare the files with `sha256sum` if the copy may have been cut off. Without this command the tasks can't be read or added there.
- **Not taken over:** a project whose tasks Fleet keeps in a file of their own under `~/.fab` (a ledger route), because that file is not part of the Fleet's folder.
- **Did not:** your project folders and lane folders, and any commit or change you hadn't pushed.

There, install the same Fleet and your agent program, and clone your project. Run `fab work claim NAME` for each lane; it starts at main, so `git merge origin/lane/NAME` brings what you pushed. Put back key files you keep outside those two folders. After a restart Fleet may bring agents back by itself, and it takes a new computer for a restarted one. So that none starts before its folders are there, run `fleet settings set seats.seat_wake false --because "moving"` before you stop the old computer. Once the lanes are there, start each agent with `fleet seat resume NAME`, then run the same setting line with `true`.

## A repository gets a new name

Fleet knows a project by its repository's address, so say first that the new address is the same project:

```sh
fleet settings set projects.same_address --add github.com/example/shop=github.com/example/store --because "shop is called store now"
```

Then rename the repository and change the address in your checkout (`git remote set-url origin ...`). The project keeps its landing state, its jobs and its lanes. Keep the word in the setting as long as a checkout has the new address. Only the owner and the lead of the fleet can write it.

## Start at login

`sh install --service` writes the login service and doesn't start it (`sh install` is the downloaded installer; with the one-line install, end that line in `sh -s -- --service`). On Linux it writes two systemd user units; on a Mac it writes two LaunchAgents, `fleet-fleetd-current.plist` and `fleet-fabd.plist` in `~/Library/LaunchAgents`, named for the units they mirror. To start them, press Ctrl-C where `fleetd` runs, then run the command the installer printed (`systemctl` on Linux, `launchctl bootstrap gui/$(id -u)...` on a Mac). On a Mac the agents also load at your next login by themselves. To run `fleetd` in a terminal again, first stop the service: `systemctl --user stop` and the unit name the installer printed on Linux, `launchctl bootout gui/$(id -u)/fleet-fleetd-current` on a Mac.

With one registered project the service needs no edit. After `fleet projects add`, `fleet land enter` works there at once, without a restart.

With more than one registered project, name the one whose repository-scoped tools bind to it; `fleet land enter` needs no such line: it works in every project whose team names you, and `fleet projects add` puts you, not your agents, on the team of the project you add ([add an agent](landing.md#set-it-up-once)). On Linux run `systemctl --user edit fleet-fleetd-current.service`, add the lines below with that checkout's full path, then run `systemctl --user restart fleet-fleetd-current.service`. On a Mac edit `ProgramArguments` in `~/Library/LaunchAgents/fleet-fleetd-current.plist` the same way — add two `<string>` lines after the `fleetd` one, `--registry-binding-home` and the checkout's full path — then `launchctl bootout gui/$(id -u)/fleet-fleetd-current` and bootstrap the plist again.

```ini
[Service]
ExecStart=
ExecStart=%h/.fleet/_global/artifacts/fleet/runtime/live/bin/fleetd --registry-binding-home /full/path/to/checkout
```

Keep the empty `ExecStart=` line: without it systemd refuses the service.

## In every new terminal

The installer prints three `export` lines when this terminal does not already have them (when `FLEET_ARTIFACT_ROOT` already matches Fleet's runtime folder and `FLEETD_KEY_FILE` is set, it skips printing them): `FLEET_ARTIFACT_ROOT`, `PATH` and `FLEETD_KEY_FILE`. The server and the commands you run need the same three. The third one, as printed, preserves any existing non-empty `FLEETD_KEY_FILE`, so an agent whose shell reads your profile keeps its own. A line you saved from 0.1.8 or before sets yours over it: replace it with the new one. Save them in your shell profile for future terminals, as the installer says: `~/.zshrc` or `~/.zprofile` in zsh, `~/.bash_profile` or `~/.bashrc` on a Mac with bash, `~/.bashrc` or `~/.profile` with bash on Linux, and with `$SHELL` unset `~/.zshrc` or `~/.zprofile` on a Mac and `~/.profile` or `~/.bashrc` on Linux; any other shell gets `~/.profile`.

In your own terminal the commands find your key by themselves. Elsewhere, for example in a timer, export `FLEETD_KEY_FILE` first or pass `--key-file PATH`. Otherwise `fleet projects add` stops with `no seat key (pass --key-file or set FLEETD_KEY_FILE)`, or with `authentication_required: this call needs a seat key` where the key does not prove itself.

## Another port

If port 7433 is busy, the first line says `fleetd: console not served`, and the server runs without its web page. Choose a free port, for example `fleet settings set console.port 7434 --because "7433 is busy"`, and restart `fleetd`. To choose the port before the very first start, when `fleet settings` can't answer yet, write it into the settings file yourself: `mkdir -p ~/.fleet/_global && [ ! -e ~/.fleet/_global/settings.json ] && echo '{"console.port": 7434}' > ~/.fleet/_global/settings.json`.

Every other line of a server you started in a terminal goes to its log, `~/.fleet/_global/fleetd-front/fleetd.log`. The log of the run before is kept beside it. Under the login service the lines are in the journal on Linux (`journalctl --user -u fleet-fleetd-current.service`), and in `fleetd.err.log` in that same folder on a Mac.

## Old sessions: more about cv

[cv](install.md#recommended-cv-the-session-search) answers from its index, so run `cv index` again every 15 to 30 minutes (a systemd user timer or cron entry). `cv search --batch`, which Fleet asks first when a review needs to know what was asked before because it answers in well under a second, arrives with cv 0.20; until a 0.20 release is out, build it from a clone of the repository with `cargo build --release && make install`. An older cv is asked the slower way. On a machine many agents share, Fleet runs each search from the index alone.

### When an index pass ends red

`Error: index incomplete: N publication(s) failed: discovery incomplete (N source errors)` means cv found a source it could not read. Run `cv doctor --store --json` and read `skipped_sources`: it names the harness, the path and the `why`. A source is missing from the listing, so nothing indexed from it is lost, but the pass is red and it stays red until the source is read.

Two causes look alike and are not alike. A source that a harness wrote and then abandoned, and that nothing else refers to, is quarantined: move it out of the directory cv scans (a folder of your own, with the undo command written beside it) and run the pass again. A source that holds sessions you need stays where it is; the reader of that harness has to give it back. Do not delete either one.

Antigravity's store can hold such an abandoned file: `~/.gemini/antigravity-cli/conversations/<uuid>.db` is a one-page SQLite file with no tables at all when the Antigravity CLI opened a conversation and wrote nothing to it. `cv doctor` calls it `unsupported Antigravity native steps schema`, and one such file turns every index pass red.

## A Fab server of your own

`fab init-local` starts and sets up Fab for you. To do it by hand, give Fab a data folder of its own and leave its server running:

```sh
fabd --state-root "$HOME/.local/share/fabd" init --if-absent
fabd --state-root "$HOME/.local/share/fabd" serve
```

In another terminal, inside the registered `demo` checkout, use the socket and administrator token only for setup. `me` is the identity (principal) for your client key. `*` grants it the everyday capabilities on this repository; some, such as running a job outside the sandbox, are granted by name only. Unset both variables before testing with that key.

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

The last line ends with `hello from fab`, your files and `exit=0`. The path after `LOG:` names no file you can open: read the log with `fab logs JOB`. Agents in this project can now use `fab test` too.
