# Thin client, always-on box, and laptop-only setups

You can run Fleet in two layouts:

1. **Laptop only.** Everything runs on one computer: `fleetd`, `fabd`, your coding agents, your browser, and your window host.
2. **Thin client plus always-on box.** Your always-on private box runs `fleetd`, `fabd`, all coding agents, and any model proxies. Your laptop (the thin client) runs **zero Fleet daemons**: only a browser tab for the console plus the window host or SSH terminal you prefer.

Both layouts work with **[Orca](https://github.com/stablyai/orca)**, **[herdr](https://github.com/herdrdev/herdr)**, or **[tmux](https://github.com/tmux/tmux)**.

**Looking ahead to 0.2:** in 0.1.x, the thin client uses the browser console together with Orca, herdr, or tmux (over SSH) when you want to watch or type in an agent's terminal. In 0.2, the browser console alone will be enough on the thin client.

## The six combinations

Memory numbers below are **proportional set size (PSS)**—real physical RAM per process after dividing shared pages evenly (explained in the next section).

| Layout | Window host | Runs on your laptop | Runs on the always-on box | Typical laptop memory (PSS) | Best for |
|---|---|---|---|---|---|
| **Thin client + box** | **tmux** | Browser console tab + terminal with SSH | `fleetd`, `fabd`, agents, proxies, tmux | About 30–70 MiB (console tab; budget 120/180 MiB) + ~30 MiB (terminal/SSH) | Tight laptop RAM (8–24 GB) and lowest battery use |
| **Thin client + box** | **herdr** | Browser console tab + terminal with SSH (or local herdr client) | `fleetd`, `fabd`, agents, proxies, herdr | About 30–70 MiB (console tab; budget 120/180 MiB) + ~50–150 MiB (terminal/client) | Split-pane agent grids without an Electron shell on the laptop |
| **Thin client + box** | **Orca** | Browser console tab + Orca IDE client | `fleetd`, `fabd`, agents, proxies | About 1,000–1,800 MiB (Orca client) + 30–70 MiB (console tab) | Full Orca IDE features, account usage bars, and tab groups |
| **Laptop only** | **tmux** | `fleetd`, `fabd`, agents, tmux, console tab | — | Fleet + Fab + agents + tmux on one machine | Offline or single-machine work with minimum overhead |
| **Laptop only** | **herdr** | `fleetd`, `fabd`, agents, herdr, console tab | — | Fleet + Fab + agents + herdr on one machine | Single-machine work with herdr workspaces |
| **Laptop only** | **Orca** | `fleetd`, `fabd`, agents, Orca, console tab | — | Fleet + Fab + agents + ~1,800 MiB (Orca) on one machine | Single-machine work with 32 GB+ RAM |

### Measuring memory honestly (PSS, not summed RSS)

Electron apps (Orca) and Chromium browsers share memory pages across many processes. Summing `RSS` across processes counts those shared pages once per process—often 2× to 2.5× higher than real physical RAM use. Fleet measures **proportional set size (PSS)** from `/proc/<pid>/smaps_rollup` on Linux, which divides each shared page evenly across the processes that map it.

On a 24 GB Linux laptop connected as a thin client to an always-on box, a read-only PSS breakdown separates what is Fleet's from everything else:

- **Fleet processes on the thin client:** `0 MiB` PSS (zero `fleetd` or `fabd` processes).
- **One Fleet console tab (fresh):** about `28 MiB` PSS for the tab renderer (`~69 MiB` across all isolated headless renderer processes; about `325 MiB` if summed by RSS), budgeted at `120 MiB` fresh and `180 MiB` after one hour open.
- **Orca IDE client (when used):** about `965–1,770 MiB` PSS across its processes depending on open tabs (about `1,500–2,640 MiB` if summed by RSS).
- **Browser tabs that are not Fleet (named apart):** often `5,000–7,100+ MiB` PSS across dozens of tabs (often `12,000–15,000+ MiB` if summed by RSS).
- **Desktop and OS services (named apart):** about `2,900–3,000 MiB` PSS.

On the always-on box, `fleetd`, `fabd`, and any model proxies carry the server workload while coding agents run beside them. Keeping agents, builds, and daemons off the laptop keeps a 24 GB thin client responsive all day.

## Layout A: Laptop only

Use this when everything lives on one Linux or macOS machine.

1. Follow the [Quickstart](../README.md#quickstart) or [install guide](install.md) on your laptop to install Fleet, start `fleetd`, register a project, and run `fab init-local`.
2. Open the local console at `http://fleet-HOST.localhost:7433/` (using the exact address `fleetd` printed when it started). To sign in locally for writes, run `fleet door` and open the link it prints.
3. Choose your window host before spawning agents:

- **Orca (default).** Open Orca IDE and enable its `orca-ide` shell launcher. No setting change is needed. Find an agent's tab with `fleet seat where demo-claude`, then use the value after `orca handle` in place of `HANDLE` in `orca-ide terminal switch --terminal HANDLE`.
- **herdr.** Start herdr first, then tell Fleet to open agent panes there:

```sh
fleet settings set seats.pane_host herdr --because "I use herdr"
```

- **tmux.** Install tmux, then switch Fleet's window host:

```sh
fleet settings set seats.pane_host tmux --because "I use tmux"
```

Attach to an agent with `tmux attach -t seat-demo-claude` and detach with Ctrl-b then d.

4. Add and start an agent as in [section 5 of the install guide](install.md#5-add-an-agent), then check `fleet seat list`.

**Staying within RAM on a 16–24 GB laptop:** prefer `tmux` or `herdr` if an Electron IDE plus a heavy browser pushes you into swap, and keep concurrent active agents small on a single machine.

## Layout B: Thin client plus always-on box

Use this when an always-on Linux box (a workstation, home server, or desktop on your tailnet) runs Fleet and your agents, and you work from a lighter laptop.

### 1. Set up the always-on box

Run all Fleet and Fab commands on the always-on box—**do not install `fleetd` or `fabd` on the thin client**.

1. Install Fleet on the box (`sh install --service` on Linux so `fleetd` and `fabd` start at login; see the [install guide](install.md)), register your project, and run `fab init-local`.
2. Choose the window host that runs on the box:
   - **Orca:** default; keep Orca running on the box (or connect Orca from your thin client to the box over SSH/remote workspace).
   - **herdr:** start herdr on the box, then run:

```sh
fleet settings set seats.pane_host herdr --because "I use herdr on the box"
```

   - **tmux:** install tmux on the box, then run:

```sh
fleet settings set seats.pane_host tmux --because "I use tmux on the box"
```

3. Add and start an agent on the box as in [section 5 of the install guide](install.md#5-add-an-agent) (for example, `demo-claude`).
4. Confirm your seats and Fab nodes on the box:

```sh
fleet seat list
fab nodes
```

### 2. Expose the console to your thin client over Tailscale

Put both machines on the same [Tailscale](https://tailscale.com) network (see [More than one machine](more-machines.md#1-put-both-machines-on-tailscale)). Replace **A** with the box's `tailscale ip -4` address, **LAPTOP** with your thin client's `tailscale ip -4` address, and **YOU@EXAMPLE.COM** with your Tailscale login.

Run these on the always-on box:

```sh
fleet settings set console.tailnet_bind A --because "read the console from my thin client"
fleet settings set console.tailnet_peers LAPTOP --because "my thin client"
fleet settings set console.owner_logins YOU@EXAMPLE.COM --because "sign in from my personal devices"
```

Check `console.worker_devices` so your personal laptop is **not** listed there—any device listed in `console.worker_devices` is blocked from owner sign-in:

```sh
fleet settings get console.worker_devices
```

Keep Fab worker machines and shared boxes in `console.worker_devices`, and enroll only personal devices via `console.owner_logins` or `console.owner_devices`. If a personal laptop was previously a Fab worker and is now retired or held, make sure its entry in `console.worker_devices` does not list the laptop's real Tailscale node ID (either remove the laptop from Fab's node inventory and `console.worker_devices`, or replace its node ID with a placeholder while it remains held in Fab so the unmapped-worker guard does not block sign-in).

Restart `fleetd` on the box (for a login service, `systemctl --user restart fleet-fleetd-current.service`).

For HTTPS (required by browsers if you use voice calls from a laptop or phone), generate a certificate with `tailscale cert <your tailnet name>`, set `console.tls_cert`, `console.tls_key`, and `console.tls` to `true` (optional port in `console.tls_port`), and restart `fleetd`. See [section 6 of More than one machine](more-machines.md#6-read-the-console-from-your-laptop) for every detail.

### 3. Connect from the thin client

Open one browser tab on your thin client to `http://A:7433/` (or `https://<tailnet name>:7443` when TLS is enabled). Open **On You** and press **Sign in on this device**.

Then connect to agent terminals with whichever window host you chose:

- **With tmux (lightest on the thin client):** open a plain terminal on your laptop and attach over SSH (replace `A` with the box's Tailscale address from step 2, or use your SSH host alias for the box):

```sh
ssh A -t 'tmux ls'
ssh A -t 'tmux attach -t seat-demo-claude'
```

Detach with Ctrl-b then d; the agent keeps running on the box while your laptop sleeps.

- **With herdr:** open a terminal on your laptop, SSH to the box, and attach to or manage your herdr panes on the box while using the browser console for chat, tasks, lanes, and questions.
- **With Orca:** open Orca on your thin client pointed at your box over SSH/remote workspace, and keep one browser tab open for the console. Keep unused browser tabs closed or suspended on a 24 GB laptop so Orca (~1.8 GiB PSS) plus the console tab have plenty of headroom.

### 4. Verify the thin client stays thin

On a Linux thin client, confirm that zero Fleet daemons are running locally:

```sh
pgrep -x 'fleetd|fabd' || echo "zero fleet daemons on thin client"
```

On the always-on box, confirm the console and seats are healthy:

```sh
fleet seat list
```

## Memory budgets as settings

Fleet stores explicit PSS memory budgets (in MiB) for both the thin client and the always-on box in the settings catalog. We compare each public release with these numbers before it goes out. The program that measures isn't in the download, so your own Fleet doesn't warn you when it goes over a budget.

| Setting | Side | Default (MiB PSS) | What it bounds |
|---|---|---|---|
| `memory.budget.thin_client_fleet_mb` | Thin client | `0` | Fleet server processes (`fleetd`, `fabd`) on the thin client—must stay zero |
| `memory.budget.console_tab_fresh_mb` | Thin client | `120` | One freshly opened Fleet console browser tab |
| `memory.budget.console_tab_1h_mb` | Thin client | `180` | One Fleet console browser tab after one hour open (catches DOM/SSE growth) |
| `memory.budget.thin_client_host_mb` | Thin client | `2048` | Advisory budget for the client window host (Orca, herdr, or tmux); `0` disables |
| `memory.budget.box_fleetd_mb` | Always-on box | `2500` | `fleetd` processes on the always-on box |
| `memory.budget.box_fabd_mb` | Always-on box | `2000` | `fabd` processes on the always-on box |
| `memory.budget.box_proxies_mb` | Always-on box | `640` | Local model proxy processes on the always-on box; `0` disables |
| `memory.budget.rise_warn_pct` | Both | `15` | Percent release-over-release PSS rise that triggers a rise notice |

Inspect or tune any budget on your box with `fleet settings`:

```sh
fleet settings get memory.budget.thin_client_fleet_mb
fleet settings get memory.budget.box_fleetd_mb
fleet settings set memory.budget.box_fleetd_mb 2500 --because "my box memory budget"
```

## Walk-through checklist for a fresh reader

If you are walking this guide for the first time:

1. **Laptop only (Orca, herdr, or tmux):** install Fleet, open `http://fleet-HOST.localhost:7433/`, set `seats.pane_host` when using `herdr` or `tmux`, confirm `fleet seat list` lists your seat, and attach to its window.
2. **Thin client plus always-on box (Orca, herdr, or tmux):** confirm zero `fleetd`/`fabd` processes on the thin client, open `http://A:7433/` (or HTTPS) from the thin client, sign in under **On You** via `console.owner_logins` (confirming the laptop is absent from `console.worker_devices`), attach to a seat on the box via Orca, herdr, or tmux, and read `memory.budget.thin_client_fleet_mb` and `memory.budget.box_fleetd_mb` with `fleet settings get`.
