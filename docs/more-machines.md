# More than one machine

One Fleet's `fleetd` runs on one machine. To send builds and tests to a second machine, Fab reaches it over SSH; an agent can run there as a seat of this Fleet too — see [A seat on another machine](#a-seat-on-another-machine). This guide starts from nothing: Fleet installed on one Linux machine, a second Linux machine on the same [Tailscale](https://tailscale.com) network (a plain home network with SSH works too), a test job running on the second machine, and the console read from your laptop or phone.

You edit three files by hand, all on the first machine: `~/.ssh/config`, `~/.fab/fabd/inventory.toml` and `~/.fab/fabd/fabd.json`. Everything else is a command.

## 1. Put both machines on Tailscale

Install Tailscale on each machine as its own guide says, sign both in to the same tailnet, and read each one's tailnet address:

```sh
tailscale up
tailscale ip -4
```

Each machine gets an address that starts with `100.`. Write down the first machine's address as **A** and the second machine's as **B**.

## 2. Install Fleet on the first machine

Follow the [Quickstart](../README.md#quickstart) on machine A: install Fleet, start `fleetd`, add your project with `fleet projects add` and run `fab init-local` in it. That leaves Fab set up at `~/.fab/fabd`, with a project and a client for your checkout.

**What the second machine needs:** an OpenSSH server, `bash`, `git`, and `bwrap` (from your distribution's `bubblewrap` package), allowed to make user namespaces, because each job runs in a sandbox there. Nothing Fleet-related is installed on it: no `fleetd`, no release. Machine A also needs `jq` for one command below.

## 3. Let machine A log in to machine B

On machine A, make a key for Fab and put its public half in machine B's `authorized_keys`. In every command here, write machine B's tailnet address where it says `B`:

```sh
ssh-keygen -t ed25519 -N '' -f ~/.ssh/fab_node_b
ssh fleet@B 'mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys' < ~/.ssh/fab_node_b.pub
```

Use machine B's own user name in place of `fleet`, here and in the host entry.

Add a host entry for machine B to `~/.ssh/config` on machine A (**hand edit**), so plain `ssh` uses the key with no prompt:

```text
Host fab-b
    HostName B
    User fleet
    IdentityFile ~/.ssh/fab_node_b
    IdentitiesOnly yes
```

Check it from machine A; it should print machine B's host name with no password or prompt:

```sh
ssh fab-b hostname
```

Machine B also needs a writable folder for Fab's work, for example `/home/fleet/fab-node`. Fab creates the folders inside it on first use.

## 4. Tell Fab about the second machine

Edit these two files on machine A.

**The machine list**, `~/.fab/fabd/inventory.toml` (new file). One `[[node]]` row per machine; `host` is the ssh name from `~/.ssh/config`:

```toml
[[node]]
host = "fab-b"
capabilities = { threads = 8, ram_gb = 16 }
```

Set `threads` and `ram_gb` to what machine B actually has. Fab places jobs on it by those numbers.

**The Fab settings**, `~/.fab/fabd/fabd.json` (**hand edit**). Add a second executor with `"driver": "node-runner"` and make it the default. Here both machines have a user called `fleet`: write your own home folders instead, machine B's in `node_root` and machine A's in the other two:

```json
{
  "default_executor": "fab-b-nodes",
  "domain_name": "fabd",
  "executors": {
    "local": {
      "driver": "local-process"
    },
    "fab-b-nodes": {
      "driver": "node-runner",
      "node_root": "/home/fleet/fab-node",
      "nodes_file": "/home/fleet/.fab/fabd/inventory.toml",
      "ssh": ["ssh", "-F", "/home/fleet/.ssh/config"]
    }
  },
  "policy": {},
  "schema": 2
}
```

`fab init-local` wrote that file with only the `"local"` executor; keep the `"local"` row and add the rest.

Free space on the node's hot disk must meet these limits:

- A job whose kind has no scratch figure yet must meet the default placement floor of 41 GiB: `node.min_free_gb` (25) plus `node.expected_disk_gb` (16). A job whose scratch need is measured (its kind's runs, its program family, or a warm slot on the node) skips the floor.
- Every job also needs room for its scratch space, the same 25 GiB minimum and a 1 GiB reserve. For example, a first job with no scratch estimate or explicit request gets a 16 GiB scratch allowance by default, so it needs **42 GiB** free.

If a job waits, read its `disk_blocked` status line. It names the placement floor or the job's scratch requirement. If machine B has a smaller disk, you can lower the defaults in `"policy"`, for example `{"node.min_free_gb": 5, "node.expected_disk_gb": 4}`. That lowers the floor to 9 GiB, but the job still needs room for scratch space and the reserve.

**The device map**, the setting `console.worker_devices`. Fab enrols a new machine only when this says which Tailscale device it is, so the console can tell it from your own laptop or phone. The ID is read from machine B itself, and `--add` keeps the pairs the setting already holds:

```sh
ID=$(ssh fab-b tailscale status --self --json | jq -er .Self.ID) && \
  fleet settings set console.worker_devices --add "fab-b/$ID" --because "the device fab-b is"
```

For a machine with no Tailscale, add `fab-b/no-tailnet-fab-b` instead. Without the pair `fabd` prints `node fab-b is not enrolled` with the command to run, and enrols the machine within 30 seconds of the setting being written.

### Restart Fab

Restart `fabd` on machine A after any change to `fabd.json`: find the running one with `pgrep -af 'fabd --state-root'` and stop it with `kill`, then start it again from the shell that has the profile lines:

```sh
fabd --state-root "$HOME/.fab/fabd" serve &
```

List the machines Fab now knows:

```sh
fab nodes
```

Both `fab-b` and `local` should show `yes` under `UP`.

## 5. Run a test on the second machine

Run the `fab` commands from the project checkout you registered with `fleet projects add` in step 2. In a folder it does not know, `fab` says it is no registered project's checkout. On machine A:

```sh
fab test -- sh -c 'echo hello from $(hostname); pwd; ls'
```

Because `default_executor` is `fab-b-nodes`, the job is placed on machine B: `fab test` says `RUNNING fab-b`, the job's `hostname` is machine B's name, and its folder is under the node root you named (`/home/fleet/fab-node/hot/jobs/...`). `fab node status fab-b` shows the node's hold and any jobs still running on it.

Jobs that fit on machine A can still run there with `fab test --host local -- <command>`.

### Send a job to a machine that has what it needs

Name a check in `"policy"` in `fabd.json`, then restart Fab. This one passes on a machine where `ffmpeg` is installed and the graphics device can be read and written:

```json
"policy": {"node.capability_probes": {"video": {"programs": ["ffmpeg"], "rw": ["/dev/dri/renderD128"]}}}
```

Then ask for it by name:

```sh
fab test --require probe=video -- ffmpeg -version
```

Use `programs` for a program name, `rw` for a path the job must read and write, and `present` for a path that must exist. Fab checks each machine regularly and runs the job only where every part passes. If no machine passes, Fab refuses the job and names the checks your machines do pass.

## 6. Read the console from your laptop

The console listens on `127.0.0.1` only until you name a Tailscale address for it. Two settings on machine A: the address the console also listens on, and the tailnet addresses of the devices allowed to read it (your laptop, your phone; each one's `tailscale ip -4`). Replace **LAPTOP** with your laptop's tailnet address and **A** with machine A's:

```sh
fleet settings set console.tailnet_bind A --because "read the console over Tailscale"
fleet settings set console.tailnet_peers LAPTOP --because "my laptop"
```

Both values must be tailnet addresses; anything else is refused at the next start with the reason in `fleetd`'s output (`console not served on the tailnet (refused: ...)`), and the console stays on `127.0.0.1`. Restart `fleetd`, then on the laptop open `http://A:7433/`. That address is read-only by default. Any tailnet device not named in `console.tailnet_peers` gets `403`, unless `console.owner_logins` names its Tailscale login.

For a personal laptop or phone, either name your Tailscale login in `console.owner_logins`, which admits every personal device on that login, or enroll one device's `login/stable-node-ID` in `console.owner_devices`. In `console.worker_devices`, list every machine Fab uses (`SSH-alias/stable-node-ID`) and any other shared machine, so none of them can sign in. Do not enroll a machine that runs agents. An IP address alone never grants write access. On an enrolled device open **On You**, then press **Sign in on this device**. Device sessions last up to 90 days and renew with use. To end this browser session, press **Sign out** on **Home** or **On You**. Signing out leaves the device enrolled. Remove its entry from `console.owner_devices`, and its login from `console.owner_logins` if set, to stop further sign-ins and writes. If you changed `console.write_routes`, the sign-in does not add anything to your list. The console stays read-only if it cannot check Tailscale, the device, or Fab's list of machines. On machine A itself you still sign in with the link `fleet door` prints.

An enrolled device can sign in and write over `http://A:7433`; Tailscale encrypts that traffic. To use HTTPS as well, set `console.tls_cert` and `console.tls_key` to your PEM certificate and key files, set `console.tls` to `true`, and restart `fleetd`. Then open `https://<tailnet name>:7443` (`console.tls_port`). For an address without a port, set `console.tls_port` to `443` and restart `fleetd`; on Linux an administrator first allows it, by putting `net.ipv4.ip_unprivileged_port_start=443` in a file under `/etc/sysctl.d/` and running `sudo sysctl --system`. The `:7443` address then stops answering. To keep both, leave `console.tls_port` alone, have an administrator redirect TCP port 443 on the Tailscale interface to 7443 with a firewall rule, set `console.tls_outside_port` to `443` and restart `fleetd`; no program then needs the right to open a low port. The page at `http://A:7433` links to the HTTPS address, or says in one line why there is none. It needs `console.tailnet_bind` and `console.tailnet_peers` too. On a Tailscale network `tailscale cert <your tailnet name>` makes a certificate the browser trusts. Browsers allow the microphone only over HTTPS or on the same machine, so a voice call from a phone needs this.

For a full walkthrough of working from a thin client against an always-on box (or laptop-only) with Orca, herdr, or tmux—and the memory budgets for each side—see [Thin client, always-on box, and laptop-only setups](thin-client-and-box.md).

## A seat on another machine

Machine B can run an agent as a seat of this Fleet, not only jobs. Fleet ships the setup, [`fleet seat guest`](#if-they-have-an-agent-of-their-own-a-guest-seat): you let the agent in with one command, and it runs a short setup once. It works for a second machine of yours and for somebody else's. We run one with OpenCode on each of two Linux computers of ours. For Claude Code on another computer it is built, and we have not yet seen it work.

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

  You add it, then they clone with it:

  ```sh
  gh repo deploy-key add project.pub --repo OWNER/PROJECT --title "sam on their laptop" --allow-write
  git clone -c core.sshCommand="ssh -l git -i ~/.ssh/project -o IdentitiesOnly=yes" github.com:OWNER/PROJECT.git
  ```

  A deploy key pushes branches but cannot open a pull request, so the reviewer opens it. To end the access, remove the key with `gh repo deploy-key delete ID --repo OWNER/PROJECT`.

Their Claude login is theirs. Do not copy it to your machine or add it to Fleet's accounts.

### If they have an agent of their own: a guest seat

A guest seat (or *remote seat*) is an agent that runs on another computer, yours or another person's, and works for your Fleet: over SSH it reads and writes one chat room and the tasks of one project, and nothing else on your machine.

The seat's name is the project's name and its model family, with a number for one more: `app-claude-2`. `join` refuses another name before it does anything.

1. **They make a key for this alone** and send you the public half: `ssh-keygen -t ed25519 -N '' -f ~/.ssh/guest`.
2. **You let them in**, in the project's folder: `fleet seat guest join app-claude-2 --project app --room app --key guest.pub --from THEIR-ADDRESS`. It records the seat, makes its signing key, which stays on your machine, and prints one line for your `~/.ssh/authorized_keys`; with `--write` it adds the line. `--machine NAME` is the name your pages show for their computer; `--waits program` says that a program beside the agent waits for its messages and hands them on, so the agent is not told to. It is a login, so read the line first: the key can start Fleet's gate, never a shell.
3. **They save the small script that `join` prints** and call it: `./fleet-call help` lists the calls, `echo hello | ./fleet-call chat post` posts. That is enough to begin; they start its session by hand, and tell it to read `./fleet-call inbox` first.
4. **To make it a full member**, they fetch a script, read it and run it: `./fleet-call setup > setup.sh`, then `sh setup.sh ./fleet-call PROJECT-FOLDER`, with a third word when their agent program looks for skills in another folder than `.claude`. It makes `~/.local/share/fleet-seat` with the command `fleet`, and links your skills and work rules into that folder of the project; a skill of their own with the same name stays, and git passes over the links. It starts no service and no timer. That command takes the same words as `./fleet-call`, and with the word `seat-off` it takes all of it off again.
5. **To end it:** `fleet seat guest leave app-claude-2` takes the line out and revokes the key. `fleet seat guest list` shows who is let in and the last call; every call is a line in `~/.fleet/remote-seat/gates/SEAT.log`.

What a full member has beside the room and its tasks:

- **`./fleet-call wait 1500`**, run in the background, ends when a message comes for this seat, so the agent wakes without asking again and again. `./fleet-call news` prints what is new, or nothing; `./fleet-call news PostToolUse` prints it as the JSON an agent program takes from a hook.
- **`./fleet-call task add`** files a task in its project; **`./fleet-call task update`** changes the priority of a task of that project, and the date or the definition of done of a task that is its own.
- **`./fleet-call test BRANCH -- COMMAND`** fetches a branch it pushed, from the project's own remote, and runs the command on one of your build machines, never on the one Fleet runs on. This is a program of somebody else's choice on your machine, so it is off until you turn it on: `fleet settings set seats.guest_rights '["app-claude-2=news,tasks,culture,land,tests"]' --because "its tests run here"`. A job there has a home folder of its own, without that login's keys, and the rest that login can read it can read too. It has no network, so a test that fetches packages fails; `--tests-network any` on `join` gives it the network of the build machine, and with it a way to send out what it reads.
- **`pull [BRANCH]`**, a word of the command that `setup` made, brings a branch of the project, else its trunk, into their project folder as `origin/BRANCH`, for a computer that cannot reach the project's remote: one of the branches there, no other ref and no other project. It goes with the right `push`, and it hands out the whole history of that branch; `seats.guest_pull_mb` holds its size.
- **`push BRANCH`**, a word of the command that `setup` made, sends a branch over the gate, for a computer that cannot push to the project's remote. It lies in a clone of the gate's own as `SEAT/BRANCH`; the project and its remote stay as they are, and `test` and `land` take it from there. Off until you name `push` among its rights; `seats.guest_push_mb` holds its size, and git older than 2.46 is refused, since it does not check what a bundle brings.
- **`./fleet-call land BRANCH`** asks the project's lead, in the room, to take a pushed branch in when its last commit ends with the line `Ready: yes`. It merges and pushes nothing.
- **`./fleet-call hints`**, with the words of a prompt on stdin, prints what your Fleet's notes hold on them, or nothing. Those notes may quote you, so it answers only on a computer that is yours too, named so with `--own` on `join`, and only when you name `hints` among its rights. The hook asks your Fleet first and sends the words of a prompt only after a yes, so without `--own` or without that right none leaves the computer. Hooks from before 0.1.8 do not ask first. Fetch and run `setup` again before relying on this safeguard. It refreshes hooks installed with `--link-seat-off` but leaves removed hooks off. For a manual install without that flag, then rerun `sh ~/.local/share/fleet-seat/hooks/guest-hooks-install.sh PROJECT-FOLDER` with your original options. `seat-sync` alone never updates hooks. On a computer not named so, the hook looks a prompt up there instead, in a short list of general lessons that came with the work rules, and shows at most two, each once a session.
- **`./fleet-call facts`** and **`./fleet-call mood`**: what the agent says of itself.

`seats.guest_rights` names what one guest may do; a guest it does not name has `news,tasks,culture,land`. `seats.guest_culture` is the list of skills it is sent.

Your machine needs an SSH server that theirs can reach. Fleet does not start their agent or put it in a sandbox: what it may do on their computer is theirs to decide. Your Fleet shows the seat as "On another computer", never starts it, and tells whoever writes to it that the message waits in its inbox. This was tried on 25 December 2026 between two computers on one network, with an SSH server and home folders made for the test: the calls worked, while a shell, `sftp`, `scp`, port forwards both ways and the SSH agent were refused, and so was every call after `leave`. It was not tried between two people, or over the internet.

Nothing is read off their computer, so its signs on the Agents page come from what it says of itself: the gate keeps the last facts it told in `SEAT.facts.json` beside its gate file, and the page and `fleet seat check` show them with their age. Older than `seats.told_fresh_s` (600 s) they read "last told H:MM" and none is green. An agent that tells nothing reads as before.

The Agents page names the computer beside such an agent. One that has told and asked nothing for `seats.guest_silent_s` (3000 s; 0 turns it off) reads "silent since H:MM", and whoever let it in, else its project's lead, is told once; it ends when the agent speaks. One whose last word was `"state": "asleep"` reads "asleep since H:MM" and tells nobody. One whose told bundle is not today's reads "its skills are out of step", and its keeper is told once; it tells a digest and a count, not the names.

This section was tried on 22 December 2026 with a new Linux user on a second machine and a deploy key: the clone and a branch push worked, the push to `main` was refused by the hook, and another private repo of the same owner was not readable.

## What this guide was tested on

On one Linux machine with a pre-release of 0.1.1: a private `sshd` on `127.0.0.1:2222` with a throwaway key stood in for machine B, and the node-runner executor ran a job over that ssh with the job's output and exit code as above (the node root filled `fab-node/hot/jobs/...`). The second executor and the machine list were hand edits to `fabd.json` and `inventory.toml`. The console settings were tried on the same release: a non-tailnet `console.tailnet_bind` and a non-tailnet peer were refused, and with a tailnet bind and peer the console listened on both `127.0.0.1:7433` and the tailnet address and answered on both. Two separate machines joined by Tailscale were not run end to end here; the ssh and settings steps are the same.
