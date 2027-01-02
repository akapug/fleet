# More machines for builds and tests

A Linux machine you can sign in to with `ssh` can run this project's builds and tests — a spare computer, a friend's, or one you rent by the hour — provided it meets Fab's checks (at least 8 GB of memory, 10 GB of free disk, SSH host keys, required tools, and working sandbox support; section 2 lists the requirements, and Fab refuses a machine that falls short before setting anything up). One command brings it in and one takes it out. [Which of your computers can do what](which-computer.md) helps you choose. You need Fleet installed and [Fab set up](install.md) on your own machine; on the other one Fab works in a folder of its own and [takes it away again](#4-take-it-out) at the end.

**A fresh machine usually needs one or two commands from its own administrator first.** One installs `bubblewrap` — though where the machine has `apt-get` and a plain login can make namespaces, Fab downloads the package and unpacks it into its own folder there instead, asking nothing. Some systems also need one that allows the sandbox jobs run in; that one ends with the machine's next restart and must then be given again. Section 2 has both, and says what the second one opens.

## 1. Try the login

```sh
ssh me@203.0.113.7
```

If that asks whether you trust the machine, answer it now. A password is fine, and so is a name from your ssh config. For another port, type `ssh -p PORT me@ADDRESS` here and give `--ssh me@ADDRESS:PORT` below. Fab goes straight to the address, so a login that hops through a third machine will not do.

**It is at a friend's, or behind another router?** Then nothing answers at its address from where you are. Put your computer and that one on one Tailscale network, as [the console page](other-computers.md#read-the-console-from-your-laptop) says in its first lines, and give the address `tailscale ip -4` prints there. Fab refuses a machine on Tailscale until Fleet is told which device it is (`console.worker_devices`); the refusal prints the line to run. If a login does not get through, `fab node add` says why and names the way on.

## 2. Bring it in

In your project's folder:

```sh
fab node add rented --ssh me@203.0.113.7 --project app --hours 4
```

`rented` is a name you choose (lowercase ASCII letters, digits and hyphens only, up to 40 bytes, not empty, not starting with a hyphen, and not `local`), and `app` is the project it may work for (`fleet projects list` names yours). Setup time depends on the connection and machine. `--idle 30` lets it go once nothing has run there for 30 minutes; with neither `--hours` nor `--idle` it stays until you take it out.

First the machine is only looked at, and you read what it is good for and which settings follow ([how it judges](which-computer.md)). It is set up when you answer `y`, or at once with `--yes`. It needs 8 GB of memory, 10 GB of free disk, a few common programs, and the right to make a sandbox for the jobs. If something is missing, nothing is set up there, and the answer says what to run on that machine as its administrator. On a fresh Ubuntu that is:

```text
sudo apt-get install -y bubblewrap
```

Run what it says there, then the same `fab node add` again. A newer Ubuntu is then ready. If yours still keeps the sandbox shut, the answer now names a second command:

```text
sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0
```

**What the second command opens:** every program of every login on that machine may then make *user namespaces*, without being root. Jobs need them for their sandbox. Ubuntu shuts them because holes in the kernel are often reached through them, so allow it on a machine that is there for jobs, not on one that also guards something else.

**It ends with the machine's next restart.** Where its `bubblewrap` is 0.10 or later, Fab then sends no job there, says so in `fab node status rented` and beside each job that waits for the machine, and names the command again; it goes on by itself within about two minutes of your running it. With an older one Fab does not notice: run the command again after each restart, or keep it as below. To keep it over restarts, put `kernel.apparmor_restrict_unprivileged_userns=0` in a file `/etc/sysctl.d/60-fab.conf` there. Both changes are yours and stay when the machine leaves Fab: `=1` in the same command, and deleting that file, takes it back.

What the project itself needs (a compiler, Node, a database) is yours to install, as on any machine; for Rust that is `rustup`, in the login you gave.

## 3. Use it

Fab now places jobs there when it is the best free machine. To see one run there:

```sh
fab test --host rented --strict "try it" -- sh -c 'hostname; nproc'
fab nodes
```

## 4. Take it out

```sh
fab node remove rented
```

It takes no new job, the running ones have 30 minutes to finish (`--now` does not wait) and are then moved to another machine (one that `--strict` holds to this one ends instead), and what Fab set up goes: its folders, its processes, its line in `authorized_keys`, and on a build machine [its swap setting](which-computer.md#how-long-the-drive-lasts). One empty folder can stay there, `~/.cache/fleet/fab-ask-overlay`. The command looks afterwards and lists what it removed and what it could not. The same happens by itself at the end of its hours. A machine that gives no answer for an hour is dropped, and `fab node status rented` then says what may still be on it.

Take it out before you give a rented machine back or delete it. Fab does not know who rents it to you: it never orders one, and never ends the rent.

## What the machine gets, and what it does not

- **It gets** the source and the input files of the jobs of the projects you named, their results, and one line in `authorized_keys`, for a key made for this machine alone. That line allows commands, but no terminal and no port forwarding. A command can do there whatever that login can, also reach other machines with keys the login holds. So give Fleet a login of its own there.
- **It does not get** a key, a token or a setting of yours, any other project's source, or a list of your machines. A job of another project is refused there, also when it asks for the machine by name. To let one in, take the machine out and name both: `--project app --project other`.
- **Whoever runs that machine can read all it gets**, and could change a result. Bring in a machine you trust with this project's source, and do not send it a job that needs a password.

## Send a job to a machine that has what it needs

Name a check in `"policy"` in `fabd.json`, then restart Fab. This one passes on a machine where `ffmpeg` is installed and the graphics device can be read and written:

```json
"policy": {"node.capability_probes": {"video": {"programs": ["ffmpeg"], "rw": ["/dev/dri/renderD128"]}}}
```

Then ask for it by name:

```sh
fab test --require probe=video -- ffmpeg -version
```

Use `programs` for a program name, `rw` for a path the job must read and write, and `present` for a path that must exist. Fab checks each machine regularly and runs the job only where every part passes. If no machine passes, Fab refuses the job and names the checks your machines do pass.

## Give one job a small computer of its own

A browser, `bwrap`, `unshare` or a package installer may not work inside a job's default sandbox: they need namespaces of their own or root. `fab test --require probe=own-kernel -- npx playwright test` runs the command in a small virtual machine instead: the same files, folder and user, its own Linux kernel, and it ends with the job. It gets as many processors as the job may use. Its memory follows the job's limits or, where there are none, half of what the computer has free, less a little that stays outside. It needs an x86-64 Linux with `/dev/kvm` that your account can open, and no root. Installed it before 0.1.12? Install it again: the earlier program opened what a command listened on to the whole computer and its networks. Install it once on each machine that should run such jobs, one machine alone included, from a [copy of the source](https://github.com/akapug/fleet), as the downloaded release does not hold this script: `scripts/own-kernel/build install /tmp/own-kernel-build` (it downloads about 350 MB of sources and needs Git, curl, `zstd`, `make`, a C compiler and Rust with the target `x86_64-unknown-linux-musl`). To be root in there, for a package installer, start it yourself: `fab test --require probe=own-kernel -- own-kernel -r -- apt-get install -y ./my.deb`; what root writes to the system folders is gone when the machine ends. A command that calls `own-kernel` later on, inside Fab's machine, has its own kernel already: it runs in place and says so. Where it asks for root (`-r`) or no network (`-n`) that the outer machine does not give, it ends at once and says what to write; start such a job with `own-kernel` as its first word. The job's own folder is the real one. A program in the machine calls out over the network of the job, even from a network namespace it makes itself, and what it listens on stays in the machine: no program outside it, no other job and no other computer reaches it, and over UDP it hears only those it has sent to; with `own-kernel -n -- CMD` it has none, and the networks it makes are its own. This is for a program that needs its own sandbox. It is no wall against a hostile job: the machine wraps the job's command, and the job around it could open `/dev/kvm` itself. On another computer the default sandbox hides `/dev/kvm` from a job that has no use for it by its command and did not ask for `kvm`, `probe=own-kernel` or `probe=kvm-qemu`; a check of your own that lists `/dev/kvm` does not open it. This does not hold for jobs on the computer Fleet runs on.

A Playwright test needs no small machine. `fab test --require browser=chromium_headless_shell-1217 -- npx playwright test` places the job on a computer where that build of the browser is installed; the number is the one in Playwright's "Executable doesn't exist" path. The job uses the installed build and installs nothing: take `playwright install` out of the command and leave `PLAYWRIGHT_BROWSERS_PATH` unset.
