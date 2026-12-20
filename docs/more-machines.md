# More than one machine

Fleet runs on one machine. To send builds and tests to a second machine, Fab reaches it over SSH. This guide starts from nothing: Fleet installed on one Linux machine, a second Linux machine on the same [Tailscale](https://tailscale.com) network (a plain home network with SSH works too), a test job running on the second machine, and the console read from your laptop or phone.

Two files are edited by hand in this version, both on the first machine: `~/.ssh/config` and `~/.fab/fabd/fabd.json` (section 4). Everything else is a command.

## 1. Put both machines on Tailscale

Install Tailscale on each machine as its own guide says, sign both in to the same tailnet, and read each one's tailnet address:

```sh
tailscale up
tailscale ip -4
```

Each machine gets an address that starts with `100.`. Write down the first machine's address as **A** and the second machine's as **B**.

## 2. Install Fleet on the first machine

Follow the [Quickstart](../README.md#quickstart) steps 1 to 4 on machine A: install Fleet, start `fleetd`, say hello, run `fab init-local`. (On the release page, the [install guide](install.md) has the same steps.) That leaves Fab set up at `~/.fab/fabd`, with a project and a client for your checkout.

**What the second machine needs:** an OpenSSH server, `bash`, `git`, and `bwrap` (from your distribution's `bubblewrap` package), because each job runs in a sandbox there. Nothing Fleet-related is installed on it: no `fleetd`, no release.

## 3. Let machine A log in to machine B

On machine A, make a key for Fab and put its public half in machine B's `authorized_keys`. In every command here, write machine B's tailnet address where it says `B`:

```sh
ssh-keygen -t ed25519 -N '' -f ~/.ssh/fab_node_b
ssh B 'mkdir -p ~/.ssh && cat >> ~/.ssh/authorized_keys' < ~/.ssh/fab_node_b.pub
```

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

Two files on machine A are edited by hand in this version.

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

Free space on the node's hot disk must meet both limits:

- The default placement floor is 57 GiB: `node.min_free_gb` (25) plus `node.expected_disk_gb` (32).
- The job also needs room for its scratch space, the same 25 GiB minimum and a 1 GiB reserve. For example, a first job with no scratch estimate or explicit request gets a 32 GiB scratch allowance by default, so it needs **58 GiB** free.

If a job waits, read its `disk_blocked` status line. It names the placement floor or the job's scratch requirement. If machine B has a smaller disk, you can lower the defaults in `"policy"`, for example `{"node.min_free_gb": 5, "node.expected_disk_gb": 4}`. That lowers the floor to 9 GiB, but the job still needs room for scratch space and the reserve.

Restart `fabd` on machine A: find the running one with `pgrep -af 'fabd --state-root'` and stop it with `kill`, then start it again from the shell that has the profile lines:

```sh
fabd --state-root "$HOME/.fab/fabd" serve &
```

List the machines Fab now knows:

```sh
fab nodes
```

Both `fab-b` and `local` should show `UP yes`.

## 5. Run a test on the second machine

Run the `fab` commands from the project checkout you registered with `fleet projects add` in step 2. In a folder it does not know, `fab` says it is no registered project's checkout. On machine A:

```sh
fab test -- sh -c 'echo hello from $(hostname); pwd; ls'
```

Because `default_executor` is `fab-b-nodes`, the job is placed on machine B: its log says `placed on ... fab-b`, the job's `hostname` is machine B's name, and its folder is under the node root you named (`/home/fleet/fab-node/hot/jobs/...`). `fab node status fab-b` shows the node's hold and any jobs still running on it.

Jobs that fit on machine A can still run there with `fab test --host local -- <command>`.

## 6. Read the console from your laptop

The console listens on `127.0.0.1` only until you name a Tailscale address for it. Two settings on machine A: the address the console also listens on, and the tailnet addresses of the devices allowed to read it (your laptop, your phone; each one's `tailscale ip -4`). Replace **LAPTOP** with your laptop's tailnet address and **A** with machine A's:

```sh
fleet settings set console.tailnet_bind A --because "read the console over Tailscale"
fleet settings set console.tailnet_peers LAPTOP --because "my laptop"
```

Both values must be tailnet addresses; anything else is refused at the next start with the reason in `fleetd`'s output (`console not served on the tailnet (refused: ...)`), and the console stays on `127.0.0.1`. Restart `fleetd`, then on the laptop open `http://A:7433/`. That address is read-only by default. Any tailnet device not named in `console.tailnet_peers` gets `403`.

For a personal laptop or phone, the owner must also enroll its Tailscale `login/stable-node-ID` in `console.owner_devices`. Use `console.worker_devices` to exclude every registered Fab worker (`SSH-alias/stable-node-ID`) and other shared machines. Do not enroll a machine that runs agents. An IP address alone never grants write access. On an enrolled device open **On You**, then press **Sign in on this device**. Device sessions last up to 90 days and renew with use. To end this browser session, press **Sign out** on **Home** or **On You**. Signing out leaves the device enrolled. Remove its entry from `console.owner_devices` to stop further sign-ins and writes. The owner form uses the existing settings allowlist; a customized `console.write_routes` does not automatically gain owner actions. If the local Tailscale daemon, device identity or complete local Fab register cannot be verified, the console stays read-only. The hub still requires its separate owner sign-in.

Over plain HTTP the tailnet console is read-only for writes that need a secure origin. The console can also serve the same door over TLS on its own unprivileged port, `console.tls_port` (7443), so the sign-in and the writes work from a phone: `console.tls` (off by default) turns it on, with `console.tls_cert` and `console.tls_key` naming the PEM certificate chain and its key. It is refused unless `console.tailnet_bind` and `console.tailnet_peers` are set (a TLS console is a tailnet console only), and on that door the browser's Host and Origin must be exactly `https://<tailnet name>:7443`. On a Tailscale network `tailscale cert <your tailnet name>` issues a certificate the browser trusts. The door serves `:7443`, not `:443`.

## What this guide was tested on

On one Linux machine with a pre-release of 0.1.1: a private `sshd` on `127.0.0.1:2222` with a throwaway key stood in for machine B, and the node-runner executor ran a job over that ssh with the job's output and exit code as above (the node root filled `fab-node/hot/jobs/...`). The second executor and the machine list were hand edits to `fabd.json` and `inventory.toml`. The console settings were tried on the same release: a non-tailnet `console.tailnet_bind` and a non-tailnet peer were refused, and with a tailnet bind and peer the console listened on both `127.0.0.1:7433` and the tailnet address and answered on both. Two separate machines joined by Tailscale were not run end to end here; the ssh and settings steps are the same.
