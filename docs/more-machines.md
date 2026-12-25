# More than one machine

Fleet runs on one machine. To send builds and tests to a second machine, Fab reaches it over SSH. This guide starts from nothing: Fleet installed on one Linux machine, a second Linux machine on the same [Tailscale](https://tailscale.com) network (a plain home network with SSH works too), a test job running on the second machine, and the console read from your laptop or phone.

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

- A job whose kind has no scratch figure yet must meet the default placement floor of 57 GiB: `node.min_free_gb` (25) plus `node.expected_disk_gb` (32). A job whose scratch need is measured (its kind's runs, its program family, or a warm slot on the node) skips the floor.
- Every job also needs room for its scratch space, the same 25 GiB minimum and a 1 GiB reserve. For example, a first job with no scratch estimate or explicit request gets a 32 GiB scratch allowance by default, so it needs **58 GiB** free.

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

### If they work on one of your machines: also a seat

The repo is enough to work together. A person whose own user account is on a machine that can reach yours over SSH can also have a seat, so that their Claude reads and writes the project's room and tasks.

- **Record the seat on your machine, and let it rest.** Use `fleet seat add` with the project and room, then `fleet seat rest SEAT --because "runs elsewhere, under its own user"`, so that Fleet never starts it. Join it to the room once, as that seat, with `fleet chat join --seat SEAT --room ROOM`; until then, messages to it do not reach its inbox. Its signing key stays on your machine.
- **Give their SSH key one program, not a shell.** In your `authorized_keys`, put `restrict`, `from="THEIR MACHINE"` and `command="..."` in front of the key. The program reads the words in `SSH_ORIGINAL_COMMAND`, accepts a short list (read the room, post to it, list this project's tasks, comment on one), and builds each `fleet` or `fab` command itself. It takes text only on standard input, never passes a word on as an option, and checks a task's project in the task's own record. Fleet does not ship this program yet.
- **Do not run your Fleet hooks for them.** Hooks judge a command as if your machine ran it and take the person at the keyboard for you. On their side, one hook that fetches new messages at the start of a session and at each prompt is enough, and it need not send the prompt.
- **Have somebody else read the program before you add the key.** It is a login.

This was tried on 22 December 2026 with such a program and a new Linux user on a second machine: the room and the project's tasks worked over SSH, and a shell, a file copy, port forwarding and another project's task were refused.

This section was tried on 22 December 2026 with a new Linux user on a second machine and a deploy key: the clone and a branch push worked, the push to `main` was refused by the hook, and another private repo of the same owner was not readable.

## What this guide was tested on

On one Linux machine with a pre-release of 0.1.1: a private `sshd` on `127.0.0.1:2222` with a throwaway key stood in for machine B, and the node-runner executor ran a job over that ssh with the job's output and exit code as above (the node root filled `fab-node/hot/jobs/...`). The second executor and the machine list were hand edits to `fabd.json` and `inventory.toml`. The console settings were tried on the same release: a non-tailnet `console.tailnet_bind` and a non-tailnet peer were refused, and with a tailnet bind and peer the console listened on both `127.0.0.1:7433` and the tailnet address and answered on both. Two separate machines joined by Tailscale were not run end to end here; the ssh and settings steps are the same.
