# Fleet in one container

One command starts Fleet with a small team of agents, with no window, no systemd and no Orca. You need docker and a model server of your own
that speaks the OpenAI API and asks for no key.

    contrib/box/up http://HOST:PORT/v1

**The whole setup is one file, `setup.json`**: the versions, the tools, the way of working, the team, the settings with the reason of each,
and the room it needs. `up` builds the image from it and starts a box; two boxes built a month apart are the same. What needs more room
is named there with its size and is asked for: `up http://HOST:PORT/v1 --with "rust go"`. The agents are an ordinary user of the box.
The public copy does not hold the rules, roles and settings our own agents work by. From it `up` sets up Fleet, the team and the tools with
the settings Fleet ships, says "a plain box" while it builds, and `compare` below names what is missing. The agents work without it.
To see how a running box, or any computer with Fleet, differs from the file (it changes nothing):

    docker exec box box-setup compare box
    contrib/box/box-setup compare PROJECT

**The plain box**, with two agents and none of our tools and rules, is the same image with nothing asked for:

    docker build -t fleet-box contrib/box
    docker run --name box --memory 2g --cpus 2 -v box:/state -e BOX_MODEL_URL=http://HOST:PORT/v1 fleet-box

What you meet, in this order; the box says the same on the screen, with commands to copy:

1. **The model server is asked first**, for up to 30 s. If it does not answer, the box says so and ends with an error, and no agent
   starts. `localhost` in the address means the container, not your computer: give the computer's address.
2. **Without `-v box:/state` everything is lost with the container.** Chat, tasks, keys, agents and the project are in `/state`: a
   new container with the same volume goes on from there (`docker rm box`, then the same `docker run`).
   **Is a container slower?** Not on Linux, as long as the work lies in that volume, and the box puts all of it there: a message, a task and
   a write to the disk took the same time as on the bare computer, 2,000 small files too. On the container's own layer such files took a
   third longer. On a Mac, where docker runs in a small virtual computer, nobody has measured it.
3. **"Ready" comes within a minute, the first answer can take a minute or two.** Meanwhile you can watch an agent work:
   `docker exec -it box tmux attach -t seat-box-qwen` (leave with Ctrl-b, then d). Talk to it from a second terminal:

        docker exec box fleet chat post --room box '@box-qwen What is 17 times 3?'
        docker exec box fleet chat read --room box

4. **Two agents in one room can take the same work.** Begin each message with the `@name` of the one you mean.

## The tools agents use

The plain box has git, node, tmux and one agent program. A project names the tools it wants beside them:

    docker run --name box -e BOX_TOOLS="browser cv gh" ... fleet-box

They are fetched while the agents already work; these three were in after 54 s, the agents were ready after 10. The names are kept beside
the work, so a new container on the same folder fetches them again. `docker exec box box-tool` lists all that can be had and what is in;
`docker exec box box-tool NAME` adds one to a running box. To have them there at once, put them into the image:

    docker build -t fleet-box --build-arg TOOLS="browser claude codex cv gh" contrib/box

Measured recently on x86_64: the plain image has 2.1 GB; browser adds 805 MB, codex 416, agy 360, claude 311, orca 297, devin 280, grok 230,
gh 183, cv 171, pi 136, adb 132, proxy 86, tailscale 75, sccache 22. No tool brings a sign-in or a key: a person gives them inside the
box, and they stay in `/state`.

The browser runs as a user of its own, who can read nothing the agents keep to themselves. In a plain container Chromium's own wall
between a page and the machine cannot be built, so this user and the container are the wall. For pages nobody trusts that is too little.
In a box started with `no-new-privileges` nobody can become that user: there the browser runs as the agent, so keep every key outside such a box.

## Orca or herdr in place of tmux

One program holds the agents' windows. That is tmux, which costs almost nothing, Orca, for a box with 1 GB of memory to spare and
people who want to drop in and see everything, or herdr, a workspace of panes for agents:

    docker run --name box -e BOX_WINDOWS=orca -p 127.0.0.1:6768:6768 --memory 3g ... fleet-box
    docker exec box box-look

`box-look` prints a link for one browser on the computer that runs docker. Whoever opens it can do everything in the box; unused, it is
dead after five minutes. From another computer, reach that port through ssh or a private network, never openly.

The plain image fetches Orca or herdr at its start; `--build-arg TOOLS="orca"` puts it into the image. With herdr the look is a terminal
instead of a page:

    docker run --name box -e BOX_WINDOWS=herdr --memory 3g ... fleet-box
    docker exec box box-look            # prints the command: docker exec -it box herdr session attach default

A box that `up` started comes back by itself after a restart of the computer or a crash of docker; `docker stop box` keeps it down until
`docker start box`. One you started by hand does so after `docker update --restart unless-stopped box`. Ctrl-C stops the box, `docker start -a box` goes on. The agents come back by themselves after a kill, and so does one that dies alone;
`fleet seat stop NAME` and `fleet seat rest NAME` keep one down. 1 GB of memory carries two agents with no tests
and no browser beside them, the processor is what is tight: with a quarter of one it takes three to five minutes until it says Ready,
with two about one.

**A box in a shared room of another computer.** With `-e BOX_ROOM_URL=https://HOST` and a file with the one line
`Authorization: Bearer KEY` mounted at `/run/box/room.key`, Fleet opens one line out to that room (`chat.join_rooms`) and its agents
answer there under the names they have here; no port is opened here. One agent speaks for the box in such a room, the others
are its helpers; who wants two to talk with adds a second agent to the project. Where an agent shows no work on a question for 5 minutes (1 minute where its program does not run) the room hears once that it has not answered and why as far as Fleet knows; its answer still arrives later. Words somebody left unsent in an agent's input line hold a message up for 2 minutes (`seats.left_words_min`): then they are lifted out, the message goes in, and they stand there again; where Fleet cannot lift them the room hears that they are the reason. Whom that home lets may call them, and a member of the project there counts as one of yours, because this start named that room: no setting can say so ([security](../../docs/security.md)); `-e BOX_ROOM_CALLERS=github:mia,agent/ID` names the only ones who may. "Ready" then also means that the room let the box in; what
stands in the way is on the screen. The key goes into the box's vault, under `/state`: give each start a key of its own and end the
old one. A `BOX_MODEL_URL` under `https://HOST/projects/ID/`, with `ID` in `BOX_PROJECT_ID`, is the model that site keeps for the project: it is asked with this same
key, which OpenCode reads from a file in memory, and no other model server is given it.

**The project's GitHub repository, without a sign-in in the box.** When the site of the room can do it and knows the project
(`BOX_PROJECT_ID`), `box-wish` keeps the repository's code here as the branch `origin/github`, renewed every few minutes, and tells the
agents how a person's wish becomes a pull request: `box-wish base ID`, with the id of the person's message, gives them the code of the repository
that wish is for as the branch `wish/ID`, or says before any work why no pull request can come of it. They push that branch inside the box, and
that push hands the files to the site, which asks whose wish it was and opens a draft. The answer comes back in the push.
Without a repository the site's own words tell the agent to make a page here; `/opt/box/page.css` is the style they name for it.
What stands on `main` here from the box's own work is never overwritten. `fab test -- contrib/box/walk-wish` shows each step.

**A box whose agents do what strangers ask** reaches everything your computer reaches: your network, its other programs, the box beside
it. `box-fence` builds a wall around it, from outside: the internet and the addresses you name, nothing else of yours. Its head says how. `box-door` lets people look in all the same, their agents' windows, a shell and the app on port 3000, over a line the box opens itself to its host (`BOX_DOOR`); windows and shell need `TOOLS=terminal`. In a box with Orca the same line carries a person's own Orca app, whose link the site asks for and ends.
With Orca or herdr each agent has its tab there too; of Orca the words of its window, without colours. `walk-tabs` shows each step.
With herdr and Orca a window keeps its size, so a phone shows its left part only.
With `TOOLS=browser` they also see the web page an agent has open ("Agent's page"), live, and click and type in it; an agent waits for them with
`box-door ask "please sign in"`, which says so in the project's room. `walk-browser` shows each step.

**A box whose agents strangers direct** is closed: `up http://IP:PORT/v1 --name N --closed --room https://HOST KEYFILE --repo DIR
--prepare 'CMD' --project NAME` reaches that model server and nothing else (`box-fence --only`, docker's name server too). It speaks in that room through `box-door-key`,
a container beside it that holds the key and passes on only what a box may ask there: the agents can use the room and never see its key.
Take the box out of the room: `docker rm -f N-door`. Run the line again after a restart; `--repo` and `--prepare` act once.
If you stop that first run while it copies the repository or runs the command, the next run skips them and the project stays empty or half
prepared. Keep the volume and use a fresh `--name` to start over.
`up --closed` replaces only containers marked for that box. If either name is taken, choose another `--name` for a separate box.
To keep using the same volume after upgrading from an unmarked box, first check which containers are yours, stop them and rename them
(for example, `docker rename N N-old` and, if present, `docker rename N-door N-door-old`). Then run the original line again.
The disk space the volume and the box's own files take is not limited. `walk-fence` shows it.

**Where the tests run:** in the box, as jobs of Fab: `fab test -- COMMAND` in the project's folder, which is what the agents
are told to use. Give such a box 4 GB. Two agents then use about 1 GB, Fab's own server under 20 MB, and a test can have
what is left. A test that takes all the memory is stopped, the agents go on answering, and the test says so. One that asks
for more than is free (`fab test --memory-gb 16 -- COMMAND`) is not started. Both say what to do: let another machine of
your team run it ([more machines](../../docs/more-machines.md)), or let your code host run it. A test run here has no wall of its own around the box's files: it is the same as running it by hand in the box.

**What an agent reads in every request** is kept short, for it pays for it each time. `setup.json` names under `guide` the lines of our way of
working that speak of things a box does not have; the image is built without them, and the build stops at one that is no longer there. The
skills stand in the guide in one line each and load by name as ever. `fleet-box` switches off the tools of OpenCode that cannot work here:
its question to somebody at the window (nobody is there, and the agent would wait for ever), its web search (it asks at the window first
which service it may use), and its own sessions, worktrees and MCP resources. Reading a page by its address works, and so do helpers. What is to happen later or
every morning is set by the helper `schedule`, which alone reads the long description of that tool.

**Who may ask its agents for work:** besides you, whoever you let into the project, since no person's plan pays for a model server of your own. The box says so to
Fleet by the family (`seat.shared_families`), and not for a family or a model that a person signs in for (Claude, Codex, Gemini, Grok). It takes its
word back at a start with another model that is not its own; a server that passes on a plan under a name of its own is not seen, so take the word out
yourself there: `fleet settings set seat.shared_families --drop qwen` keeps it out for good.

**Another team than two builders** is one file, read at the first start: add `-v ./team.json:/team.json`. `team.json` in this folder is a
sample: one leads, one builds, one reads what the other built. Of a member only the role is needed; the box gives what is left out, and
says so when a member asks for a program or a model it does not have. `docker exec box box-team write box >team.json` writes the file of a
running team, and `docker exec box box-team apply /team.json box /state/box` brings a running one to the file: it adds and changes, and
takes nobody away. No sign-in, account or name of a person is ever in it. `box-team` runs on any computer with Fleet and node.

A hosted chat channel is not a finished connection: it is shown only against a stand-in on localhost (`channel-stand-in.mjs`).

`docker exec box cat /state/.fleet/_global/box.log` says more about the start. The names in `fleet-box` (BOX_PROJECT and the others) change
what starts. `walk` does all of this by itself and prints times and memory;
`walk-setup` does it for `up` and `setup.json`; `two-project-walk` walks an agent of one project landing a handed-off row of another (`fab test --wall-min 40 -- contrib/box/two-project-walk`); `in-machine` gives them a docker of their own on a fab node.

## Keep a copy outside the box

    contrib/box/pack save box /somewhere/safe          # the box runs on; one file is written there
    contrib/box/pack status box                        # when the last good pack was made
    contrib/box/pack open /somewhere/safe/FILE box2    # into a new, empty volume
    docker run -d --name box --memory 2g --cpus 2 -v box2:/state -e BOX_MODEL_URL=http://HOST:PORT/v1 fleet-box

A pack holds the talk in the rooms and the direct messages, the tasks, the store, the settings, the agents with their conversations and the
projects with every commit (a project whose commits hold one of the sign-ins below is left out, and said). Files you changed and did not commit are not in it, and `pack save` says how many there are.

**No sign-in is in a pack.** Every key, token and password of Fleet, Fab and the agent programs stays behind, and `pack save` prints the list.
Where one of their values also stands in the talk, a task or a setting, it is written as `****`. A secret of your own that Fleet does not know
(a password somebody typed into a room) is only found when it looks like a key. Keep a pack as private as the box.

A damaged or half file is refused and the target stays as it was; so is one that holds anything but plain files and folders of its own (a link,
a name that leads out of it), or more than 4 GB or 200,000 files. The tasks, open and finished, keep their numbers and comments where both
Fleets can do it: the new box's takes the old task list over (`fleetd moved-in`), and the old box's seals the list anew when a secret in it was
blanked (`fleetd blanked-book`). Else the open ones are filed again with new numbers, the finished ones are missing, and it says so. Make a pack on a timer (cron) if you want one every night.

**A Fleet that is installed on a Linux computer** is packed by the same command, with `--here` in place of the box:

    contrib/box/pack save --here /somewhere/safe       # Fleet runs on
    contrib/box/pack open FILE --here                  # on another computer with Fleet newly installed, or in a box: open FILE box2
    contrib/box/pack wake --here                       # there, once Fleet runs: its projects and its agents

It needs Node 22.13 or newer (`nodejs` of most systems), git, tar, zstd, and an installed Fleet 0.1.12 or newer; no docker and no sign-in. The command itself is in no
release of Fleet: bring this folder (`pack`, `box-pack.js`, `box-team`) along from a checkout.
Beside what a box's pack holds, it takes the one conversation of each Claude Code and Codex agent, and each project wherever it lies: one
outside your home lands in a folder of its name in the new home. Nothing else of your home is in it: not the agents' own settings, skills and
plugins, and not your own conversations. `open` goes only into a Fleet nobody has worked with, stopped; it overwrites nothing, says what to
sign in to, and leaves starting Fleet to you. In a box, an agent of a program the box does not have goes on under its name with the box's own model: it
has the room's talk, not its old conversation. A pack of a box opens in a box. `walk-here` tries all of this in made-up homes.

- The server of a new install may have run already: what it made for itself is set aside whole in `~/.fleet/before-pack-*`, never deleted, for Fleet takes an old task list over only where no server ran before.
- Fleet starts no Claude Code agent before a person has said yes to its folder: `wake --here` names who waits and how, and is run again after that.
