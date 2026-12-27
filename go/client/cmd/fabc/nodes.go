// The node verbs: `fab NODE ...`, `fab maint`, `fab book`, `fab gc`, `fab wake`.
// fabd holds every rule; this file parses a command line and prints the answer
// in the old CLI's words where they still say what happens.
package main

import (
	"errors"
	"fmt"
	"os"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// A node verb blocks for what its node takes; fabd's node.gc_timeout_s and
// node.wake_wait_s end the work first, so these only end a dead connection.
const (
	gcCallTimeout   = 35 * time.Minute
	wakeCallTimeout = 10 * time.Minute
)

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
  fab gate|ci|derive --help                          native execution and history; no legacy receipt upgrades
  fab modules|testset|compose --help                 immutable source inspection, not qualification
  fab cell --help                                  explicitly configured optional a2a transport

` + jobFlags

// jobFlags closes fab --help and each job verb's own page.
const jobFlags = `job flags:
  --repo DIR --ref REF --tree SHA     the snapshot, and a check that it is this tree
                                      with no --ref the folder goes as it stands: fab names the files git does not track
  --send FILE                         such a file stays when its name reads as a secret's (.env, *.key) or it is on the
                                      never-track list; this sends it all the same; repeatable, from the repository's top
  --send-loose                        send the untracked files also when they are past fab.loose_files_max_mb together
  --patch FILE|-                      REF (else HEAD) plus this diff, one commit made with no checkout; --tree checks it
  --again JOB [-- COMMAND]            JOB's commit, tree and command again, held to the node that ran it
  --key K | --job-id K                a rerun with the same key is the same job
  --booking ID                        run this job on a booking's CPUs; FAB_BOOKING is the same for every job of the
                                      shell, and --booking over it. Only the booking's holder may name it
  --executor EXECUTOR                 the executor the job runs under, beside --host and --role
  --kind KIND                         the job's kind, as fabd calls it: CARGO_BUILD, BUILD, LAND and the rest
  --suite NAME                        the suite the job runs, named on the submission
  --no-answer-reuse                   never answer this job from a stored observation (job.fabtest_trial's arm b)
  --supersede-key KEY                 the key a rerun supersedes; computed from repo, command, ref and lane when absent
  --cores N|MIN:MAX|auto|all [--exact WHY] --cores-max N --cores-exact N --memory-gb G --scratch-gb G --wall-min M
                                      N is the useful most: fabd starts it on what is free, from a least it sets per job
                                      class (fab.cores_min_share); MIN:MAX names the least; --exact WHY: exactly N, WHY recorded
  --require KIND=VALUE --min-core-speed DECIMAL   what the job needs: capability goes here, never in --host;
                                      FAB_REQUIRE=KIND=VALUE[,KIND=VALUE] adds to it, for every job of the shell
  --host NODE [--strict WHY]          a PREFERENCE, NOT A PIN: past node.pin_patience_s (60 s) on a full node it runs
                                      on the best node that fits, and the job's placement_note says "ran on X, not
                                      NODE"; a recipe that needs NODE (a node cache,
                                      timing, hardware A/B) says --host NODE --strict WHY, the one form that holds it
                                      (fab NODE VERB is a wish too: placement.verb_pin_is_preference); the WHY is
                                      recorded; fab NODE VERB --fallback is this preference
  --exclude-host NODE[,NODE]          never run there, however long it waits; repeatable, and FAB_EXCLUDE_HOSTS says the
                                      same; the job's reason names it. FAB_AVOID_HOSTS is the wish: it yields after
                                      node.pin_patience_s when no other node fits
  --compiler-use none|rust --isolated-home --open-home
  --docker                            the node's docker socket for this job; needs the grant job.docker on the repo;
                                      a job gets it only this way, unless its project sets fab.docker_requires_ask false
                                      a browser (Chromium) started in an ordinary job ends at once: its own sandbox needs
                                      user namespaces; --require probe=own-kernel runs the command in a small machine that has them
  --isolated-network none             no network of its own (private network and pid namespaces), whatever the
                                      node's job.sandbox_network; the job reads FAB_JOB_NETWORK and FAB_JOB_PID
  --isolated-limits BYTES TASKS CPU_PERCENT   finite native job-unit limits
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
  --input-follow-outside              a link that leaves PATH goes as the file it names (refused otherwise)
  --detach --json --quiet --project P --fabd-repo R --client-root DIR
      a detached background job still in line after 60 min (dispatch.overtaken_after_min) is cancelled once its
      commit lands on main or its lane's newer head holds it; --no-supersede keeps it
  --cancel-on-exit                     bounded caller: TERM/INT cancels the job (push budget, timeout N fab test)
      a job goes on waiting without its client; once it runs, it is ended after client.lost_grace_s seconds
      without a client; --detach keeps it always. fab job wait JOB re-follows, fab job cancel JOB cancels
      client.keep_on_loss defaults on; client.kept_wall_ms bounds an otherwise unbounded retained job (24h default)
  --priority CLASS | --p0 | --research   one priority option; fabd's configured class order
  --serves NAME=VALUE                   repeatable: what the job serves (seat session lane pass sha land_base land_head);
      seat, session and lane default from FLEET_CHAT_NAME, CLAUDE_CODE_SESSION_ID and the checkout's branch
  --quiet-node                          a timing job: start only on a node whose load per thread is within
      placement.timing_max_load_per_thread, waiting up to placement.timing_patience_s for one
Accepted so a command line moves over: --slots --independent-of-key.
Not served, and refused by name before anything runs: --secret --state --volume --role --isolated-toolchain --steps
  --only --control --cache-results --rerun-since --focus --plan --push-qualification-json.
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
		"test": "usage: fab test [job flags] [NAME|FILE... | -- COMMAND...]\nfab test: run COMMAND on a node as a test job; with no COMMAND, the project's own test suite.\n" +
			"  fab test NAME|FILE...   run these tests from any folder of a checkout: a test's name, `module::`, `Class.test`\n" +
			"  or a test file (Rust, Go, Python, shell). fab finds the crate, package and runner; a name that runs 0 tests FAILS.\n",
		"build": "usage: fab build [job flags] [cargo build flags] [-- COMMAND...]\nfab build: run COMMAND on a node as a build job; without COMMAND, cargo build plus remaining arguments.\n",
		"run":   "usage: fab run [job flags] -- COMMAND...\nfab run: run COMMAND on a node, as a build job (fab build is the same verb).\n",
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

// bookErr is answerErr for `fab book`: a refusal is said as that verb's own line.
func bookErr(err error) int {
	if code, said := fabd.SaidUnchanged(err); said {
		return code
	}
	var refused *fabd.Refused
	if errors.As(err, &refused) {
		errf("fab book: %s", refused.Detail)
		return fabd.ExitRefused
	}
	return answerErr(err)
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
// that may move, as --host is (placement.verb_pin_is_preference, its default; false makes it a hard pin). The caller's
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

func hoursLeft(until, moment int64) string {
	left := until - moment
	return fmt.Sprintf("%dh%02dm", left/3600, left%3600/60)
}

func whenSaid(epoch int64) string {
	return time.Unix(epoch, 0).UTC().Format("Mon 15:04Z")
}

func holdRows(binding *fabd.Binding) ([]any, []any, int64, error) {
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "node.holds", Fields: map[string]any{}}, "")
	if err != nil {
		return nil, nil, 0, err
	}
	holds, _ := reply["holds"].([]any)
	displaced, _ := reply["displaced"].([]any)
	return holds, displaced, fabd.NumInt(reply["read_at"]), nil
}

func cmdMaint(argv []string) int {
	prefix, guarded, argv, err := take(argv, "--if-reason-prefix")
	if err != nil {
		return die(err.Error())
	}
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) == 0 {
		if guarded {
			return die("maint: --if-reason-prefix requires a set or clear mutation")
		}
		holds, _, moment, err := holdRows(binding)
		if err != nil {
			return answerErr(err)
		}
		for _, one := range holds {
			row, _ := one.(map[string]any)
			reason := fabd.Str(row["reason"])
			if reason == "" {
				reason = "(none)"
			}
			const maintNoEnd int64 = 253_402_300_799 // node_drain::NO_END_S
			expiry := "unknown"
			value, present := row["until"]
			until := fabd.NumInt(value)
			switch {
			case (present && value == nil) || until == maintNoEnd:
				expiry = "indefinite"
			case until > 0 && moment > 0:
				expiry = hoursLeft(until, moment)
			}
			fmt.Printf("MAINT %-10s expires in %s  reason: %s\n", fabd.Str(row["node"]), expiry, reason)
		}
		if len(holds) == 0 {
			fmt.Println("no nodes under maintenance")
		}
		// The reboot lines under the holds; a fabd from before `fab maint reboot` has none to give, and the list stands.
		lines, _ := rebootLines(binding)
		for _, line := range lines {
			fmt.Println(line)
		}
		return 0
	}
	switch argv[0] {
	case "reboot":
		if guarded {
			return die("--if-reason-prefix applies only to maintenance set or clear")
		}
		return cmdMaintReboot(binding, argv[1:])
	case "share", "ask", "deny", "sync", "started":
		if guarded {
			return die("--if-reason-prefix applies only to maintenance set or clear")
		}
		return cmdMaintenance(binding, argv)
	}
	const use = "usage: fab maint HOST [set] HOURS [reason] | HOST clear | clear HOST [--if-reason-prefix P]"
	if i := slices.IndexFunc(argv, func(w string) bool { return strings.HasPrefix(w, "--") }); i >= 0 && (i < 2 || argv[1] == "set" && i < 3) {
		return die("unknown flag " + argv[i] + " for 'fab maint'; it takes --if-reason-prefix (" + use + ")")
	}
	fields := map[string]any{}
	if guarded {
		fields["if_reason_prefix"] = prefix
	}
	if by := caller(); len(by) > 0 {
		fields["from"] = by
	}
	if argv[0] == "clear" || (len(argv) > 1 && argv[1] == "clear") {
		if len(argv) != 2 {
			return die(use)
		}
		host := argv[0]
		if host == "clear" {
			host = argv[1]
		}
		fields["node"], fields["hours"] = host, 0
		if _, err := fabd.Call(binding, proto.Request{Op: "admin.node.hold", Fields: fields}, "", 0); err != nil {
			return answerErr(err)
		}
		fmt.Printf("maintenance cleared for %s\n", host)
		return 0
	}
	host, rest := argv[0], argv[1:]
	if len(rest) > 0 && rest[0] == "set" {
		rest = rest[1:]
	}
	if len(rest) == 0 {
		return die(use)
	}
	hours, herr := strconv.Atoi(rest[0])
	if herr != nil || hours < 1 {
		errf("HOURS must be a positive integer; to end a window early: fab maint %s clear (%s)", host, use)
		return fabd.ExitRefused
	}
	reason := strings.Join(rest[1:], " ")
	if reason == "" {
		reason = "intentional (operator)"
	}
	if reason == "book" || strings.HasPrefix(reason, "book:") || strings.HasPrefix(reason, "book ") {
		return die("maint: a reason starting with 'book' is a booking's; fab book " + host + " --hours " + rest[0])
	}
	fields["node"], fields["hours"], fields["reason"] = host, hours, reason
	reply, err := fabd.Call(binding, proto.Request{Op: "admin.node.hold", Fields: fields}, "", 0)
	if err != nil {
		return answerErr(err)
	}
	fmt.Printf("maintenance set: %s for %dh (until %s)\n", host, hours, time.Unix(fabd.NumInt(reply["until"]), 0).Format("Mon Jan  2 03:04:05 PM MST 2006"))
	fmt.Println("scope: fabd's placement: new jobs go elsewhere, one pinned here waits, a running job stays")
	fmt.Printf("mark the start when its run begins: fab maint started %s\n", host)
	return 0
}

const rebootUse = "usage: fab maint reboot [HOST --when-idle [--reason R] | HOST cancel]"

func rebootLines(binding *fabd.Binding) ([]string, error) {
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "node.reboot", Fields: map[string]any{"action": "status"}}, "")
	if err != nil {
		return nil, err
	}
	rows, _ := reply["nodes"].([]any)
	lines := make([]string, 0, len(rows))
	for _, one := range rows {
		row, _ := one.(map[string]any)
		lines = append(lines, fmt.Sprintf("REBOOT %-10s %s", fabd.Str(row["node"]), fabd.Str(row["line"])))
	}
	return lines, nil
}

// cmdMaintReboot: `fab maint reboot` lists; HOST --when-idle [--reason R] asks a reboot when it is convenient; HOST cancel.
func cmdMaintReboot(binding *fabd.Binding, argv []string) int {
	reason, _, argv, err := take(argv, "--reason")
	if err != nil {
		return die(err.Error())
	}
	whenIdle := slices.Contains(argv, "--when-idle")
	argv = slices.DeleteFunc(argv, func(w string) bool { return w == "--when-idle" })
	if len(argv) == 0 {
		lines, err := rebootLines(binding)
		if err != nil {
			return answerErr(err)
		}
		if len(lines) == 0 {
			fmt.Println("no node is read for reboots (node.reboot_auto, node.reboot_report)")
		}
		for _, line := range lines {
			fmt.Println(line)
		}
		return 0
	}
	if len(argv) == 2 && argv[1] == "cancel" && !whenIdle {
		if _, err := fabd.Call(binding, proto.Request{Op: "node.reboot", Fields: map[string]any{"action": "cancel", "node": argv[0]}}, "", 0); err != nil {
			return answerErr(err)
		}
		fmt.Printf("REBOOT %s request cancelled\n", argv[0])
		return 0
	}
	if len(argv) != 1 || !whenIdle || strings.HasPrefix(argv[0], "-") {
		return die(rebootUse)
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.reboot", Fields: map[string]any{"action": "request", "node": argv[0], "reason": reason}}, "", 0)
	if err != nil {
		return answerErr(err)
	}
	line := ""
	rows, _ := reply["nodes"].([]any)
	for _, one := range rows {
		if row, _ := one.(map[string]any); fabd.Str(row["node"]) == argv[0] {
			line = ": " + fabd.Str(row["line"])
		}
	}
	fmt.Printf("REBOOT %s requested when idle%s\n", argv[0], line)
	return 0
}

func bookLine(node string, until, moment int64, book map[string]any) string {
	purpose := fabd.Str(book["purpose"])
	if purpose != "" {
		purpose = "  purpose: " + purpose
	}
	shape := ""
	if cores := fabd.NumInt(book["cores"]); cores > 0 {
		shape = fmt.Sprintf(" cores=%d", cores)
	}
	if gb := fabd.NumInt(book["mem_gb"]); gb > 0 {
		shape += fmt.Sprintf(" mem=%dGB", gb)
	}
	if fabd.NumInt(book["started"]) > 0 {
		shape += " started"
	}
	return fmt.Sprintf("BOOKED %-10s %-8s holder=%s until %s (in %s) prio=%s book=%s%s%s", node, fabd.Str(book["state"]), fabd.Str(book["holder"]),
		whenSaid(until), hoursLeft(until, moment), fabd.PyStr(book["prio"]), fabd.Str(book["id"]), shape, purpose)
}

func bookList(binding *fabd.Binding, argv []string, use string) int {
	hostsOnly := len(argv) > 1 && argv[1] == "--hosts"
	if len(argv) > 2 || (len(argv) == 2 && !hostsOnly) {
		return die(use)
	}
	holds, displaced, moment, err := holdRows(binding)
	if err != nil {
		return answerErr(err)
	}
	said := false
	for _, one := range holds {
		row, _ := one.(map[string]any)
		book, ok := row["book"].(map[string]any)
		if !ok {
			continue
		}
		said = true
		if hostsOnly {
			fmt.Println(fabd.Str(row["node"]))
		} else {
			fmt.Println(bookLine(fabd.Str(row["node"]), fabd.NumInt(row["until"]), moment, book))
		}
	}
	if hostsOnly {
		return 0
	}
	for _, one := range displaced {
		row, _ := one.(map[string]any)
		book, _ := row["book"].(map[string]any)
		node := fabd.Str(row["node"])
		said = true
		fmt.Printf("DISPLACED %-7s %-8s holder=%s book=%s: back when %s's current record ends, unless that is after %s\n", node,
			fabd.Str(book["state"]), fabd.Str(book["holder"]), fabd.Str(book["id"]), node, whenSaid(fabd.NumInt(row["until"])))
	}
	if !said {
		fmt.Println("no nodes booked")
	}
	return 0
}

func cmdBook(argv []string) int {
	const use = "usage: fab book HOST --hours N --cores N [--fixed] [--mem-gb N] [--prio P] [--purpose 'cards=C,C TEXT'] [--holder NAME] [--started] | fab book HOST --hours N --whole WHY [--start now|drained] [--started] ... | fab book HOST end|started [--id B | --holder NAME] | fab book HOST touch [--id B | --holder NAME] --why TEXT | fab book [list [--hosts]]"
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) == 0 || argv[0] == "list" {
		return bookList(binding, argv, use)
	}
	if strings.HasPrefix(argv[0], "-") {
		return die("fab book: name the node first (" + use + ")")
	}
	host := argv[0]
	fields := map[string]any{"node": host}
	if len(argv) > 1 && (argv[1] == "end" || argv[1] == "started" || argv[1] == "touch") {
		// Which of the node's bookings: --id B, or its holder's name. With neither, fabd takes the caller's own or refuses.
		for _, name := range []string{"id", "holder"} {
			value, _, left, err := take(argv[2:], "--"+name)
			if err != nil {
				return die(err.Error())
			}
			if value != "" {
				fields[name] = value
			}
			argv = append(append([]string{}, argv[:2]...), left...)
		}
	}
	if len(argv) > 1 && argv[1] == "end" {
		if len(argv) != 2 {
			return die("fab book: end takes only --id B or --holder NAME (" + use + ")")
		}
		fields["action"] = "end"
		reply, err := fabd.Call(binding, proto.Request{Op: "node.book", Fields: fields}, "", 0)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		if fabd.Truthy(reply["displaced"]) {
			fmt.Printf("fab book: %s's displaced booking of %s (book=%s) ended; the record on %s now is not a booking and stays\n", fabd.Str(book["holder"]), host, fabd.Str(book["id"]), host)
		} else {
			fmt.Printf("fab book: %s's booking of %s (book=%s) ended; %s takes new placement again\n", fabd.Str(book["holder"]), host, fabd.Str(book["id"]), host)
		}
		return 0
	}
	if len(argv) > 1 && argv[1] == "started" {
		// The booked run now uses the node: an unstarted booking that shows no work on the node is released
		// after placement_health.hold_without_work_grace_s; a started one never is.
		if len(argv) != 2 {
			return die("fab book: started takes only --id B or --holder NAME (" + use + ")")
		}
		fields["action"] = "started"
		reply, err := fabd.Call(binding, proto.Request{Op: "node.book", Fields: fields}, "", 0)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		fmt.Printf("fab book: %s's booking of %s (book=%s) marked started; fab no longer releases it as a hold without work\n", fabd.Str(book["holder"]), host, fabd.Str(book["id"]))
		fixedCoresSaid(host, book)
		return 0
	}
	if len(argv) > 1 && argv[1] == "touch" {
		why, _, rest, err := take(argv[2:], "--why")
		if err != nil || len(rest) > 0 {
			return die("fab book: touch takes only --why, --id B or --holder NAME (" + use + ")")
		}
		if strings.TrimSpace(why) == "" {
			return die("fab book: touch needs --why, what uses " + host + " outside fab: fab book " + host + " touch --why 'model refill over nc'")
		}
		fields["action"], fields["why"] = "touch", why
		reply, err := fabd.Call(binding, proto.Request{Op: "node.book", Fields: fields}, "", 0)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		fmt.Printf("fab book: %s touched for %s (book=%s, %s until %s)\n", host, fabd.Str(book["holder"]), fabd.Str(book["id"]), fabd.Str(book["state"]), whenSaid(fabd.NumInt(reply["until"])))
		return 0
	}
	return bookSet(binding, host, argv[1:], use)
}

// fixedCoresSaid names the CPUs a started --fixed booking holds: its holder's work runs outside fab, so it pins itself.
func fixedCoresSaid(host string, book map[string]any) {
	if cpus := fabd.Str(book["fixed_cpus"]); cpus != "" {
		fmt.Printf("  FIXED: no fab job runs on CPUs %s of %s until the booking ends; pin your run to them: taskset -c %s CMD\n", cpus, host, cpus)
	}
}

func bookSet(binding *fabd.Binding, host string, rest []string, use string) int {
	fields := map[string]any{"node": host, "action": "set"}
	var hoursText, prioText, coresText, memText string
	for name, into := range map[string]*string{"--hours": &hoursText, "--prio": &prioText, "--cores": &coresText, "--mem-gb": &memText} {
		value, _, left, err := take(rest, name)
		if err != nil {
			return die(err.Error())
		}
		*into, rest = value, left
	}
	for _, name := range []string{"start", "purpose", "holder", "whole"} {
		value, _, left, err := take(rest, "--"+name)
		if err != nil {
			return die(err.Error())
		}
		rest = left
		if value != "" {
			fields[name] = value
		}
	}
	// --started: the run begins with the booking (work outside fab, over ssh): fabd marks it started at creation, so
	// placement_health's hold_without_work never releases it and no second "fab book HOST started" is needed.
	started := false
	for i, word := range rest {
		if word == "--started" {
			started, rest = true, append(append([]string{}, rest[:i]...), rest[i+1:]...)
			break
		}
	}
	if started {
		fields["started"] = true
	}
	for i, word := range rest {
		if word == "--fixed" {
			fields["fixed"], rest = true, append(append([]string{}, rest[:i]...), rest[i+1:]...)
			break
		}
	}
	if len(rest) > 0 {
		return die("fab book: one node at a time, no other words (" + use + ")")
	}
	hours, herr := strconv.Atoi(hoursText)
	if herr != nil || hours < 1 {
		errf("fab book: --hours must be a whole number of hours (got '%s'): fab book %s --hours 4", hoursText, host)
		return fabd.ExitRefused
	}
	prio := 0
	if prioText != "" {
		if prio, herr = strconv.Atoi(prioText); herr != nil {
			return die("fab book: --prio must be a whole number (got '" + prioText + "')")
		}
	}
	fields["hours"], fields["prio"] = hours, prio
	if coresText != "" {
		cores, cerr := strconv.Atoi(coresText)
		if cerr != nil || cores < 1 {
			return die("fab book: --cores must be a whole number of cores from 1 (got '" + coresText + "')")
		}
		fields["cores"] = cores
	}
	if memText != "" {
		gb, merr := strconv.Atoi(memText)
		if merr != nil || gb < 1 {
			return die("fab book: --mem-gb must be a whole number of GiB from 1 (got '" + memText + "')")
		}
		fields["mem_gb"] = gb
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.book", Fields: fields}, "", 0)
	if err != nil {
		return bookErr(err)
	}
	book, _ := reply["book"].(map[string]any)
	state := fabd.Str(book["state"])
	fmt.Printf("fab book: %s booked for %s, %dh at prio %d (book=%s), %s\n", host, fabd.Str(book["holder"]), hours, prio, fabd.Str(book["id"]), state)
	if started {
		fmt.Printf("  marked started: fab never releases it as a hold without work\n")
	}
	cores, gb := fabd.NumInt(book["cores"]), fabd.NumInt(book["mem_gb"])
	if cores > 0 {
		if fields["fixed"] == true {
			fmt.Printf("  %d cores of %s leave fab's placement from now on; the rest of %s takes work\n", cores, host, host)
		} else {
			fmt.Printf("  %d cores of %s are yours when you need them; idle ones are lent to waiting jobs (--fixed keeps them empty, for timing runs)\n", cores, host)
		}
	}
	fixedCoresSaid(host, book)
	if fields["fixed"] == true && !started {
		fmt.Printf("  FIXED from its start: fab lends them while they idle until you say fab book %s started --id %s, which names the CPUs\n", host, fabd.Str(book["id"]))
	}
	if gb > 0 {
		if fields["fixed"] == true {
			fmt.Printf("  %d GiB of %s's memory leave fab's placement from now on: it counts free memory as at most its RAM less them\n", gb, host)
		} else {
			fmt.Printf("  %d GiB of %s's memory are a hold on its free headroom: fab counts free memory as at most its RAM less them\n", gb, host)
		}
	}
	booking, _ := reply["booking"].(map[string]any)
	cardsOnly, _ := booking["cards_only"].(bool)
	if cardsOnly {
		fmt.Println("  cards only: no CPU or memory reserved; Fab can still place jobs here")
	}
	if cores > 0 || gb > 0 || cardsOnly {
		if cores > 0 {
			fmt.Printf("  running jobs stay, and the cores they free are not given out again past the booking\n")
		} else {
			fmt.Printf("  running jobs stay\n")
		}
		fmt.Printf("  ACTIVE now, until %s\n", whenSaid(fabd.NumInt(reply["until"])))
		fmt.Printf("  end it early: fab book %s end\n", host)
		return 0
	}
	fmt.Printf("  new placement on %s is refused from now on (DRAINING and ACTIVE both block it)\n", host)
	if !started {
		fmt.Printf("  until its run starts, fab warns its holder and maker when the node shows no work for it, then releases it; mark the start: fab book %s started --id %s (or book with --started)\n", host, fabd.Str(book["id"]))
	}
	jobs, _ := reply["jobs"].([]any)
	if len(jobs) == 0 {
		fmt.Printf("  running on %s now: no fab job\n", host)
	} else {
		fmt.Printf("  running on %s now (fab book never kills a job):\n", host)
		for _, job := range jobs {
			fmt.Printf("    %s\n", fabd.Str(job))
		}
	}
	fmt.Printf("  jobs queued on %s: a movable one is placed elsewhere, a pinned one waits out the booking\n", host)
	if state == "ACTIVE" {
		fmt.Printf("  ACTIVE now, until %s\n", whenSaid(fabd.NumInt(reply["until"])))
	} else {
		fmt.Printf("  ACTIVE once %s runs no fab job, and the %dh count from then; still busy at %s, the booking ends\n", host, hours, whenSaid(fabd.NumInt(reply["drain_until"])))
	}
	fmt.Printf("  end it early: fab book %s end\n", host)
	return 0
}

func cmdGc(argv []string) int {
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) == 0 || len(argv) > 2 {
		return die("fab gc needs a host: fab gc <host> [days=7]. fab nodes lists them")
	}
	fields := map[string]any{"node": argv[0]}
	if len(argv) == 2 {
		days, derr := strconv.Atoi(argv[1])
		if derr != nil || days < 0 {
			return die("fab gc: days must be a whole number (got '" + argv[1] + "')")
		}
		fields["days"] = days
	}
	if os.Getenv("FAB_GC_DRY") == "1" {
		fields["dry"] = true
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "node.gc", Fields: fields}, "", gcCallTimeout)
	if err != nil {
		return answerErr(err)
	}
	fmt.Print(fabd.Str(reply["report"]))
	return int(fabd.NumInt(reply["exit_code"]))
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
