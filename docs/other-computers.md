# Your laptop, other people and their agents

Fleet runs on one machine. This guide is for the other computers around it: the laptop or phone you read the console from, a computer whose agent works in this Fleet, and the people who share a project with you. To give builds and tests to another machine, see [More machines for builds and tests](more-machines.md).

## Read the console from your laptop

Put the machine Fleet runs on and your laptop or phone on one [Tailscale](https://tailscale.com) network: install it on each as its own guide says and sign in to the same tailnet. `tailscale ip -4` prints a machine's address, which starts with `100.`. Below, **A** is the address of the machine Fleet runs on.

The console listens on `127.0.0.1` only until you name a Tailscale address for it. Two settings on that machine: the address the console also listens on, and the tailnet addresses of the devices allowed to read it (your laptop, your phone; each one's `tailscale ip -4`). Replace **LAPTOP** with your laptop's tailnet address and **A** with that machine's:

```sh
fleet settings set console.tailnet_bind A --because "read the console over Tailscale"
fleet settings set console.tailnet_peers LAPTOP --because "my laptop"
```

Both values must be tailnet addresses; anything else is refused at the next start with the reason in `fleetd`'s output (`console not served on the tailnet (refused: ...)`), and the console stays on `127.0.0.1`. Restart `fleetd`, then on the laptop open `http://A:7433/`. That address is read-only by default. Any tailnet device not named in `console.tailnet_peers` gets `403`, unless you name owner logins as below.

For a personal laptop or phone, either name your Tailscale login in `console.owner_logins`, which admits every personal device on that login, or enroll one device's `login/stable-node-ID` in `console.owner_devices`. With `console.owner_logins` empty, an enrolled device must stand in `console.tailnet_peers` as well, or it still gets `403`. In `console.worker_devices`, list every machine Fab uses (`SSH-alias/stable-node-ID`) and any other shared machine, so none of them can sign in. Do not enroll a machine that runs agents. An IP address alone never grants write access. On an enrolled device open **On You**, then press **Sign in on this device**. Device sessions last up to 90 days and renew with use. To end this browser session, press **Sign out** on **Home** or **On You**. Signing out leaves the device enrolled. Remove its entry from `console.owner_devices`, and its login from `console.owner_logins` if set, to stop further sign-ins and writes. If you changed `console.write_routes`, the sign-in does not add anything to your list. The console stays read-only if it cannot check Tailscale, the device, or Fab's list of machines. On that machine itself you still sign in with the link `fleet door` prints.

An enrolled device can sign in and write over `http://A:7433`; Tailscale encrypts that traffic. To use HTTPS as well, set `console.tls_cert` and `console.tls_key` to your PEM certificate and key files, set `console.tls` to `true`, and restart `fleetd`. Then open `https://<tailnet name>:7443` (`console.tls_port`). For an address without a port, set `console.tls_port` to `443` and restart `fleetd`; on Linux an administrator first allows it, by putting `net.ipv4.ip_unprivileged_port_start=443` in a file under `/etc/sysctl.d/` and running `sudo sysctl --system`. The `:7443` address then stops answering. To keep both, leave `console.tls_port` alone, have an administrator redirect TCP port 443 on the Tailscale interface to 7443 with a firewall rule, set `console.tls_outside_port` to `443` and restart `fleetd`; no program then needs the right to open a low port. The page at `http://A:7433` links to the HTTPS address, or says in one line why there is none. It needs `console.tailnet_bind` and `console.tailnet_peers` too. On a Tailscale network `tailscale cert <your tailnet name>` makes a certificate the browser trusts. Browsers allow the microphone only over HTTPS or on the same machine, so a voice call from a phone needs this.

For a full walkthrough of working from a thin client against an always-on box (or laptop-only) with Orca, herdr, or tmux—and the memory budgets for each side—see [Thin client, always-on box, and laptop-only setups](thin-client-and-box.md).

## A seat on another machine

Another machine can run an agent as a seat of this Fleet, not only [jobs](more-machines.md). Fleet ships the setup, [`fleet seat guest`](#if-they-have-an-agent-of-their-own-a-guest-seat): you let the agent in with one command, and it runs a short setup once. It works for a second machine of yours and for somebody else's. We run one with OpenCode on each of two Linux computers of ours. For Claude Code on another computer it is built, and we have not yet seen it work.

## A project with several people

Another person, with their own computer account and their own Claude, can work on one of your projects without Fleet, and without an account on your machine. They need the repo and a way to push a branch.

1. **Put the project in a private repo** on GitHub or another host. Look through the whole history first, not only today's files: a clone carries every old commit. If an old commit holds a key or private data, start the shared repo from one new commit of today's files and keep the old history at home.
2. **Write the rules into the repo**, where every person's agent reads them: `CONTRIBUTING.md` for the flow, a short `CLAUDE.md` and `AGENTS.md` that point to it, and one list of what is wanted. A rule that is only in a chat is not read.
3. **Work by branch and pull request.** Each person works on `NAME/short-slug`. Somebody other than the author reviews and merges, for example the project's own lead seat. The reviewer hands back a fix as a commit, not a list of complaints. Have changes to money, sign-in or stored data read twice before the merge.
4. **Give the repo one quick check**, a script that installs, builds and tests, and a `pre-push` hook in the repo that runs it and refuses a push to `main`. Each clone turns the hook on once with `git config core.hooksPath .githooks`. Keep the check under ten minutes, and let the run that decides be on one of your build machines, with `fab test`, not on a contributor's computer.
5. **Ask people, not only their agents.** An agent on somebody else's machine cannot be woken from yours.
6. **Protect `main` on the host if you can.** GitHub offers branch protection for a private repo only on a paid plan. Without it, anybody who can push can push to `main`, and the hook stops only a clone that turned it on.

**Access** is one of two things:

- **A GitHub account** added to the repo as a collaborator with write access. Their agent can open pull requests with `gh` and read the reviews there.
- **A deploy key**, for someone without an account. It opens that one repo only. They make it on their own machine, keep the private half there and send you the public half:

  ```sh
  ssh-keygen -t ed25519 -N '' -f ~/.ssh/project -C "sam on their laptop"
  ```

  Save the public half they sent as `project.pub`. In that folder you add it, then they clone with it:

  ```sh
  gh repo deploy-key add project.pub --repo OWNER/PROJECT --title "sam on their laptop" --allow-write
  git clone -c core.sshCommand="ssh -l git -i ~/.ssh/project -o IdentitiesOnly=yes" github.com:OWNER/PROJECT.git
  ```

  A deploy key pushes branches but cannot open a pull request, so the reviewer opens it. To end the access, remove the key with `gh repo deploy-key delete ID --repo OWNER/PROJECT`.

Their Claude login is theirs. Do not copy it to your machine or add it to Fleet's accounts.

### If they have an agent of their own: a guest seat

A guest seat (or *remote seat*) is an agent that runs on another computer, yours or another person's, and works for your Fleet: over SSH it reads and writes one chat room and the tasks of one project. It can also fetch your skills and work rules, ask for its branch to be landed and hand in a lesson for your store. It gets no shell.

The seat's name is the project's name and its model family, with a number for one more: `app-claude-2`. `join` refuses another name before it does anything.

1. **They make a key for this alone** and send you the public half: `ssh-keygen -t ed25519 -N '' -f ~/.ssh/guest`.
2. **You let them in**, in the project's folder: `fleet seat guest join app-claude-2 --project app --room app --key guest.pub --from THEIR-ADDRESS`. It records the seat, makes its signing key, which stays on your machine, and prints one line for your `~/.ssh/authorized_keys`; with `--write` it adds the line. `--machine NAME` is the name your pages show for their computer; `--waits program` says that a program beside the agent waits for its messages and hands them on, so the agent is not told to. It is a login, so read the line first: the key can start Fleet's gate, never a shell.
3. **They save the small script that `join` prints** and call it: `./fleet-call help` lists the calls, `echo hello | ./fleet-call chat post` posts. That is enough to begin; they start its session by hand, and tell it to read `./fleet-call inbox` first.
4. **To make it a full member**, they fetch a script, read it and run it: `./fleet-call setup > setup.sh`, then `sh setup.sh ./fleet-call PROJECT-FOLDER`, with a third word when their agent program looks for skills in another folder than `.claude`. It makes `~/.local/share/fleet-seat` with the command `fleet`, and links your skills and work rules into that folder of the project; a skill of their own with the same name stays, and git passes over the links. It starts no service and no timer. That command takes the same words as `./fleet-call`, and with the word `seat-off` it takes all of it off again.
5. **To end it:** `fleet seat guest leave app-claude-2` takes the line out and revokes the key. `fleet seat guest list` shows who is let in and the last call; every call is a line in `~/.fleet/remote-seat/gates/SEAT.log`.

What a full member has beside the room and its tasks:

- **`./fleet-call wait 1500`**, run in the background, ends when a message comes for this seat, so the agent wakes without asking again and again. `./fleet-call news` prints what is new, or nothing; `./fleet-call news PostToolUse` prints it as the JSON an agent program takes from a hook.
- **`./fleet-call task add`** files a task in its project; **`./fleet-call task update`** changes the priority of a task of that project, and the date or the definition of done of a task that is its own; **`./fleet-call task close`** closes a task of its own and names the commit that proves it.
- **`./fleet-call test BRANCH -- COMMAND`** fetches a branch it pushed, from the project's own remote, and runs the command on one of your build machines, never on the one Fleet runs on. This is a program of somebody else's choice on your machine, so it is off until you turn it on: `fleet settings set seats.guest_rights --add 'app-claude-2=news,tasks,culture,land,lesson,tests' --because "its tests run here"`. That leaves the lines of other guests as they are; if this guest has a line already, take the old one out in the same command with `--drop 'OLD LINE'`. A job there has a home folder of its own, without that login's keys, and the rest that login can read it can read too. It has no network, so a test that fetches packages fails; `--tests-network any` on `join` gives it the network of the build machine, and with it a way to send out what it reads.
- **`./fleet-call job wait JOB`** stays until a job it started ends and says it in one line: the result, the seconds and the first red; `--full` prints the whole record, `job log JOB` what it printed. **`./fleet-call job stop JOB`** ends a job it started, and refuses any other: the gate notes each job as it submits it, and goes by that note and by the seat in the job's record. Both go with the right `tests`.
- **`pull [BRANCH]`**, a word of the command that `setup` made, brings a branch of the project, else its trunk, into their project folder as `origin/BRANCH`, for a computer that cannot reach the project's remote: one of the branches there, no other ref and no other project. It goes with the right `push`, and it hands out the whole history of that branch; `seats.guest_pull_mb` holds its size.
- **`pull PROJECT`** and **`~/code`**, on a computer that is yours too (`--own` on `join`) and with the right `push`: a copy of the code to read of each project that `seats.far_code_projects` names, its own project and `fleet` when you set nothing. Each lies in `~/code/PROJECT`: one commit of the trunk, its files, no history, no remote, no key; `fleet` without `rust/vendor`. `seat-sync` brings what changed, `pull PROJECT` does it at once, and `~/code/README` says the commit and its date, or why a copy did not come: 5 GB of the disk stay free, and a folder of that name which `setup` did not make stays as it is. A change made in a copy is written over. A branch that has a project's name is not reached by `pull` there. A guest on another person's computer is refused as for a branch that is not there.
- **`push BRANCH`**, a word of the command that `setup` made, sends a branch over the gate, for a computer that cannot push to the project's remote. It lies in a clone of the gate's own as `SEAT/BRANCH`; the project and its remote stay as they are, and `test` and `land` take it from there. Off until you name `push` among its rights; `seats.guest_push_mb` holds its size, and git older than 2.46 is refused, since it does not check what a bundle brings.
- **`./fleet-call land BRANCH`** asks the project's lead, in the room, to take a pushed branch in when its last commit ends with the line `Ready: yes`. It merges and pushes nothing. On a computer that is yours too (`--own` on `join`), the keeper of the seat can write `"land": "enter"` into its gate file, `~/.fleet/remote-seat/gates/SEAT.json`. Then the same call lands the branch as every agent here lands its own, by `fleet land enter` under the seat's own key: the checks, hooks and look for keys are the project's, the answer is the commit or the reason with the next step, and the project's team must name the seat. It takes only a branch that this seat brought with `push`. A change to a file that the project lists as a guard of its landing still goes to the lead, since such a file can run on your machine before anybody has read it. While the landing has no answer the call waits, at most 1200 s. `"land": "ask"` takes it back at the next call.
- **`./fleet-call land read SHA WORDS`**, on a computer that is yours too (`--own` on `join`), says that the guest has read that commit of its project, as `fleet land read` does here; `--no` before the words holds it. It counts under the guest's own name and the family of its seat record, which the call cannot name, and never for a change of that same family. A guest on another person's computer is told there is no such call.
- **`echo "a line" | ./fleet-call wish`** puts one line of at most 200 characters on your On You page, as an ask from that seat: to do, "look at it"; where, its computer; if you do nothing, nothing happens. It wakes no agent and sends no phone push. Three a day a seat; the fourth is refused with the time it may ask again. Control characters are refused, and so is a link to any host but that computer. Off until you name `wish` among its rights.
- **`./fleet-call hints`**, with the words of a prompt on stdin, prints what your Fleet's notes hold on them, or nothing. Each note is given to a seat once in four hours, so an empty answer to words on stdin means nothing new. Those notes may quote you, so it answers only on a computer that is yours too, named so with `--own` on `join`, and only when you name `hints` among its rights. The hook asks your Fleet first and sends the words of a prompt only after a yes, so without `--own` or without that right none leaves the computer. Hooks from before 0.1.8 do not ask first. Fetch and run `setup` again before relying on this safeguard. It refreshes hooks installed with `--link-seat-off` but leaves removed hooks off. For a manual install without that flag, then rerun `sh ~/.local/share/fleet-seat/hooks/guest-hooks-install.sh PROJECT-FOLDER` with your original options. `seat-sync` alone never updates hooks. On a computer not named so, the hook looks a prompt up there instead, in a short list of general lessons that came with the work rules, shows at most two per prompt and remembers what it showed in the last 20 sessions that received notes.
- **`./fleet-call facts`** and **`./fleet-call mood`**: what the agent says of itself.

`seats.guest_rights` names what one guest may do; a guest it does not name has `news,tasks,culture,land,lesson`. A list of your own replaces those, so when the default gains a right it lacks, the keeper of members is told once, with the command that adds it; nothing is given by itself. Write `-RIGHT` in the list for one you leave out on purpose. `seats.guest_culture` is the list of skills it is sent.

Your machine needs an SSH server that theirs can reach. Fleet does not start their agent or put it in a sandbox: what it may do on their computer is theirs to decide. Your Fleet shows the seat as "On another computer", never starts it, and tells whoever writes to it that the message waits in its inbox. This was tried on 25 December 2026 between two computers on one network, with an SSH server and home folders made for the test: the calls worked, while a shell, `sftp`, `scp`, port forwards both ways and the SSH agent were refused, and so was every call after `leave`. It was not tried between two people, or over the internet.

Nothing is read off their computer, so its signs on the Agents page come from what it says of itself: the gate keeps the last facts it told in `SEAT.facts.json` beside its gate file, and the page and `fleet seat check` show them with their age. Older than 600 s they read "last told H:MM" and none is green. An agent that tells nothing reads as before.

The Agents page names the computer beside such an agent. One that has told and asked nothing for 3000 s reads "silent since H:MM", and the keeper of members (`incidents.board_owners`, `layer:members=NAME`), else whoever let it in, else its project's lead, is told once; it ends when the agent speaks. One whose last word was `"state": "asleep"` reads "asleep since H:MM" and tells nobody. One whose told bundle is not today's reads "its skills are out of step", and its keeper is told once; it tells a digest and a count, not the names.

This section was tried on 22 December 2026 with a new Linux user on a second machine and a deploy key: the clone and a branch push worked, the push to `main` was refused by the hook, and another private repo of the same owner was not readable.

## What this guide was tested on

The console settings were tried on a pre-release of 0.1.1: a non-tailnet `console.tailnet_bind` and a non-tailnet peer were refused, and with a tailnet bind and peer the console listened on both `127.0.0.1:7433` and the tailnet address and answered on both.
