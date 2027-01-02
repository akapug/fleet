// The node verbs `fab NODE ...`, `fab wake` and `fab want`; `fab maint`, `fab book` and `fab gc` are cmd/fabclient's.
// fabd holds every rule; this file parses a command line and prints the answer
// in the old CLI's words where they still say what happens.
package main

import (
	"errors"
	"fmt"
	"os"
	"slices"
	"strconv"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// A wake blocks for what its node takes; fabd's node.wake_wait_s ends the work
// first, so this only ends a dead connection.
const wakeCallTimeout = 10 * time.Minute

const helpText = `fab: run a test or any command on a node, in a git checkout's tree, through fabd.

  fab test|build|run [flags] [-- COMMAND...]      a job, placed by fabd
  fab jest|vitest [flags] [-- ARGS...]            the same job, JS deps installed, runner's own flags
  fab js [flags] SCRIPT [-- ARGS...]              the same, a package.json script via the repo's own pm
  fab NODE|ROLE [test|build|run] [flags] -- COMMAND...   the same, on NODE when it has room: a wish that may
                                                  move, as --host is (--strict WHY holds it there); a ROLE runs on a node of it
  fab maint|node|book|gc|wake|sleep|down|up|want NODE    a verb that acts on a node is bound to the one it names
  fab job get|wait|log|list|cancel|resize|artifacts ...  one job (fab job --help)
  fab status|tail|capacity|config|whoami
  fab maint [HOST [set] HOURS [reason] | HOST clear | clear HOST] [--if-reason-prefix P]
  fab maint reboot [HOST --when-idle [--reason R] | HOST cancel]
  fab node add NAME --ssh USER@ADDRESS[:PORT] --project P [--hours N] [--idle MINUTES]
                           any Linux machine ssh reaches takes this project's jobs for a time (fab node add --help)
  fab node remove NODE     take it out again, or drop the record of a node fab no longer has
  fab node list [--json]   the read-only node table, the same as fab nodes (fab node --help)
  fab node drain|maintain|return|status NODE   take a node out of fab for hardware work and put it back (fab node --help)
                          each node's reboot state; a reboot when the node is idle and its window, booking and lock allow
  fab book [list [--hosts]] | HOST --hours N --cores N [--mem-gb N] [--prio P] [--purpose 'cards=C,C TEXT'] [--holder NAME]
           | HOST --hours N --whole WHY [--start now|drained] ... | HOST end | HOST touch --why TEXT
                          a research window books its cards and N cores; the whole node takes --whole WHY
  fab gc HOST [DAYS] [--own-connection]   a node's old refs, logs, results and idle targets; FAB_GC_DRY=1 says what it would do
                         --own-connection uses a private gateway connection, never a shared master; it does not make GC dry
  fab wake HOST           power a node on and wait for ssh
  fab want LABEL CORES    outside work waits for CORES free cores (0 withdraws); a LABEL naming a node keeps CORES of its
                          claim capacity from every new fab job (running ones finish) until withdrawn or it lapses
                          node.demand_ttl_s (600 s) after its last send (send it again to keep it; fab book for hours);
                          fabd wakes a sleeping auto-wake node for it
  fab agreement publish --file FILE               the signed record a land reads
  fab ci|derive --help                               native execution and history; no legacy receipt upgrades
  fab modules|testset|compose --help                 immutable source inspection, not qualification
  fab cell --help                                  explicitly configured optional a2a transport

` + jobFlags

// jobFlags closes fab --help and each job verb's own page.
const jobFlags = `job flags:
  --repo DIR --ref REF --tree SHA     the snapshot, and a check that it is this tree
                                      with no --ref the folder goes as it stands: fab names the files git does not track
  --send FILE                         such a file stays when its name reads as a secret's (.env, *.key) or it is on the
                                      never-track list; this sends it all the same; repeatable, from the repository's top
  --send-loose                        send the untracked files also when they are past 1024 MiB together
  --patch FILE|-                      REF (else HEAD) plus this diff, one commit made with no checkout; --tree checks it
  --again JOB [-- COMMAND]            JOB's commit, tree and command again, held to the node that ran it
  --key K | --job-id K                a rerun with the same key is the same job
  --booking ID                        run this job on a booking's CPUs; FAB_BOOKING is the same for every job of the
                                      shell, and --booking over it. The job runs on the booking's node, or
                                      waits for it. A seat's booking matches the seat the job declares; a
                                      login's, any seat of it
  --executor EXECUTOR                 the executor the job runs under, beside --host and --role
  --kind KIND                         the job's kind, as fabd calls it: CARGO_BUILD, BUILD, LAND and the rest
  --suite NAME                        the suite the job runs, named on the submission
  --no-answer-reuse                   never answer this job from a stored observation (job.fabtest_trial's arm b)
  --supersede-key KEY                 the key a rerun supersedes; computed from repo, command, ref and lane when absent
  --cores N|MIN:MAX|auto|all [--exact WHY] --cores-max N --cores-exact N --memory-gb G --scratch-gb G --wall-min M
                                      N is the useful most: fabd starts it on what is free, from a least it sets per job
                                      class (fab.cores_min_share); MIN:MAX names the least; --exact WHY: exactly N, WHY recorded
                                      a share to plan with, not a limit: idle cores are used beyond it, also with
                                      --cores-max and --cores-exact; to time at N cores use taskset
  --require KIND=VALUE --min-core-speed DECIMAL   what the job needs: capability goes here, never in --host;
                                      FAB_REQUIRE=KIND=VALUE[,KIND=VALUE] adds to it, for every job of the shell
  --host NODE [--strict WHY]          a PREFERENCE, NOT A PIN: past node.pin_patience_s on a full node it runs
                                      (fab settings get node.pin_patience_s)
                                      on the best node that fits, and the job's placement_note says "ran on X, not
                                      NODE"; a recipe that needs NODE (a node cache,
                                      timing, hardware A/B) says --host NODE --strict WHY, the one form that holds it
                                      (fab NODE VERB is a wish too); the WHY is
                                      recorded; fab NODE VERB --fallback is this preference
  --exclude-host NODE[,NODE]          never run there, however long it waits; repeatable, and FAB_EXCLUDE_HOSTS says the
                                      same; the job's reason names it. FAB_AVOID_HOSTS is the wish: it yields after
                                      node.pin_patience_s when no other node fits
  --compiler-use none|rust --isolated-home --open-home
  --docker                            the node's docker socket for this job; needs the grant job.docker on the repo;
                                      a job gets it only this way, unless its project sets fab.docker_requires_ask false
                                      a browser (Chromium) started in an ordinary job ends at once: its own sandbox needs
                                      user namespaces; --require probe=own-kernel runs the command in a small machine that has them
                                      (there bwrap --unshare-net does not cut the internet: test a network wall with
                                      -- own-kernel -n -- CMD, and start what must not be reached inside CMD)
                                      a Playwright test needs none: --require browser=chromium_headless_shell-1217 places the
                                      job where that build is installed (the number is in Playwright's "Executable doesn't
                                      exist" path); the job uses it and installs nothing
  --require probe=quiet-sync          the job's fsync and sync return at once and write nothing (a whole project:
                                      ci.quiet_sync true); not for a job that tests saving. Default: real saves
  --isolated-network none             no network of its own (private network and pid namespaces), whatever the
                                      node's job.sandbox_network; the job reads FAB_JOB_NETWORK and FAB_JOB_PID
  --isolated-sockets fleet-unittest-v1         historical source-owned FOURarg socket handoff
  --hub-port PORT                            attached caller-loopback forwarding; repeatable, no --detach
  --gate-authority HOST --gate-request-key SHA256 --gate-expected-tree TREE --gate-identity-json JSON
  --gate-queue-s S --gate-execution-s S --gate-label TEXT --gate-class ordinary|shadow|land-authority
      gate dispatch requires --detach; its returned generation fences cancellation
  --fab-source | --fab-source-repo DIR --fab-source-commit SHA --fab-source-tree TREE
      independent source checkout, verified by the native supervisor before argv
  --input PATH --artifact SELECTOR    data for the job, and result files back; a link inside PATH stays a link
                                      PATH is files beside the checkout, read at $FAB_INPUT_DIR; the job still builds
                                      --repo (or this folder), never PATH
  --input-follow-outside              a link that leaves PATH goes as the file it names (refused otherwise);
                                      it sends ONE FILE, never a link to a directory: copy it in (cp -al DIR COPY)
                                      and pass the copy
  --detach --json --quiet --project P --fabd-repo R --client-root DIR
      a detached background job still in line after 60 min is cancelled once its
      commit lands on main or its lane's newer head holds it; --no-supersede keeps it
  --cancel-on-exit                     bounded caller: TERM/INT cancels the job (push budget, timeout N fab test)
      a job goes on waiting without its client; once it runs, it is ended after 30 minutes
      without a client; --detach keeps it always; its stdout's first line carries the job (fab: id=JOB ...; with --json a JSON object there). For a script take just that line: pipe stdout through sed -n 1p. fab job wait JOB re-follows, fab job cancel JOB cancels
      such a job with no --wall is bounded at 24 h
  --priority CLASS | --p0 | --research   one priority option; fabd's configured class order
  --serves NAME=VALUE                   repeatable: what the job serves (seat session lane pass sha land_base land_head);
      seat, session and lane default from FLEET_CHAT_NAME, CLAUDE_CODE_SESSION_ID and the checkout's branch
  --quiet-node                          a timing job: start only on a node whose load per thread is within
      placement.timing_max_load_per_thread, waiting up to placement.timing_patience_s for one
Accepted so a command line moves over: --slots --independent-of-key.
Not served, and refused by name before anything runs: --secret --state --volume --role --isolated-toolchain --steps
  --only --focus --plan --push-qualification-json --isolated-limits.
What bounds a job instead, read from the engine, not guessed: a job that names no cores grows to at most
  16 cores; one job's memory is held under the node's job_memory_gb_max (capabilities.light);
  a job's task count is held under job.tasks_max (the per-job cgroup pids.max ceiling; 0 is no bound). Nothing
  bounds a job's task count beyond that ceiling, so --isolated-limits' TASKS ask has no served counterpart.
`

// jobTree is what every job verb needs, said where its help starts: a job is a command at a commit, so a folder that is no git
// checkout is refused before anything is sent (naive r11 #4: "any command" read as needing no repo).
const jobTree = `Every job runs in a git checkout's tree: fab ships the commit of the checkout this folder is in, or of --repo DIR
(--ref REF picks another commit there), to fabd, and the node runs the command in that tree. A job always names its
commit, so outside a checkout fab refuses and sends nothing; any checkout will do, for a command
that reads none of its files.
`

// verbHelp is one job verb's own page: what it runs, what it needs, and the flags.
func verbHelp(verb string) string {
	what := map[string]string{
		"test": "usage: fab test [job flags] [NAME|FILE... | -- <cmd> [args]]\nfab test: run <cmd> on a node as a test job; it needs test names or a <cmd>.\n" +
			"  fab test NAME|FILE...   run these tests from any folder of a checkout: a test's name, `module::`, `Class.test`\n" +
			"  or a test file (Rust, Go, Python, shell). fab finds the crate, package and runner; a name that runs 0 tests FAILS.\n",
		"build": "usage: fab build [job flags] [cargo build flags] [-- <cmd> [args]]\nfab build: run <cmd> on a node as a build job; without one, cargo build plus remaining arguments.\n",
		"run":   "usage: fab run [job flags] -- <cmd> [args]\nfab run: run <cmd> on a node, as a build job (fab build is the same verb).\n",
	}[verb]
	if what == "" {
		return helpText
	}
	what += "The command's output prints whole when the job ends, not as it runs: fab job log JOB --offset 0 --follow streams it.\n"
	return what + "\n" + jobTree + "\nThe same job, other spellings: fab test|build|run, fab NODE|ROLE test|build|run (NODE is\n" +
		"a wish that may move, as --host is; --strict WHY holds it there); fab --help lists every verb.\n\n" + jobFlags
}

func wantsHelp(argv []string) bool {
	if i := slices.Index(argv, "--"); i >= 0 {
		argv = argv[:i]
	}
	return slices.Contains(argv, "--help") || slices.Contains(argv, "-h")
}

// nodeBinding also serves whoami: --own-connection changes only this call's
// gateway, using the existing NoMux path rather than probing or retiring a master.
func nodeBinding(argv *[]string) (*fabd.Binding, error) {
	clientRoot, _, rest, err := take(*argv, "--client-root")
	if err != nil {
		return nil, err
	}
	project, _, rest, err := take(rest, "--project")
	if err != nil {
		return nil, err
	}
	ownConnection, rest := flag(rest, "--own-connection")
	*argv = rest
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return nil, err
	}
	if project != "" {
		binding.Project = project
	}
	if ownConnection && binding.Gateway != nil {
		door := *binding.Gateway
		door.NoMux = true
		binding.Gateway = &door
	}
	return binding, nil
}

// answerErr prints a node verb's failure and names its exit code.
func answerErr(err error) int {
	if code, said := fabd.SaidUnchanged(err); said {
		return code
	}
	var refused *fabd.Refused
	if errors.As(err, &refused) {
		if refused.Code == "HOLD_NOT_YOURS" {
			fmt.Fprintf(os.Stderr, "fab maint: %s; unchanged\n", refused.Detail)
			return 3
		}
		errf("REFUSED %s", refused.Error())
		return fabd.ExitRefused
	}
	var un *fabd.Unreachable
	if errors.As(err, &un) {
		errf("no answer from fabd: %s", un.Error())
		return fabd.ExitUnknown
	}
	return die(err.Error())
}

// cmdPin is `fab WORD [test|build|run] [flags] [-- CMD]`. fabd says whether WORD is
// a node or a role before any snapshot is made, so a typo costs nothing.
func cmdPin(word string, argv []string) int {
	if len(argv) == 0 {
		return die("fab: unknown verb '" + word + "'. fab --help lists them; to run a command on a node: fab " + word + " -- COMMAND")
	}
	kind, rest := "TEST", argv
	jsVerb := ""
	switch rest[0] {
	case "test":
		rest = rest[1:]
	case "build":
		kind, rest = "CARGO_BUILD", rest[1:]
	case "run":
		kind, rest = "BUILD", rest[1:]
	case "jest", "vitest", "js":
		jsVerb, rest = rest[0], rest[1:]
	default:
		if nodeVerbs[rest[0]] == boundToNode {
			return die("fab: '" + word + " " + rest[0] + "': " + rest[0] + " acts on the node it names, so the node comes after it: fab " + rest[0] + " --help")
		}
		if !slices.Contains(rest, "--") {
			return die("fab: '" + word + " " + rest[0] + "': no such verb here. To run a command on a node: fab " + word + " -- " + rest[0] + " ...")
		}
	}
	peek := append([]string(nil), rest...)
	binding, err := nodeBinding(&peek)
	if err != nil {
		return die(err.Error())
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "node.pin", Fields: map[string]any{"word": word}}, "")
	if err != nil {
		return answerErr(err)
	}
	pinned := []string{"--role", word}
	if fabd.Str(reply["kind"]) == "host" {
		pinned = nodeVerbPin(word, rest)
	}
	if jsVerb != "" {
		return cmdJS(jsVerb, append(pinned, rest...))
	}
	return cmdTest(append(pinned, rest...), kind)
}

const nodeVerbWhy = "named node in the verb"

// nodeVerbPin is the placement `fab NODE VERB` asks: NODE, with nodeVerbWhy as its WHY, which fabd reads as a wish
// that may move, as --host is (VERB_PIN_WHY in fleetd-fab's engine.rs). The caller's
// own --strict WHY stands and holds the job, and its --fallback sends no --strict at all.
func nodeVerbPin(word string, rest []string) []string {
	flags := rest
	if i := slices.Index(rest, "--"); i >= 0 {
		flags = rest[:i]
	}
	if slices.Contains(flags, "--strict") || slices.Contains(flags, "--fallback") {
		return []string{"--host", word}
	}
	return []string{"--host", word, "--strict", nodeVerbWhy}
}

func cmdWake(argv []string) int {
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) != 1 {
		return die("usage: fab wake HOST")
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.wake", Fields: map[string]any{"node": argv[0]}}, "", wakeCallTimeout)
	if err != nil {
		return answerErr(err)
	}
	said, _ := reply["said"].([]any)
	for _, line := range said {
		fmt.Println(fabd.Str(line))
	}
	if !fabd.Truthy(reply["up"]) {
		return 1
	}
	return 0
}

// cmdWant is `fab want LABEL CORES`: work outside fab waits for CORES free
// cores; 0 withdraws. A LABEL naming a node holds: no new fab job there takes
// a core that would leave fewer than CORES of its claim capacity free, until
// the want is withdrawn or lapses node.demand_ttl_s after its last send. fabd's
// monitor wakes a sleeping auto-wake node once the want has waited that node's
// autowake_after_s with no awake node holding that many free cores.
func cmdWant(argv []string) int {
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) != 2 {
		return die("usage: fab want <label> <cores>  (work outside fab waits for <cores> free cores; send it again while it waits; 0 withdraws)")
	}
	cores, err := strconv.Atoi(argv[1])
	if err != nil || cores < 0 || strconv.Itoa(cores) != argv[1] {
		return die("fab want: cores must be a whole number (got '" + argv[1] + "')")
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.want", Fields: map[string]any{"label": argv[0], "cores": cores}}, "", wakeCallTimeout)
	if err != nil {
		return answerErr(err)
	}
	if cores == 0 {
		fmt.Printf("fab: want %s withdrawn\n", argv[0])
		return 0
	}
	ttl := fabd.NumInt(reply["ttl_s"])
	if host, _ := reply["host"].(string); host != "" {
		fmt.Printf("fab: want %s: %d cores held on %s, waiting %ds; no new fab job there takes a core that would leave fewer than %d of its claim capacity free (running jobs finish); it lapses %ds after its last send, so send it again while you need it, or `fab want %s 0` to release\n",
			argv[0], cores, host, int(fabd.NumInt(reply["waiting"])), cores, ttl, argv[0])
		return 0
	}
	fmt.Printf("fab: want %s: %d cores, waiting %ds; %s names no node, so it holds no cores: fabd wakes a sleeping auto-wake node for it once it has waited that node's autowake_after_s and no awake node has %d cores free; it lapses %ds after its last send\n",
		argv[0], cores, int(fabd.NumInt(reply["waiting"])), argv[0], cores, ttl)
	return 0
}
