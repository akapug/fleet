# Which of your computers can do what

An old office PC, a big workstation nobody uses, a server you rent for an evening: each can do something for your agents. You do not have to know what. Fleet looks at the computer, says what it is good for, and sets it up when you say yes.

## Ask the computer

For one you can sign in to with `ssh`, from your project's folder ([what you need first](more-machines.md)):

```sh
fab node add old-pc --ssh me@192.0.2.10 --project app
```

It looks first and changes nothing. Then it says, in a few lines, what the computer is, what it is good for, which settings follow, any administrator commands, and the one cheap part that would help most. At an interactive terminal, it ends with one question. Answer `y` or `yes` and it is part of your Fleet; answer anything else and it is as it was (without a terminal, or with `--ssh -` or `--json`, it does not ask and only looks unless `--yes` is given). The look writes one small file to time the drive, and removes it.

**Several at once.** Give `--ssh` more than once, or a list, one computer a line:

```sh
printf 'old-pc me@192.0.2.10\nbig me@192.0.2.11\n' | fab node add --ssh - --project app --yes
```

Each has its own result, and one that fails does not stop the others.

**Your agent can do it.** `--json` answers in a form a program reads, and only looks. With `--yes` too it sets up first and prints the plan and results in that JSON after.

**The computer you sit at** is looked at when you run `fab init-local` for the first time (on Linux).

## The five things a computer can be

| It is good as | When | What it gets |
|---|---|---|
| **Home of Fleet and its agents** | It stays on, has 16 GB or more, and an SSD | Some memory and some processor threads stay free for you and the agents, whatever the tests do |
| **Build machine** | 8 GB or more, and nobody works at it | As many jobs as its memory and processor carry. From 128 GB of memory on, a folder in memory for its builds |
| **Light helper** | Somebody works at it | Small tests only, on half its threads at most, never on battery. They stop when that person needs the computer |
| **Local models** | A graphics card with 8 GB or more | Nothing is installed. From about 16 GB a card can serve a model for agents; with 8, a small one for speech or search |
| **Thin client** | Less than 8 GB | Nothing runs there. It is the screen: [Fleet's page in a browser and a terminal](thin-client-and-box.md) |

One computer can be more than one of these; the look says so.

## Three examples

**An old office PC: 4 cores, 16 GB, a turning hard drive.** Good for builds and tests, about two at once. The part that would help most is an SSD, because on a turning drive every job waits for the drive. With an SSD and 32 GB it is a solid build machine: one of ours is just that, and it runs tests all day.

**A server you rent for a few hours: 2 cores, 8 GB.** Good for one job at a time. Say when it should go: `--hours 4`, or `--idle 30` for half an hour without work. It then leaves Fab by itself. Fab does not end the rent; you do that where you rented it. If other customers share its processors, the look says how much of the time they take. You cannot add a part to it, so the look names the size to rent for more jobs at once.

**A big old workstation: 16 cores or more, 128 GB or more.** Good for many jobs at once, and often as the home of Fleet too. This is where a folder in memory pays: builds write there, and not on the drive.

## How long the drive lasts

Builds write a great deal, and an SSD takes only so much in its life. Where the drive tells how much of its life is used, the look reckons what is left at the rate since the computer was started: "Its drive lasts about 6 months at this rate". That is the maker's rating; many drives go on longer. The look also says when the builds lie on a file system inside a file (a partition of their own is better), when packages lie on another file system than the builds (then they are copied for each job, not linked), and when the computer has written much of its memory out to the drive.

**Memory that goes to the drive.** Linux keeps files it has read in memory, and when room gets short it may write programs' memory to the drive before it lets go of those files. One of our build machines wrote 1.08 TB that way in a day, with 96 GB free. So a build machine that has swap on a drive, a `vm.swappiness` of 60, and no `/etc/sysctl.d/90-fab-build-swap.conf` yet is told to let go of the files first: `vm.swappiness` goes from 60 to 10 in that file. The look says so before your yes; `fab node remove` takes the file away when it still has administrator rights (otherwise it prints the command for you) and puts 60 back if the value is still 10. Any other starting value stays, and so does the setting of a computer somebody works at.

A SATA drive tells its wear only to `root`: `sudo smartctl -A /dev/sda`. A virtual machine does not know its real drive, so nothing is said there.

## The folder in memory

It is 32 or 40 GB for Rust builds. A computer with very much memory, about 300 GB or more, gets its whole work folder in memory, up to half of all it has; that needs the administrator rights below at the moment of your yes. The rules leave out a computer that somebody works at, one that is short of memory at that moment, and one whose jobs or other programs need the memory. When the folder for Rust builds is full, builds go on the drive.

**A power cut or a restart empties it.** Only what can be built or fetched again lies there; never the only copy of anything. After a restart the folder itself is gone too, and jobs use the drive until it is made again.

Making it takes administrator rights, and so does the swap setting above. If you signed in as `root`, or your login is in the `sudo`, `wheel`, or `admin` group and may use `sudo` without a password, your yes runs the command; in normal output the plan shows it to you first (with `--json --yes`, setup runs before the JSON is printed). If a command fails, setup notes it and goes on without that step. Otherwise neither is done: you get the command, and can give it there now or later.

## Where the numbers come from

They come from six machines of ours, from 4 to 64 cores, and what 18,506 jobs did there in 30 hours. They fit builds and tests like ours, and Fab corrects them with what it measures of yours.

| Rule | Why |
|---|---|
| A tenth of the memory stays free, 8 GB at most; 3 GB at least where a person works | What Fab keeps free anyway |
| 6 GB for a job Fab has not measured | Nine in ten of our jobs took 5.7 GB or less, half of them 1.7 GB |
| Two threads for a job | Three in four of our jobs used 1.8 or less |
| 1.6 GB for each core stays for the jobs, beside a folder in memory | What all jobs held together, 95 minutes in a hundred, on the machine with 64 cores. The other five held 3.25 GB, and that much stays before the whole work folder goes into memory |
| A quarter of the memory for that folder, 40 GB at most, none under 32 | On a machine with 251 GB, 40 GB was enough. With 80, jobs waited for memory. One Rust build may grow to 24 GB |
| One thread in 24 stays free, four at most | What we had arrived at by hand on five of the six |

One look cannot see the busiest hour of a computer. The rules count what runs there now one and a half times, and give no folder in memory to a computer that is writing memory out to its drive while they look.
