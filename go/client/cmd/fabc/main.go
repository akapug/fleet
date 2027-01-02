// `fabc settings <tail>` is the exception that proves the domain split:
// fab's settings verbs are fleetd's (the settings domain owner serves
// BOTH products), so this one verb dials fleetd's socket with the caller's
// seat key and forwards the tail to settings.cli_read/cli_write with
// product "fab" — the same op fleetc's nested `settings` verb uses for
// fleet. out[] prints on stdout, err[] on stderr, and the exit code is
// the old `fab settings` CLI's own rc.
package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"

	"github.com/akapug/fleet/client/cmd/fabclient"
	"github.com/akapug/fleet/client/internal/byname"
	"github.com/akapug/fleet/client/internal/commandhelp"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/ownkey"
	_ "github.com/akapug/fleet/client/internal/procs" // size this short-lived process before main
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

func main() {
	ownkey.Take(ownkey.Cgroup, os.Args[1:]) // an agent's own key, before any verb reads FLEETD_KEY_FILE
	os.Exit(run(os.Args[1:]))
}

func run(argv []string) int {
	if len(argv) == 0 {
		usage()
		return fabd.ExitRefused
	}
	if len(argv) == 1 && argv[0] == "--help-catalog" {
		json.NewEncoder(os.Stdout).Encode(parserHelpPages())
		return 0
	}
	if len(argv) == 2 && argv[0] == fabd.WaitCarrierVerb {
		return fabclient.Run(argv)
	}
	if argv[0] == "--help" || argv[0] == "-h" || argv[0] == "help" {
		fmt.Print(helpText)
		return 0
	}
	verb, known := verbs[argv[0]]
	if !known && len(argv) > 1 && !strings.HasPrefix(argv[0], "-") {
		verb, known = fabVerb{help: asked(helpText), run: func(rest []string) int { return cmdPin(argv[0], rest) }}, true
	}
	if !known {
		usage()
		return fabd.ExitRefused
	}
	// Help is decided here, before any verb runs: no verb parses help itself, so none can act on it.
	if verb.help != nil {
		if page, ok := verb.help(argv[1:]); ok {
			// job is command-only: help cannot bless a word absent from its
			// own grammar. A real leaf still owns all following job/flag data.
			if argv[0] == "job" && len(argv) > 1 && argv[1] != "help" && !strings.HasPrefix(argv[1], "-") &&
				!slices.Contains(helpSubjects("job", page), "job "+argv[1]) {
				if want, ok := jobWordNamesVerb(argv[1]); ok {
					return jobWordRefusal(argv[2:], want)
				}
				fmt.Fprintf(os.Stderr, "fab job: unknown command %q; fab job --help lists its verbs. Nothing changed.\n", argv[1])
				return fabd.ExitRefused
			}
			fmt.Print(commandhelp.Render(page))
			return 0
		}
	}
	return verb.run(argv[1:])
}

// fabVerb is one row of fabc's one dispatch table: the page a help ask prints, and the verb. help is nil only for a
// verb whose service owns its usage (settings: fleetd's settings dispatch answers help before any write).
type fabVerb struct {
	help func(args []string) (string, bool)
	run  func(args []string) int
}

// asksHelp: `--help` or `-h` before any `--`, or `help` as the first word. A word after `--` is the job's own.
func asksHelp(args []string) bool {
	return wantsHelp(args) || len(args) > 0 && args[0] == "help"
}

// asked answers every help ask with one page.
func asked(page string) func([]string) (string, bool) {
	return func(args []string) (string, bool) { return page, asksHelp(args) }
}

// readHelp is task's and work's: a bare leaf help word reads the local usage; any other shape (a selector, a verb this
// client does not read) goes to the canonical fleetd reader, whose dispatch answers help before it reads.
func readHelp(domain string) func([]string) (string, bool) {
	return func(args []string) (string, bool) {
		if domain == "task" && len(args) == 2 && slices.Contains(taskVerbs, args[0]) &&
			(args[1] == "--help" || args[1] == "-h" || args[1] == "help") {
			verb := args[0]
			if seg := taskVerbSegment(verb); seg != "" {
				return "usage: fab task " + seg + "\nexample: " + taskVerbExamples[verb] + "\n", true
			}
			// No segment found: fall through to the whole page, as today.
		}
		help := args
		if len(args) == 2 && supportedReadVerb(domain, args[0]) {
			help = args[1:]
		}
		ok := len(help) == 1 && (help[0] == "--help" || help[0] == "-h" || help[0] == "help")
		return readUsage(domain) + "\n", ok && readUsage(domain) != ""
	}
}

const (
	configUsage = "usage: fab config [get] [--project P] [--client-root DIR]\n" +
		"       fab config set SECTION.KEY VALUE [--until 30m|2h|1d|INSTANT] [--base-revision N] [--key K] [--project P] [--client-root DIR]\n" +
		"       fab config set --file FILE [--base-revision N] [--key K] [--project P] [--client-root DIR]\n" +
		"fab config: this project's fabd config, read, or written one setting at a time or whole. VALUE null clears a setting; --until ends it by itself.\n" +
		"       fab config set writes this project's document alone; a setting of the whole service is fab settings set KEY VALUE --because TEXT\n" +
		"       the fleet's own settings are not here: fleet settings get KEY\n" +
		"example: fab config get\n"
	statusUsage = "usage: fab status [HOST] [JOB] [--job ID] [--live] [--history | --limit [N]] [--json] [--project P] [--client-root DIR]\n" +
		"       fab status --waits [--window-min M] [--until EPOCH|RFC3339] [--project P] [--json] [--client-root DIR]\n" +
		"       fab status --pass-overs [--job ID] [--window-min M] [--project P] [--json] [--client-root DIR]\n" +
		"fab status: the jobs fabd holds for this project, the nodes they run on, and each project's share of the pool.\n" +
		"fab status --waits: every job you may read submitted in the last M minutes (fabd's read.waits_window_s by default), with\n" +
		"its submitted, started and finished times, priority, submitter and node, and its queue wait p50/p95 by priority.\n" +
		"fab status --pass-overs: why jobs waited since fabd started: the minutes each placement rule kept jobs off each node.\n" +
		"example: fab status --limit 20\n"
	capacityUsage  = "usage: fab capacity [HOST...] [--json] [--meter] [--check] [--project P] [--client-root DIR]\nfab capacity: live probes, running load, queue and claimed/used resource meter. --meter: compact view; --check: exit 2 RED, 3 UNKNOWN, 0 OK.\n" + capacityLegend + "\nexample: fab capacity --meter\n"
	whoamiUsage    = "usage: fab whoami [--client-root DIR] [--own-connection]\nfab whoami: the fleet and principal this binding authenticates as, from fabd's own answer.\n--own-connection uses a private gateway connection, never a shared master.\n"
	agreementUsage = "usage: fab agreement publish --file FILE [--project P --fabd-repo R]\n"
	inputUsage     = "usage: fab input drop <sha256> [--project P] [--repo ID] [--host H] [--json] [--client-root DIR]\nfab input drop: end one kept input immediately on the hub and reachable nodes (refused while a live job holds it).\nexample: fab input drop 3b1f...e2 --dry-run\n"
	trunkUsage     = "usage: fab trunk declare --ref refs/heads/BRANCH [--apply] [--base-revision N] [--key KEY]\n"
	prUsage        = "usage: fleet pr open HEAD --base BASE --tip SHA --title TITLE | reviews NUMBER | merge NUMBER --tip SHA\n"
)

// verbs is fabc's dispatch table, the one place a verb is found and its help answered. A new verb is a row here, and the
// help walk (TestEveryVerbsHelpIsInert) reaches it with no other change.
var verbs map[string]fabVerb

func init() {
	verbs = map[string]fabVerb{
		"ci":             {help: asked(ciUsage), run: cmdCI},
		"derive":         {help: asked(deriveUsage), run: cmdDerive},
		"cell":           {help: asked(cellUsage), run: cmdCell},
		"modules":        {help: asked(modulesUsage), run: func(a []string) int { return cmdInspect("modules", a) }},
		"testset":        {help: asked(testsetUsage), run: func(a []string) int { return cmdInspect("testset", a) }},
		"compose":        {help: asked(composeUsage), run: func(a []string) int { return cmdInspect("compose", a) }},
		"test":           {help: asked(verbHelp("test")), run: func(a []string) int { return keptOr(cmdTest, "test", a, "TEST") }},
		"build":          {help: asked(verbHelp("build")), run: func(a []string) int { return keptOr(cmdTest, "build", a, "CARGO_BUILD") }},
		"run":            {help: asked(verbHelp("run")), run: func(a []string) int { return keptOr(cmdTest, "run", a, "BUILD") }},
		"jest":           {help: asked(helpText), run: func(a []string) int { return cmdJS("jest", a) }},
		"vitest":         {help: asked(helpText), run: func(a []string) int { return cmdJS("vitest", a) }},
		"js":             {help: asked(helpText), run: func(a []string) int { return cmdJS("js", a) }},
		"maint":          {help: asked(helpText), run: func(a []string) int { return fabclient.Run(append([]string{"maint"}, a...)) }},
		"node":           {help: nodeHelp, run: cmdNode},
		"book":           {help: asked(helpText), run: func(a []string) int { return fabclient.Run(append([]string{"book"}, a...)) }},
		"gc":             {help: asked(helpText), run: func(a []string) int { return fabclient.Run(append([]string{"gc"}, a...)) }},
		"input":          {help: asked(inputUsage), run: func(a []string) int { return fabclient.Run(append([]string{"input"}, a...)) }},
		"wake":           {help: asked(helpText), run: cmdWake},
		"sleep":          {help: asked(helpText), run: func(a []string) int { return cmdPower("sleep", a) }},
		"down":           {help: asked(helpText), run: func(a []string) int { return cmdPower("down", a) }},
		"up":             {help: asked(helpText), run: func(a []string) int { return cmdPower("up", a) }},
		"want":           {help: asked(helpText), run: cmdWant},
		"job":            {help: asked(jobHelp + "\n"), run: cmdJob},
		"kill":           {help: asked(jobHelp + "\n"), run: func(a []string) int { return cmdOldForm("kill", a) }},
		"artifacts":      {help: asked(jobHelp + "\n"), run: func(a []string) int { return cmdOldForm("artifacts", a) }},
		"nodes":          {help: asked(nodesUsage), run: cmdNodes},
		"trunk":          {help: asked(trunkUsage), run: func(a []string) int { return cmdWorkflow("trunk", a) }},
		"pr":             {help: asked(prUsage), run: func(a []string) int { return cmdWorkflow("pr", a) }},
		"config":         {help: asked(configUsage), run: cmdConfig},
		"catalog":        {help: asked(catalogUsage), run: cmdCatalog},
		"storage-matrix": {help: asked("usage: fab storage-matrix [--measure] [--json]\n"), run: cmdStorageMatrix},
		"scratch":        {help: asked("usage: fab scratch small|big|durable [--name N]\n       fab scratch restore PATH [--force]\n       fab scratch evicted [--session S] [--json]\nRestore preserves the archive and uncertain recovery candidates; reclamation retains its current writer.\n"), run: cmdScratch},
		"release":        {help: asked("usage: fab release daily | follow [status] | proofs [--json | --ask SHA] | export <sha> [--repo PATH] [--to BARE_REPO] [--check] [--json] | door <subcommand>\nfab release daily prepares the next public release and never publishes it. fab release follow reads where a release is proved. Status is read only. Never publishes or activates.\n"), run: cmdRelease},
		"mirror":         {help: asked("usage: fab mirror ensure [--repo R [--json]|--all] | status [--repo R] [--probe] [--json] | timer\n"), run: cmdMirror},
		"src":            {help: asked("usage: fab src [--repo R] diff|show|blame|log|cat|ls <args>\n"), run: cmdSource},
		"status":         {help: asked(statusUsage), run: cmdStatus},
		"tail":           {help: asked(logHelpText), run: cmdTail},
		"log":            {help: asked(logHelpText), run: cmdTail},
		"logs":           {help: asked(logHelpText), run: cmdTail},
		"capacity":       {help: asked(capacityUsage), run: cmdCapacity},
		"whoami":         {help: asked(whoamiUsage), run: cmdWhoami},
		"task":           {help: readHelp("task"), run: func(a []string) int { return cmdRead("task", a) }},
		"work":           {help: readHelp("work"), run: cmdWork},
		"settings":       {run: cmdSettings},
		"land":           {help: asked(landHelp() + "\n"), run: cmdLand},
		"agreement":      {help: asked(agreementUsage), run: cmdAgreement},
	}
	for name, verb := range verbs {
		if verb.help != nil {
			if page, _ := verb.help([]string{"--help"}); page == helpText {
				verb.help = asked(scopedSharedHelp(name))
				verbs[name] = verb
			}
		}
	}
}

func usage() {
	fmt.Fprintln(os.Stderr, "usage: fabc test|build|run|jest|vitest|js|NODE|land|agreement|job|kill|artifacts|nodes|config|status|tail|log|logs|capacity|maint|book|gc|input|disk|wake|want|whoami|settings|task|work <tail> ...; fabc --help")
}

// ------------------------------------------------------------- argv parsing
//
// _take/_flag from client.py, verbatim: "--name value" pairs are scanned
// and removed anywhere in argv (never --name=value), last wins for
// singles, every occurrence collected for --require; _flag removes ONE
// occurrence. A flag with no following value is a usage error (exit 1).
// Whatever is left over is each command's own problem — cmd_test refuses
// it, cmd_job and cmd_config ignore it, as the Python does.

// take removes every "--name value" pair and returns the last value.
// found=false means the flag never appeared (Python's None).
func take(argv []string, name string) (value string, found bool, rest []string, err error) {
	rest = make([]string, 0, len(argv))
	for i := 0; i < len(argv); i++ {
		if argv[i] == name {
			if i+1 >= len(argv) {
				return "", false, nil, errors.New("fab: " + name + " needs a value")
			}
			value = argv[i+1]
			found = true
			i++
			continue
		}
		rest = append(rest, argv[i])
	}
	return value, found, rest, nil
}

func expandEquals(argv []string, names ...string) []string {
	out := make([]string, 0, len(argv))
	for _, word := range argv {
		name, value, hasValue := strings.Cut(word, "=")
		if hasValue && slices.Contains(names, name) {
			out = append(out, name, value)
			continue
		}
		out = append(out, word)
	}
	return out
}

// takeAll collects every "--name value" pair, in order (--require,
// _take's multiple=True).
func takeAll(argv []string, name string) (values []string, rest []string, err error) {
	rest = make([]string, 0, len(argv))
	for i := 0; i < len(argv); i++ {
		if argv[i] == name {
			if i+1 >= len(argv) {
				return nil, nil, errors.New("fab: " + name + " needs a value")
			}
			values = append(values, argv[i+1])
			i++
			continue
		}
		rest = append(rest, argv[i])
	}
	return values, rest, nil
}

// flag removes ONE occurrence of --name, like list.remove.
func flag(argv []string, name string) (bool, []string) {
	if i := slices.Index(argv, name); i >= 0 {
		return true, slices.Delete(slices.Clone(argv), i, i+1)
	}
	return false, argv
}

// ------------------------------------------------------------- output

// errf is client.py's _err: one "fab: ..." line on stderr.
func errf(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "fab: "+format+"\n", args...)
}

// die is SystemExit(msg): the message verbatim on stderr, exit 1.
func die(msg string) int {
	fmt.Fprintln(os.Stderr, msg)
	return 1
}

func refuseUsage(msg string) int {
	fmt.Fprintln(os.Stderr, msg)
	fmt.Fprintln(os.Stderr, "usage: fab job get|show|state|wait|log|list|cancel|kill|resize|priority|reconcile|artifacts|top JOB [--project P]; fab job --help says what each does")
	return fabd.ExitRefused
}

// dumpIndent1 prints v as json.dumps(v, indent=1) — pyJSON's indent
// layout, which matches Python's separators where encoding/json's
// MarshalIndent does not (string escaping, non-ASCII).
func dumpIndent1(v any) {
	fmt.Println(pyJSON(v, 1))
}

// dumpCompact prints v as json.dumps(v) — pyJSON's default separators
// (", ", ": "), which encoding/json's Marshal does not emit.
func dumpCompact(v any) {
	fmt.Println(pyJSON(v, 0))
}

// lookupKey walks a nested map by dotted path ("SECTION.KEY"). Returns nil if any segment is missing.
func lookupKey(v any, path string) any {
	words := strings.Split(path, ".")
	cur := v
	for _, w := range words {
		m, ok := cur.(map[string]any)
		if !ok {
			return nil
		}
		cur, ok = m[w]
		if !ok {
			return nil
		}
	}
	return cur
}

// classifyJobErr is the except pair cmd_job/cmd_config/cmd_whoami share:
// Unreachable prints the bare message (94), Refused prints REFUSED (2),
// and anything else — a missing reply field, a bad --limit — is exit 1
// with the message, the way an uncaught Python exception exits 1.
func classifyJobErr(err error) int {
	if code, said := fabd.SaidUnchanged(err); said {
		return code
	}
	var un *fabd.Unreachable
	if errors.As(err, &un) {
		errf("%s", un.Error())
		return fabd.ExitUnknown
	}
	var ref *fabd.Refused
	if errors.As(err, &ref) {
		errf("REFUSED %s", ref.Error())
		return fabd.ExitRefused
	}
	return die(err.Error())
}

// classifyTestErr is cmd_test's except pair: Unreachable prints the
// "no answer from fabd" UNKNOWN line (94), Refused prints REFUSED (2).
func classifyTestErr(err error, key string) int {
	if code, said := fabd.SaidUnchanged(err); said {
		return code
	}
	var un *fabd.Unreachable
	if errors.As(err, &un) {
		errf("no answer from fabd: %s; outcome UNKNOWN, retry with --key %s", un.Error(), key)
		return fabd.UnknownExit()
	}
	var ref *fabd.Refused
	if errors.As(err, &ref) {
		errf("REFUSED %s (key %s)", ref.Error(), key)
		return fabd.ExitRefused
	}
	return die(err.Error())
}

// need is reply["field"] with Python's KeyError made explicit: a missing
// field exits 1 where client.py would traceback.
func need(reply map[string]any, field string) (any, bool) {
	v, ok := reply[field]
	return v, ok
}

// ------------------------------------------------------------- JS shortcuts
//
// `fab jest|vitest|js` are the old runner's thin spellings over a TEST job. One table: the verb names the runner
// the remote script execs; every other word is the job's own flags or the runner's args, unchanged from `fab
// test`.

// jsRunners is the runner word each spelling sends to jsSteps.
var jsRunners = map[string]string{"jest": "jest", "vitest": "vitest", "js": "script"}

// jsSteps is the old FAB_JS_STEPS remote script, verbatim but one line:
// fab-js-prepare (the old node bundle's lockfile-stamp install) has no
// counterpart here, so the repo's own pm installs frozen, every job. The
// runner lines — npx jest --ci, npx vitest run, the per-pm script exec —
// are the old ones, so the job that runs is the old job.
const jsSteps = `set -e
runner="$1"; shift
[ -f package.json ] || { echo "fab-js: no package.json at worktree root $(pwd)" >&2; exit 96; }
if [ -f pnpm-lock.yaml ]; then pm=pnpm; lock=pnpm-lock.yaml
elif [ -f package-lock.json ]; then pm=npm; lock=package-lock.json
elif [ -f yarn.lock ]; then pm=yarn; lock=yarn.lock
else echo "fab-js: no lockfile (pnpm-lock.yaml / package-lock.json / yarn.lock) — refusing an unpinned install" >&2; exit 96; fi
case "$pm" in
  pnpm) pnpm install --frozen-lockfile ;;
  npm) npm ci ;;
  yarn) corepack yarn install --frozen-lockfile ;;
esac
case "$runner" in
  jest)   exec npx --no-install jest --ci "$@" ;;
  vitest) exec npx --no-install vitest run "$@" ;;
  script) s="$1"; shift
          case "$pm" in
            npm)  exec npm run "$s" -- "$@" ;;
            yarn) exec corepack yarn run "$s" "$@" ;;
            *)    exec pnpm run "$s" "$@" ;;
          esac ;;
  *) echo "fab-js: unknown runner $runner" >&2; exit 2 ;;
esac`

// jsBoolFlags take no value; every other --flag before "--" takes one.
var jsBoolFlags = map[string]bool{"--detach": true, "--json": true, "--quiet": true,
	"--quiet-node": true, "--independent-of-key": true, "--isolated-home": true,
	"--open-home": true, "--send-loose": true, "--docker": true, "--fallback": true, "--help": true, "-h": true}

// cmdJS splits argv into the job's flags and the runner's args, checks the
// hub-side facts the old CLI checked (package.json, the script exists),
// then submits exactly the job `fab test -- sh -c jsSteps ...` submits.
func cmdJS(verb string, argv []string) int {
	head, tail := argv, []string(nil)
	if i := slices.Index(argv, "--"); i >= 0 {
		head, tail = argv[:i], argv[i+1:]
	}
	var flags, positional []string
	for i := 0; i < len(head); i++ {
		if strings.HasPrefix(head[i], "-") && !jsBoolFlags[head[i]] && i+1 < len(head) {
			flags = append(flags, head[i], head[i+1])
			i++
		} else if strings.HasPrefix(head[i], "-") {
			flags = append(flags, head[i])
		} else {
			positional = append(positional, head[i])
		}
	}
	repoFlag, _, _, err := take(append([]string(nil), flags...), "--repo")
	if err != nil {
		return die(err.Error())
	}
	repoDir := repoFlag
	if repoDir == "" {
		repoDir = "."
	}
	pkgPath := repoDir + string(os.PathSeparator) + "package.json"
	raw, err := os.ReadFile(pkgPath)
	if err != nil {
		return die(fmt.Sprintf("fab %s: %s has no package.json", verb, repoDir))
	}
	args := append(positional, tail...)
	if verb == "js" {
		if len(args) == 0 {
			return die("fab js: needs a package.json script name (e.g. fab js test | fab js typecheck | fab js build)")
		}
		var pkg struct {
			Scripts map[string]string `json:"scripts"`
		}
		_ = json.Unmarshal(raw, &pkg)
		if _, ok := pkg.Scripts[args[0]]; !ok {
			names := make([]string, 0, len(pkg.Scripts))
			for name := range pkg.Scripts {
				names = append(names, name)
			}
			slices.Sort(names)
			fmt.Fprintf(os.Stderr, "scripts: %s\n", strings.Join(names, ", "))
			return die(fmt.Sprintf("fab js: no script '%s' in %s (see scripts above)", args[0], pkgPath))
		}
	}
	runner := jsRunners[verb]
	command := append([]string{"sh", "-c", jsSteps, "fab-" + runner, runner}, args...)
	return cmdTest(append(append(flags, "--"), command...), "TEST")
}

// ------------------------------------------------------------- test / build

func refTestFlag(word string) string {
	name, _, _ := strings.Cut(word, "=")
	switch name {
	case "--rev", "--sha", "--commit":
		return name
	}
	return ""
}

func unknownTestArgs(argv, command []string, defaultKind string) string {
	msg := "fab: unknown argument(s): " + strings.Join(argv, " ")
	if defaultKind == "TEST" {
		for _, w := range argv {
			if flag := refTestFlag(w); flag != "" {
				return msg + ":\n  " + flag + " is not a flag here: the commit a job ships is --ref. This is the call that works:\n" +
					"  fab test --repo . --ref SHA -- COMMAND"
			}
		}
	}
	if call, flag := byname.CargoCall(argv, command); defaultKind == "TEST" && call != "" {
		why := "cargo is a command, so it goes after `--`."
		if flag != "" {
			why = flag + " is cargo's own, and cargo's flags belong to the COMMAND."
			if _, filter, ok := strings.Cut(call, "cargo test "); ok && strings.Contains(" "+filter, " -- ") {
				why += " The test name is a filter, not a cargo flag."
			}
		}
		return msg + ":\n  " + why + " This is the call that works:\n  " + call
	}
	if len(command) > 0 || strings.HasPrefix(argv[0], "-") {
		if defaultKind == "TEST" && (argv[0] == "--env" || strings.HasPrefix(argv[0], "--env=")) {
			return msg + ":\n  --env is not a flag here: set it in the command, after `--`:\n  fab test --repo . -- env A=1 COMMAND"
		}
		return msg + " (fab test --help names the flags)"
	}
	// No cargo flag anywhere: a word of this machine's own, or a python module. Say the command after `--`.
	noFlags, looksPython := true, false
	for _, w := range argv {
		if strings.HasPrefix(w, "-") {
			noFlags = false
			break
		}
		if strings.HasSuffix(w, ".py") || strings.HasPrefix(w, "tests.") || strings.HasPrefix(w, "tests/") {
			looksPython = true
		}
	}
	if defaultKind == "TEST" && noFlags && looksPython {
		mods := make([]string, len(argv))
		for i, w := range argv {
			w = strings.TrimSuffix(w, ".py")
			mods[i] = strings.ReplaceAll(w, "/", ".")
		}
		return msg + " (pass commands after `--`, e.g. `-- python3.14 -m tests " + strings.Join(mods, " ") + "`)"
	}
	return msg + " (pass commands after `--`, e.g. `-- " + strings.Join(argv, " ") + "`)"
}

func cmdTest(argv []string, defaultKind string) int {
	return cmdTestObserved(argv, defaultKind, false)
}

func cmdTestObserved(argv []string, defaultKind string, observed bool) int {
	// Everything after the FIRST "--" is the remote command argv; it is
	// never flag-parsed.
	var command []string
	separator := slices.Index(argv, "--")
	readyCall := ""
	if separator >= 0 {
		before, after := argv[:separator], argv[separator+1:]
		if readyWhole(after) {
			readyCall = readyCommand(defaultKind, slices.Concat(before, after))
		}
	}
	if separator >= 0 {
		command = foldModules(argv[separator+1:], fabd.ShippedArgvItems())
		argv = argv[:separator]
	}
	if slices.Contains(argv, rungWaitBrokerFlag) {
		if defaultKind != "TEST" || observed || separator >= 0 || !isRungWaitBrokerArgs(argv) {
			return die("fab: invalid rung wait broker invocation")
		}
		return cmdRungWaitBroker()
	}
	attached, argv := flag(argv, rungWaitClientFlag)
	var rungConn *net.UnixConn
	if attached {
		if defaultKind != "TEST" || observed || slices.Contains(argv, rungWaitClientFlag) {
			return die("fab: invalid rung wait client invocation")
		}
		conn, err := inheritedRungWait()
		if err != nil {
			return die("fab: " + err.Error())
		}
		rungConn = conn
		defer conn.Close()
	}
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	repoFlag, _, argv, err := take(argv, "--repo")
	if err != nil {
		return die(err.Error())
	}
	repoDir := repoFlag
	if repoDir == "" {
		repoDir = "."
	}
	projectFlag, _, argv, err := take(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	repoIDFlag, _, argv, err := take(argv, "--fabd-repo")
	if err != nil {
		return die(err.Error())
	}
	key, keyFound, argv, err := take(argv, "--key")
	if err != nil {
		return die(err.Error())
	}
	ref, refFound, argv, err := take(argv, "--ref")
	if err != nil {
		return die(err.Error())
	}
	suite, _, argv, err := take(argv, "--suite")
	if err != nil {
		return die(err.Error())
	}
	kind, _, argv, err := take(argv, "--kind")
	if err != nil {
		return die(err.Error())
	}
	host, _, argv, err := take(argv, "--host")
	if err != nil {
		return die(err.Error())
	}
	// A --host pin moves to the best node that fits after node.pin_patience_s under node.pin_fallback after_patience (the
	// default); a site that sets queue holds it for its node, and --fallback lets this job's pin move there. --strict WHY
	// makes a pin hard, WHY recorded; an exclusion always binds.
	excludeAsked, argv, err := takeAll(argv, "--exclude-host")
	if err != nil {
		return die(err.Error())
	}
	for _, word := range excludeAsked {
		if len(fabd.ExcludeHosts(word)) == 0 {
			return die("fab: --exclude-host needs a node's name")
		}
	}
	excluded := fabd.ExcludeHosts(os.Getenv("FAB_EXCLUDE_HOSTS") + "," + strings.Join(excludeAsked, ","))
	strict, strictFound, argv, err := take(argv, "--strict")
	if err != nil {
		return die(err.Error())
	}
	fallback, argv := flag(argv, "--fallback")
	if fallback && (host == "" || strictFound) {
		return die("fab: --fallback needs --host NODE and no --strict: it lets that pin move to another node after node.pin_patience_s")
	}
	role, _, argv, err := take(argv, "--role")
	if err != nil {
		return die(err.Error())
	}
	executor, _, argv, err := take(argv, "--executor")
	if err != nil {
		return die(err.Error())
	}
	booking, bookingFound, argv, err := take(argv, "--booking")
	if err != nil {
		return die(err.Error())
	}
	if !bookingFound {
		booking = os.Getenv("FAB_BOOKING")
	}
	requires, argv, err := takeAll(argv, "--require")
	if err != nil {
		return die(err.Error())
	}
	requires = append(fabd.ExcludeHosts(os.Getenv("FAB_REQUIRE")), requires...) // a list as FAB_EXCLUDE_HOSTS is one
	volumes, argv, err := takeAll(argv, "--volume")
	if err != nil {
		return die(err.Error())
	}
	// --cores-max and --cores-exact lower the share and FAB_THREADS, not a
	// ceiling on threads; plain --cores lets it grow into idle cores.
	cores, _, argv, err := take(argv, "--cores")
	if err != nil {
		return die(err.Error())
	}
	if strict != "" && host == "" && len(excluded) == 0 && !strings.Contains(cores, ":") {
		return die("fab: --strict WHY needs --host NODE, FAB_EXCLUDE_HOSTS or --cores MIN:MAX: it is the reason that pin, exclusion or least is hard (capability belongs in --require or --role, never --host)")
	}
	ceiling, _, argv, err := take(argv, "--cores-max")
	if err != nil {
		return die(err.Error())
	}
	if ceiling == "" {
		ceiling, _, argv, err = take(argv, "--cores-exact")
		if err != nil {
			return die(err.Error())
		}
	}
	exact, exactFound := "", false
	for i, word := range argv {
		if word != "--exact" {
			continue
		}
		if defaultKind == "TEST" && (i+1 >= len(argv) || strings.HasPrefix(argv[i+1], "-")) {
			break
		}
		if i+1 >= len(argv) {
			return die("fab: --exact needs a value")
		}
		exact, exactFound, argv = argv[i+1], true, slices.Delete(slices.Clone(argv), i, i+2)
		break
	}
	least, cores, err := fabd.CoresRange(cores)
	if err != nil {
		return die(err.Error())
	}
	ceilingLeast, ceiling, err := fabd.CoresRange(ceiling)
	if err != nil {
		return die(err.Error())
	}
	if least == 0 {
		least = ceilingLeast
	}
	if cores == "" {
		cores = ceiling
	}
	if cores == "all" || cores == "auto" {
		cores = ""
	}
	if exactFound && (cores == "" || least > 0) {
		return die("fab: --exact WHY needs --cores N (one number, no MIN:MAX): it is the reason the job must start on exactly N cores")
	}
	threadsMax := 0
	if ceiling != "" && ceiling != "all" && ceiling != "auto" {
		threadsMax, err = strconv.Atoi(ceiling)
		if err != nil {
			return die("fab: --cores-max needs a whole number")
		}
	}
	// No slots on fabd: accepted so a command line moves over.
	if _, _, argv, err = take(argv, "--slots"); err != nil {
		return die(err.Error())
	}
	expanded := []string{}
	for _, word := range argv {
		name, value, hasValue := strings.Cut(word, "=")
		if hasValue && name == "--priority" {
			expanded = append(expanded, name, value)
		} else {
			expanded = append(expanded, word)
		}
	}
	argv = expanded
	supersedeMark, _, argv, err := take(argv, "--supersede-key")
	if err != nil {
		return die(err.Error())
	}
	noSupersede, argv := flag(argv, "--no-supersede")
	// F8d: what this job serves, outside the command so job sizing is not disturbed (servesWords).
	servesNamed, argv, err := takeAll(argv, "--serves")
	if err != nil {
		return die(err.Error())
	}
	servedRef := ref
	if _, _, carries := carrierRef(ref); carries {
		servedRef = "" // the tip stays the checkout's own
	}
	sendNamed, argv, err := takeAll(argv, "--send")
	if err != nil {
		return die(err.Error())
	}
	if len(sendNamed) > 0 && servedRef != "" {
		return die("fab: --send names a file git does not track, and --ref sends a commit: drop one, or put the file into a folder of its own: fab test --ref SHA --input FOLDER -- bash -c 'bash \"$FAB_INPUT_DIR/FILE\"'. Nothing was submitted")
	}
	sendLoose, argv := flag(argv, "--send-loose")
	serves, err := fabd.ServesWords(servesNamed, repoDir, servedRef)
	if err != nil {
		return die(err.Error())
	}
	priority, priorityFound, argv, err := take(argv, "--priority")
	if err != nil {
		return die(err.Error())
	}
	p0, argv := flag(argv, "--p0")
	research, argv := flag(argv, "--research")
	choices := 0
	for _, chosen := range []bool{priorityFound, p0, research} {
		if chosen {
			choices++
		}
	}
	if choices > 1 {
		return die("fab: --p0, --research and --priority are one option; name only one")
	}
	if p0 {
		priority, priorityFound = "p0", true
	}
	if research {
		priority, priorityFound = "research", true
	}
	pushJSON, pushFound, argv, err := take(argv, "--push-qualification-json")
	if err != nil {
		return die(err.Error())
	}
	var pushQualification map[string]any
	if pushFound {
		if err := json.Unmarshal([]byte(pushJSON), &pushQualification); err != nil || pushQualification == nil {
			return die("fab: --push-qualification-json needs a JSON scope object")
		}
	}
	focus, argv := flag(argv, "--focus")
	plan, argv := flag(argv, "--plan")
	_, argv = flag(argv, "--independent-of-key") // no key is shared unless asked for
	toolchain, _, argv, err := take(argv, "--isolated-toolchain")
	if err != nil {
		return die(err.Error())
	}
	// The native supervisor owns the selected private or borrowed toolchain.
	if toolchain != "" && toolchain != "private-job-v1" && toolchain != "warm-rust-v1" {
		return die("--isolated-toolchain needs private-job-v1 or warm-rust-v1; type it as: fab test --isolated-toolchain private-job-v1 -- <COMMAND>")
	}
	// --isolated-network none: the job's sandbox gets no network of its own (a private namespace, loopback only), whatever
	// its node's job.sandbox_network; fabd records it in the job's spec and refuses before launch where it cannot hold.
	network, networkFound, argv, err := take(argv, "--isolated-network")
	if err != nil {
		return die(err.Error())
	}
	if networkFound && network != "none" {
		return die("fab: --isolated-network needs none: a job may narrow its node's network, never widen it")
	}
	jobIDFlag, _, argv, err := take(argv, "--job-id") // the runner's name for a run: here, the key that makes a rerun the same run
	if err != nil {
		return die(err.Error())
	}
	treePin, _, argv, err := take(argv, "--tree") // the runner's check that the snapshot is this tree
	if err != nil {
		return die(err.Error())
	}
	inputs, argv, err := takeAll(argv, "--input")
	if err != nil {
		return die(err.Error())
	}
	// A job stages one directory: a second --input replaced the first, which was dropped without a word.
	if len(inputs) > 1 {
		return die("fab: a job takes one --input: put both under one directory; nothing was sent")
	}
	inputPath := ""
	if len(inputs) == 1 {
		inputPath = inputs[0]
	}
	artifacts, argv, err := takeAll(argv, "--artifact")
	if err != nil {
		return die(err.Error())
	}
	secretNames, argv, err := takeAll(argv, "--secret")
	if err != nil {
		return die(err.Error())
	}
	var quietNode bool
	quietNode, argv = flag(argv, "--quiet-node")
	compilerUse, _, argv, err := take(argv, "--compiler-use")
	if err != nil {
		return die(err.Error())
	}
	if compilerUse != "" && compilerUse != "none" && compilerUse != "rust" {
		return die("fab: --compiler-use needs none or rust")
	}
	memory, _, argv, err := take(argv, "--memory-gb")
	if err != nil {
		return die(err.Error())
	}
	scratch, _, argv, err := take(argv, "--scratch-gb")
	if err != nil {
		return die(err.Error())
	}
	wall, _, argv, err := take(argv, "--wall-min")
	if err != nil {
		return die(err.Error())
	}
	var detach, asJSON, quiet, openHome, docker, cancelOnExit bool
	cancelOnExit, argv = flag(argv, "--cancel-on-exit")
	cancelOnExit = cancelOnExit || os.Getenv("FAB_CANCEL_ON_EXIT") == "1"
	if detach, argv = flag(argv, "--detach"); detach {
	}
	if asJSON, argv = flag(argv, "--json"); asJSON {
	}
	if quiet, argv = flag(argv, "--quiet"); quiet {
	}
	if openHome, argv = flag(argv, "--open-home"); openHome {
	}
	docker, argv = flag(argv, "--docker")
	// --isolated-home is the default here; accepted so a command line moves
	// over unchanged. flag() removes one occurrence, as _flag does.
	isolatedHome, argv := flag(argv, "--isolated-home")
	// job.fabtest_trial's arm (b) may not stand in for this run (fabtest_trial.go).
	noAnswerReuse, argv := flag(argv, "--no-answer-reuse")
	// A pair in which one word would be read and the other dropped without a word.
	if isolatedHome && openHome {
		return die("fab: --open-home and --isolated-home ask for opposite homes: drop one. Nothing was submitted")
	}
	if supersedeMark != "" && (noSupersede || kind == "LAND" || kind == "" && defaultKind == "LAND") {
		return die("fab: --supersede-key is not read with --no-supersede or --kind LAND: drop one. Nothing was submitted")
	}
	if defaultKind == "CARGO_BUILD" {
		if len(command) == 0 {
			command, argv = append([]string{"cargo", "build"}, argv...), nil
		}
		defaultKind = "BUILD"
		if kind == "CARGO_BUILD" {
			kind = "BUILD"
		}
	}
	var names []string
	if byname.Asked(argv, command, defaultKind) {
		names, argv = argv, nil
	}
	if defaultKind == "TEST" && (kind == "" || kind == "TEST") && len(command) > 0 && byname.Asked(argv, nil, "TEST") {
		quoted := make([]string, len(command))
		for i, word := range command {
			quoted[i] = byname.Quote(word)
		}
		return die(fmt.Sprintf("fab test: %s names a test and the words after -- are a command: take one."+
			" fab test %s runs that test; fab test -- %s runs the command. Nothing was submitted",
			strings.Join(argv, " "), strings.Join(argv, " "), strings.Join(quoted, " ")))
	}
	if len(argv) > 0 {
		return die(unknownTestArgs(argv, command, defaultKind))
	}
	// No job has an empty command; said here, before anything is shipped.
	if defaultKind == "TEST" && (kind == "" || kind == "TEST") && len(command) == 0 && names == nil && pushQualification == nil {
		return die("fab test: name what to run: fab test NAME|FILE... or fab test -- COMMAND. Nothing was submitted")
	}

	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	project := projectFlag
	if project == "" {
		project = binding.Project
	}
	repoID := repoIDFlag
	if repoID == "" {
		repoID = binding.Repo
	}
	if project == "" || repoID == "" {
		return die("fab: no project and repo bound (--project and --fabd-repo, or the client root)")
	}
	// The client's disk cushion (diskcushion.go), before any byte is shipped; a --plan creates no job.
	if !plan {
		if code := fabd.CheckSubmitDisk(clientRoot); code != 0 {
			return code
		}
	}
	wait := fabd.CallFollowing
	if rungConn != nil {
		if detach || plan {
			return die("fab: a rung wait client needs an attached job")
		}
		if binding.Gateway == nil {
			rungConn.Close()
			rungConn = nil
		} else {
			if err := matchRungWait(rungConn, binding, project); err != nil {
				return die("fab: " + err.Error())
			}
			wait = func(_ *fabd.Binding, request proto.Request) (map[string]any, error) {
				return callRungWait(rungConn, request)
			}
		}
	}

	var carry []map[string]any
	if src, dst, ok := carrierRef(ref); refFound && ok {
		carry = append(carry, map[string]any{"commit": src, "ref": dst})
		ref, refFound = "", false
	}
	if !refFound || isDir(repoDir) {
		repoDir, err = fabd.Git(repoDir, "rev-parse", "--show-toplevel")
		if err != nil {
			return die(notACheckout(repoFlag))
		}
	} else {
		repoDir = ""
	}
	if pushFound {
		dirt, err := fabd.Git(repoDir, "status", "--porcelain", "--untracked-files=normal")
		if err != nil {
			return die(err.Error())
		}
		if dirt != "" {
			return die("fab: push qualification requires a clean committed checkout")
		}
	}
	var tip, tree string
	if ref != "" {
		tip, err = fabd.CommitOf(repoDir, ref)
		if err != nil {
			return die(err.Error())
		}
		tree, err = fabd.Git(repoDir, "rev-parse", tip+"^{tree}")
		if err != nil {
			return die(err.Error())
		}
		if repoDir != "" {
			if tip, err = fabd.ShallowSafe(repoDir, tip, tree, fabd.Held(binding, project, repoID)); err != nil {
				return die(err.Error())
			}
		}
	} else {
		// One git start reads HEAD, its tree, the git dir and the shallow flag (fabd.SnapshotSafe).
		tip, tree, err = fabd.SnapshotSafe(repoDir, fabd.Held(binding, project, repoID), fabd.Sending{Named: sendNamed, Quiet: quiet,
			Loose: sendLoose, Warn: fabd.LooseWarnMB, Most: fabd.LooseMostMB})
		if err != nil {
			return die(err.Error())
		}
	}

	if treePin != "" && treePin != tree {
		return die(fmt.Sprintf("fab: this snapshot's tree is %s, and --tree names %s", tree, treePin))
	}
	if why := slippedFlag(command); why != "" {
		return die(why)
	}
	if repoDir != "" {
		if why := missingTestTarget(repoDir, tree, command); why != "" {
			return die(why)
		}
		// A word naming a file only this machine holds is read here, not there: the job ships the tree and --input
		// and nothing else, so it would be spent to answer 127 on the node.
		if why := hubOnlyPath(repoDir, inputPath, command); why != "" {
			return die(why)
		}
		// A word under --input is shipped, but a node holds that folder at $FAB_INPUT_DIR, so its absolute path here
		// says nothing there: the call goes on, and the form that works is said before it is spent.
		if note := inputDirNote(inputPath, command); note != "" {
			errf("%s", note)
		}
	}
	if names != nil {
		prefix, _ := fabd.Git(repoDir, "rev-parse", "--show-prefix")
		if repoFlag != "" {
			prefix, _ = fabd.Git(repoFlag, "rev-parse", "--show-prefix")
		}
		built, lines, err := byname.CommandBy(repoDir, tip, prefix, names, fabd.TestByNameWords(project))
		if err != nil {
			return die(err.Error())
		}
		command = built
		if !quiet {
			errf("fab test: by name:\n  %s", strings.Join(lines, "\n  "))
		}
	} else if why := byname.CommitAsProgram(command); why != "" {
		fmt.Fprintln(os.Stderr, why)
		return fabd.ExitRefused
	} else if why := notExecutable(repoDir, tip, command, readyCall); why != "" {
		return die(why)
	} else if why := unrunnable(repoDir, tip, command); why != "" {
		return die(why)
	} else if folder, why := wrongRoot(repoDir, tip, command); why != "" {
		return die(why)
	} else if folder != "" {
		if !quiet {
			errf("fab test: the checkout's root has no Cargo.toml: runs in %s/", folder)
		}
		command = inFolder(folder, askedWhole(command))
	}
	stdinNote()
	command = askedWhole(command)
	if key == "" && jobIDFlag != "" {
		key, keyFound = jobIDFlag, true
	}
	minted := !keyFound // key is None only when --key never appeared
	if key == "" {
		key = fabd.NewKey()
	}
	say := func(string) {}
	if !quiet {
		note := ""
		if minted {
			note = " (minted; a rerun without --key is a new job)"
		}
		errf("key %s%s", key, note)
		say = func(m string) { errf("%s", m) }
	}

	built := repoDir
	if abs, err := filepath.Abs(repoDir); err == nil {
		built = abs
	}
	say(fmt.Sprintf("builds commit %.12s of %s", tip, built))
	if _, err := fabd.ShipSource(binding, repoDir, project, repoID, tip, say); err != nil {
		return classifyTestErr(err, key)
	}
	for _, row := range carry {
		commit := row["commit"].(string)
		if commit, err = fabd.Git(repoDir, "rev-parse", "--verify", commit+"^{commit}"); err != nil {
			return die(fmt.Sprintf("fab: --ref carries %s, which this checkout does not hold: %v", row["commit"], err))
		}
		row["commit"] = commit
		if _, err := fabd.ShipSource(binding, repoDir, project, repoID, commit, say); err != nil {
			return classifyTestErr(err, key)
		}
	}

	fields := map[string]any{
		"project": project, "repo": repoID, "key": key, "tip": tip, "tree": tree,
	}
	if toolchain != "" {
		if openHome {
			return die("fab: --isolated-toolchain conflicts with --open-home")
		}
		fields["isolated_toolchain"] = toolchain
		fields["isolated_home"] = true
	}
	if network != "" {
		fields["isolated_network"] = network
	}
	if docker {
		fields["docker"] = true
	}
	if noAnswerReuse {
		fields["no_answer_reuse"] = true
	}
	if priorityFound {
		fields["priority"] = priority
	}
	if serves != nil {
		fields["serves"] = serves
	}
	if pushFound {
		fields["push_qualification"] = pushQualification
	}
	if focus {
		fields["focus"] = true
	}
	if plan {
		fields["dry_run"] = true
	}
	if len(carry) > 0 {
		rows := make([]any, len(carry))
		for i, row := range carry {
			rows[i] = row
		}
		fields["carry"] = rows
	}
	// kind = _take("--kind") or (default_kind if command else None): an
	// empty --kind falls back exactly like an absent one.
	if kind == "" && len(command) > 0 {
		kind = defaultKind
	}
	if kind != "" {
		fields["kind"] = kind
	}
	if suite != "" {
		fields["suite"] = suite
	}
	if len(command) > 0 {
		fields["argv"] = command
	}
	resources, rerr := testResources(cores, memory, scratch, wall)
	if rerr != nil {
		return die(rerr.Error())
	}
	if least > 0 {
		if resources == nil {
			resources = map[string]any{}
		}
		resources["cpu_min_millicores"] = int64(least) * 1000
	}
	if !cancelOnExit {
		// Server-first rollout: old servers refuse this field rather than silently admit unbounded kept work.
		fields["keep_on_loss"] = true
	}
	if !detach {
		// This client follows the job: fabd reaps it once no follower has read it for its grace (30 min). A bounded caller
		// (--cancel-on-exit) says so too: killed outright, it sends no cancel.
		fields["attached"] = true
	}
	if resources != nil {
		fields["resources"] = resources
	}
	if exactFound {
		fields["cores_exact"] = exact
	}
	placement := map[string]any{}
	for _, pair := range [][2]string{{"executor", executor}, {"host", host}, {"role", role}, {"strict", strict}} {
		if pair[1] != "" {
			placement[pair[0]] = pair[1]
		}
	}
	if fallback {
		placement["fallback"] = true
	}
	if len(requires) > 0 {
		placement["requires"] = requires
	}
	if len(volumes) > 0 {
		placement["volumes"] = volumes
	}
	if quietNode {
		placement["quiet"] = true
	}
	// FAB_EXCLUDE_HOSTS and --exclude-host ride with the request: fabd never places the job on a named node (fleet/682).
	// FAB_AVOID_HOSTS is the wish: fabd drops it, with a note on the job, once no other node fits.
	if len(excluded) > 0 {
		placement["exclude_hosts"] = excluded
	}
	if avoid := fabd.ExcludeHosts(os.Getenv("FAB_AVOID_HOSTS")); len(avoid) > 0 {
		placement["avoid_hosts"] = avoid
	}
	if len(placement) > 0 {
		fields["placement"] = placement
	}
	if ask := expectFromEnv(os.Getenv("FAB_EXPECT_S"), os.Getenv("FAB_REPLACE_X"), os.Getenv("FAB_EXPECT_SPEEDS")); ask != nil {
		fields["expect"] = ask
	}
	if openHome {
		fields["isolated_home"] = false
	}
	if compilerUse != "" {
		fields["compiler_use"] = compilerUse
	}
	if threadsMax > 0 {
		fields["threads_max"] = threadsMax
	}
	if inputPath != "" {
		digest, err := fabd.ShipInput(binding, project, repoID, inputPath, say)
		if err != nil {
			return classifyTestErr(err, key)
		}
		fields["input"] = digest
	}
	if !noSupersede && !plan && kind != "LAND" {
		if supersedeMark == "" {
			lane, _ := serves["lane"].(string)
			supersedeMark = fabd.SupersedeKey(repoDir, command, ref, lane, "", fabd.Str(fields["input"]))
		}
		if supersedeMark != "" {
			fields["supersede_key"] = supersedeMark
		}
		if at := fabd.LaneHead(repoDir, ref); at != nil {
			fields["lane_head"] = at
		}
	}
	if len(artifacts) > 0 {
		fields["artifacts"] = artifacts
	}
	if len(secretNames) > 0 {
		fields["secrets"] = secretNames
	}
	if booking != "" {
		fields["booking"] = booking
	}

	if rungConn != nil && !rungWaitIdle(rungConn) {
		return die("fab: rung wait broker closed or sent unexpected data before submit; no job submitted")
	}
	reply, err := submitRetrying(binding, withDrainCanary(fields), key)
	if err != nil {
		return classifyTestErr(err, key)
	}
	if plan {
		_, specOK := reply["spec"].(map[string]any)
		_, hasJob := reply["job"]
		if reply["dry_run"] != true || !specOK || hasJob {
			errf("invalid native test preview; no result or job success is claimed")
			return fabd.UnknownExit()
		}
		fmt.Println(pyJSON(reply, 2))
		return 0
	}
	receiptRaw, _ := reply["receipt"].(string)
	receipt, err := decodeDoc(receiptRaw)
	if err != nil {
		return die("fab: job.submit reply carried no receipt")
	}
	receiptMap, _ := receipt.(map[string]any)
	jobAny, ok := need(reply, "job")
	if !ok {
		return die("fab: job.submit reply carried no job")
	}
	projectAny, ok := need(reply, "project_id")
	if !ok {
		return die("fab: job.submit reply carried no project_id")
	}
	jobID := fabd.Str(jobAny)
	projectID := fabd.Str(projectAny)
	if !quiet {
		errf("job %s submitted", jobID)
	}
	rememberJobRoot(jobID, clientRoot, binding)
	if selected, ok := reply["tip"].(string); ok {
		tip = selected
	}
	if observation, ok := reply["test_options"].(map[string]any); ok && !quiet && observation["cache_reuse"] != nil {
		errf("cache reuse %s: %s", fabd.Str(observation["cache_reuse"]), fabd.Str(observation["cache_reason"]))
	}
	askNote, _ := reply["ask_note"].(string)
	if askNote != "" {
		errf("WARNING: %s", askNote)
	}
	// job.fabtest_trial arm (b): fabd answered with an earlier green job's, nothing ran — say so even when quiet.
	if reply["fabtest_reuse"] != nil {
		errf("%s", fabd.FabtestReuseSaid)
	}

	if asJSON && detach {
		// {"job":..,"project":..,"key":..,"receipt":<parsed>,"replayed":..,"state":..}
		// — client.py's literal key order; replayed and state are direct
		// indexes here, so a missing one is the KeyError that exits 1.
		replayedAny, rok := need(reply, "replayed")
		stateAny, sok := need(reply, "state")
		if !rok || !sok {
			return die("fab: job.submit reply carried no replayed or state")
		}
		detached := pyOrdered{
			{"job", jobAny}, {"project", projectAny}, {"key", key},
			{"receipt", receipt}, {"replayed", replayedAny}, {"state", stateAny},
		}
		if askNote != "" {
			detached = append(detached, [2]any{"ask_note", askNote})
		}
		fmt.Println(pyJSON(detached, 0))
	} else if !quiet {
		outcome, ook := need(receiptMap, "outcome")
		receiptID, rok := need(receiptMap, "receipt_id")
		commitSeq, cok := need(receiptMap, "commit_seq")
		replayedAny, rok2 := need(reply, "replayed")
		if !ook || !rok || !cok || !rok2 {
			return die("fab: job.submit reply or receipt carried no outcome, receipt_id, commit_seq or replayed")
		}
		commit, ok := fabd.NumIntOK(commitSeq)
		if !ok {
			return die("fab: job.submit receipt commit_seq is not a number")
		}
		suffix := ""
		if fabd.Truthy(replayedAny) {
			suffix = " REPLAYED"
		}
		errf("job %s %s (receipt %s, commit %d)%s",
			fabd.PyStr(jobAny), fabd.PyStr(outcome), fabd.PyStr(receiptID), commit, suffix)
		rec, _ := reply["job_record"].(map[string]any)
		errf("%s", fabd.CutSentence(fabd.PyStr(jobAny), rec, detach))
	}
	var lines *fabd.RunnerLines
	var see func(map[string]any)
	lost := func(err error) int { // classifyTestErr, and in the runner dialect the old runner's lost line naming the job
		code := classifyTestErr(err, key)
		var un *fabd.Unreachable
		if lines != nil && errors.As(err, &un) {
			fmt.Println("\n" + fabd.LostFooter(jobID, lines.Node))
		}
		return code
	}
	if fabd.RunnerDialect() && !(asJSON && detach) {
		lines = &fabd.RunnerLines{JobID: jobID, Tip: tip, W: os.Stdout}
		see = lines.See
	}
	if detach {
		if lines != nil {
			// The old runner named the job's node as a detached submit returned; fabd may not have placed it yet, and
			// then `fabd` is the handle the front's status, tail and kill answer by the job's id.
			node := ""
			if placed, err := fabd.CallRetrying(binding, proto.Request{Op: "job.get", Fields: map[string]any{
				"project": projectID, "job": jobID}}, ""); err == nil {
				if doc, ok := placed["job"].(map[string]any); ok && fabd.Truthy(doc["node"]) {
					node = fabd.PyStr(doc["node"])
				}
			}
			if node == "" {
				node = "fabd"
			}
			lines.See(map[string]any{"node": node, "state": "DETACHED"})
		} else if !asJSON {
			fmt.Println(jobID) // alone on stdout, --quiet or not: JOB=$(fab test --detach ...)
		}
		return 0
	}
	held := fabd.HoldJob(binding, projectID, jobID, key, os.Stdout, cancelOnExit)
	job, err := fabd.FollowSeeingVia(binding, projectID, jobID, quiet, see, wait)
	held.Release()
	if rungConn != nil {
		rungConn.Close()
	}
	if err != nil {
		return lost(err)
	}
	logged := &fabd.LineEnd{W: os.Stdout}
	if err := fabd.PrintWholeLog(binding, projectID, jobID, logged, os.Stderr); err != nil {
		return lost(err)
	}
	cleanGreen := fabd.ExitFor(job) == 0 && fabd.Str(job["reason"]) == "" && !fabd.ZeroTestsRan(job)
	hinted := false
	if cleanGreen && reply["fabtest_reuse"] == nil && fabd.TrialStamped(job) {
		if logged.Open {
			fmt.Println()
		}
		fmt.Println(fabd.FabtestHint)
		logged.Open = false
		hinted = true
	}
	if cleanGreen && fabd.SomeTestsRan(job) && reply["fabtest_reuse"] == nil && !hinted && fabd.LandingProject(project) {
		if logged.Open {
			fmt.Println()
		}
		fmt.Println(fabd.LandingGreen(job))
		logged.Open = false
	}
	if line := fabd.TestSummaryLine(job); line != "" {
		if logged.Open {
			fmt.Println()
		}
		fmt.Println(line)
		logged.Open = false
	}
	footer := fabd.ExitFooter(job)
	if footer == "" && lines != nil && fabd.ExitFor(job) == fabd.UnknownExit() {
		footer = fabd.LostFooter(jobID, fabd.Str(job["node"]))
	}
	if footer != "" {
		if logged.Open {
			footer = "\n" + footer
		}
		fmt.Println(footer)
	}
	if asJSON {
		dumpCompact(job)
	}
	code := fabd.ExitFor(job)
	if len(artifacts) > 0 && fabd.Truthy(job["terminal"]) && !fabd.FetchArtifacts(binding, projectID, jobID, say) && code == 0 {
		return fabd.ExitArtifact
	}
	return code
}

// decodeDoc parses a reply's embedded JSON document with UseNumber, the
// way json.loads keeps ints exact for the re-encode paths.
func decodeDoc(raw string) (any, error) {
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()
	var v any
	if err := dec.Decode(&v); err != nil {
		return nil, err
	}
	return v, nil
}

func expectFromEnv(wallText, timesText, speedsText string) map[string]any {
	wall, err := strconv.ParseFloat(strings.TrimSpace(wallText), 64)
	if err != nil || !(wall > 0) || math.IsInf(wall, 1) {
		return nil
	}
	out := map[string]any{"wall_s": max(1, int(math.RoundToEven(min(wall, 1e7))))}
	if times, err := strconv.ParseFloat(strings.TrimSpace(timesText), 64); err == nil && times > 0 && !math.IsInf(times, 1) {
		out["replace_x_milli"] = int(math.RoundToEven(min(times, 1e4) * 1000))
	}
	speeds := map[string]int{}
	for _, word := range strings.FieldsFunc(speedsText, func(r rune) bool { return r == ',' || unicode.IsSpace(r) }) {
		node, text, _ := strings.Cut(word, "=")
		if !expectNode.MatchString(node) || !expectSpeed.MatchString(text) {
			continue
		}
		speed, err := strconv.ParseFloat(text, 64)
		if err == nil && speed >= 0.001 && speed <= 1000 {
			speeds[node] = int(math.RoundToEven(speed * 1000))
		}
	}
	if len(speeds) > 0 {
		names := make([]string, 0, len(speeds))
		for node := range speeds {
			names = append(names, node)
		}
		slices.Sort(names)
		kept := map[string]any{}
		for _, node := range names[:min(len(names), 64)] {
			kept[node] = speeds[node]
		}
		out["speeds_milli"] = kept
	}
	return out
}

var (
	expectNode  = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)
	expectSpeed = regexp.MustCompile(`^(?:\d+(?:\.\d*)?|\.\d+)$`)
)

func testResources(cores, memory, scratch, wall string) (map[string]any, error) {
	resources := map[string]any{}
	put := func(key, flag, value string, mult float64) error {
		if value == "" {
			return nil
		}
		f, err := strconv.ParseFloat(strings.TrimSpace(value), 64)
		if err != nil {
			return errors.New("fab: " + flag + " is not a number")
		}
		if math.IsNaN(f) || math.IsInf(f, 0) {
			return errors.New("fab: " + flag + " is not finite")
		}
		resources[key] = int64(f * mult)
		return nil
	}
	if err := put("cpu_millicores", "--cores", cores, 1000); err != nil {
		return nil, err
	}
	if err := put("memory_bytes", "--memory-gb", memory, 1<<30); err != nil {
		return nil, err
	}
	if err := put("scratch_bytes", "--scratch-gb", scratch, 1<<30); err != nil {
		return nil, err
	}
	if err := put("wall_ms", "--wall-min", wall, 60000); err != nil {
		return nil, err
	}
	if len(resources) == 0 {
		return nil, nil
	}
	return resources, nil
}

const resizeUsage = "usage: fab job resize JOB [--cores N] [--wall-min M]  (cores between 1 and the cores the job asked; " +
	"the wall in minutes from its start, raised only)"

func resizeFields(argv []string) (map[string]any, []string, error) {
	cores, hasCores, argv, err := take(argv, "--cores")
	if err != nil {
		return nil, nil, err
	}
	wall, hasWall, rest, err := take(argv, "--wall-min")
	if err != nil {
		return nil, nil, err
	}
	if len(rest) != 0 {
		return nil, rest, errors.New("fab job resize: unknown argument(s): " + strings.Join(rest, " ") + "; it takes --cores N and --wall-min M")
	}
	if !hasCores && !hasWall {
		return nil, rest, errors.New(resizeUsage)
	}
	fields := map[string]any{}
	if hasCores {
		n, perr := strconv.Atoi(strings.TrimSpace(cores))
		if perr != nil || n < 1 {
			return nil, rest, errors.New(resizeUsage)
		}
		fields["cores"] = n
	}
	if hasWall {
		f, perr := strconv.ParseFloat(strings.TrimSpace(wall), 64)
		if perr != nil {
			return nil, rest, errors.New("fab: --wall-min is not a number")
		}
		if math.IsNaN(f) || math.IsInf(f, 0) || f <= 0 {
			return nil, rest, errors.New("fab: --wall-min is minutes above 0")
		}
		fields["wall_ms"] = int64(f * 60000)
	}
	return fields, rest, nil
}

// isDir is os.path.isdir for the --ref/repo_dir resolution.
// notACheckout is the answer when the folder a job would ship is not in a git checkout. git's own stderr
// ("fatal: not a git repository ... GIT_DISCOVERY_ACROSS_FILESYSTEM") named neither the cause in fab's terms
// nor the next step (fleet/naive-r5), so it is not passed through.
func notACheckout(repoFlag string) string {
	if repoFlag != "" {
		return fmt.Sprintf("fab: --repo %s is not a git checkout or a folder inside one; a job ships a checkout's tree. "+
			"Pass the folder of a checkout to --repo. Nothing was sent.", repoFlag)
	}
	where := "this folder"
	if cwd, err := os.Getwd(); err == nil {
		where += " (" + cwd + ")"
	}
	return "fab: " + where + " is not inside a git checkout; a job ships a checkout's tree. " +
		"Run it from inside a checkout, or pass --repo DIR. Nothing was sent."
}

func isDir(path string) bool {
	st, err := os.Stat(path)
	return err == nil && st.IsDir()
}

// ------------------------------------------------------------- job

// jobHelp is `fab job --help`, `fab job help` and each verb's --help: every verb with what it does, resize included.
// They printed only "name a job", and only a bare `fab job` named resize (fleet/naive-r8 task 15).
const jobHelp = `usage: fab job VERB JOB [--project P]
  fab job get JOB [--json]         the job as JSON: state, node, resources and grant (the cores it holds now);
                                   --json changes nothing, the record is JSON already
  fab job show JOB                 the same record get prints (a synonym for get)
  fab job state JOB                the job's one word: its state (RUNNING, SUCCEEDED, ...)
  fab job wait JOB [--timeout SECONDS] [--json]   follow it to the end; exits with its result. --timeout SECONDS ends the
                                   wait after SECONDS with exit 124 and the last observed job state; the
                                   follow goes on from there: fab job wait JOB again. It ends with one line of how
                                   it ended (a FAILED job: the failing lines too) and the way to the log;
                                   --json prints the record whole.
  fab job log JOB                  its log (fab log JOB -n N prints the last N lines)
  fab job log JOB --attempt ID     the log of one attempt: a job a restart or a lost node began again has one for each,
                                   and fab job log JOB prints the last one's and names the others
  fab job log JOB [--offset N] --follow   its log from byte N on as it grows, to the job's end; exits with its result
  fab job log JOB --offset N [--bytes M]   the log file on its node from byte N, to N+M or its end
                                   (the stored log keeps only its last log.tail_bytes); --size prints its bytes
  fab job list [--limit N] [--before ROW] [--running]   this project's jobs, newest first; --running only the live
                                   ones (queued through CANCEL_REQUESTED); any other word is refused. One answer
                                   holds at most fabd's read.page_rows: a cut one names, on stderr, the --before
                                   that goes on, or since when fabd's own record is whole
  fab job list --since 24h (or 7d, 14d)  also the finished jobs older than fabd's own record; takes no --running,
                                   --waiting, --before or --submitted-by
                                   A long command is cut in a list (command_truncated: true in --json): read it
                                   whole with fab job get JOB, and do not filter a list by command text alone
  fab job list --waiting           this project's waiting jobs, one line each with why it waits
  fab job list --failed [--json]   failed jobs, a line each: when, node, seat, lane, why and the ready log command;
                                   --json prints the records whole
  fab job cancel JOB [--generation G] [--reason TEXT]   stop it; another seat's job needs --reason; gate jobs need their generation
  fab job resize JOB --cores N     move a RUNNING job's cores, between 1 and the cores it asked; a shrink lowers
                                   its CPU share (CPUWeight), a hard cap only where the node sets a CPUQuota; asked
                                   before the job has a node, it is recorded and applies at start
  fab job resize JOB --wall-min M  raise a job's wall to M minutes from its start, never lower nor under the
                                   time it has run, at most job.wall_extend_max_min; --cores may go with it
  fab job priority JOB CLASS       put your own waiting job in another class: p0, normal or background
  fab job reconcile JOB --decision not-started|failed   settle a launch fabd could not observe
  fab job artifacts JOB            fetch its result files, into .fab-artifacts/JOB here
  fab job artifacts JOB --file PATH [--to FILE]   only that one file, into FILE or .fab-artifacts/JOB.files/PATH
                                   -- they come back only if --artifact PATH named them when the job started:
                                   name each file or folder, one --artifact per file or folder
  fab job top JOB [--json]         what a RUNNING job's processes are doing on its node, no ssh: cpu.max,
                                   CPUWeight, cpu.stat, cpu/io/memory pressure, the busiest processes over one
                                   1 s sample and the busiest one's threads
fab status lists job ids.`

// jobEnding is one line of a followed job: its state word, what it ran on, then how it ended (exit code, failure class,
// fabd's reason).
func jobEnding(job string, rec map[string]any) string {
	line := "job " + job + " ended: " + fabd.Str(rec["state"])
	if red := fabd.Str(rec["tests_red"]); red != "" {
		line += ", " + red
	}
	if box := fabd.Str(rec["node"]); box != "" {
		line += ", on " + box
	}
	if tree := fabd.Str(rec["tree"]); tree != "" {
		line += ", tree " + tree[:min(12, len(tree))]
	}
	code, exited := fabd.NumIntOK(rec["exit_code"])
	if exited && code >= 0 {
		line += fmt.Sprintf(", exit %d", code)
	}
	signal := map[int64]string{137: "SIGKILL", 143: "SIGTERM"}[int64(code)]
	if class := fabd.Str(rec["failure_class"]); class == "infra" && exited && signal != "" && fabd.Str(rec["reason"]) == "" {
		// fabd keeps such an end off the test's account because it cannot tell who sent the signal; that is no finding about the box.
		line += ", the code " + signal + " leaves; fab saw no cause and does not know who sent one (the command itself, another process or the box)"
	} else if class != "" {
		// The wire class "test" means the job owns the verdict, not that a
		// test ran. A compiler or command may use up its wall before testing.
		if class == "test" {
			class = "job"
		}
		line += ", " + class + " failure"
	}
	if why := fabd.Str(rec["reason"]); why != "" {
		line += ": " + why
	}
	// fabd began it again: what the command does outside its checkout may be done twice, and the end alone does not show it.
	if ran, _ := rec["attempt_history"].([]any); len(ran) > 1 {
		before, _ := ran[len(ran)-2].(map[string]any)
		nth := int64(len(ran)) // the history keeps only its newest rows; attempt_seq counts them all
		if seq, ok := fabd.NumIntOK(rec["attempt_seq"]); ok {
			nth = max(nth, int64(seq))
		}
		line += fmt.Sprintf("; this was attempt %d, the one before it ended on %s: %s", nth, fabd.PyStr(before["node"]), fabd.PyStr(before["reason"]))
	}
	return line
}

// sayWhyEnded ends a printed log with the line that says why the job ended, where its record gives a reason and it did
// not succeed: fabd's own stops (SILENT, a limit) print nothing into the log, so its end read as a run cut off without a
// word (job_86ae5a80306f6e8fda150f3e).
func sayWhyEnded(job string, doc map[string]any) bool {
	if !fabd.Truthy(doc["terminal"]) || fabd.Str(doc["reason"]) == "" || fabd.Str(doc["state"]) == "SUCCEEDED" {
		return false
	}
	fmt.Printf("\nfab: %s\n", jobEnding(job, doc))
	return true
}

func printFailingLines(binding *fabd.Binding, project, job string) {
	var buf strings.Builder
	if err := fabd.LastLines(binding, project, job, 60, &buf); err != nil {
		return
	}
	inFailuresBlock := false
	for _, line := range strings.Split(buf.String(), "\n") {
		trimmed := strings.TrimSpace(line)
		if trimmed == "failures:" {
			inFailuresBlock = true
			fmt.Println(line)
			continue
		}
		if inFailuresBlock {
			if strings.HasPrefix(line, "    ") && len(strings.Fields(trimmed)) == 1 {
				fmt.Println(line)
				continue
			}
			inFailuresBlock = false
		}
		if isFailingLine(line) {
			fmt.Println(line)
		}
	}
}

// isFailingLine reads cargo's and Go's failing lines: the `failures:` header, the `test <name> ... FAILED` line, the
// `--- FAIL:` line, and the `test result:` summary. A panic's own line and the `---- <name> stdout ----` header are
// kept too, so the failing test's name and its words stand together.
func isFailingLine(line string) bool {
	trimmed := strings.TrimSpace(line)
	switch {
	case trimmed == "failures:",
		strings.HasPrefix(trimmed, "test result:"),
		strings.HasPrefix(trimmed, "---- "),
		strings.HasPrefix(trimmed, "thread '"),
		strings.HasPrefix(trimmed, "note: run with"),
		strings.Contains(trimmed, " ... FAILED"),
		strings.HasPrefix(trimmed, "--- FAIL:"),
		strings.HasPrefix(trimmed, "FAIL\t"),
		strings.HasPrefix(trimmed, "error: test failed"):
		return true
	}
	return false
}

func cmdJob(argv []string) int { return cmdJobWaiting(argv, false) }

var jobWordsOfOtherPrograms = map[string]string{
	"logs":     "fab job log JOB",
	"artifact": "fab job artifacts JOB",
	"files":    "fab job artifacts JOB",
	"view":     "fab job show JOB",
	"why":      "fab job show JOB",
	"stop":     "fab job cancel JOB",
	"ls":       "fab job list",
	"run":      "fab test",
	"submit":   "fab test",
}

// jobWordNamesVerb says whether a typed word is one of those words.
func jobWordNamesVerb(word string) (string, bool) {
	want, ok := jobWordsOfOtherPrograms[word]
	return want, ok
}

// jobWordRefusal is one line that names the call and carries the words behind it as typed: `fab job logs job_x --offset 5`
// names `fab job log job_x --offset 5`, `fab job run -- cargo build` names `fab test -- cargo build`. JOB stands in the
// open place where no job was typed. Exit 2, as every usage refusal is.
func jobWordRefusal(rest []string, want string) int {
	job := "JOB" // the job stands in the open place where a typed job would
	kept := rest // the rest of the line, carried as typed
	words := strings.Fields(want)
	if strings.Contains(want, "JOB") { // log, artifacts, show, cancel: a typed job stands in the open place
		if len(rest) > 0 && !strings.HasPrefix(rest[0], "-") {
			job = rest[0]
			kept = rest[1:] // the job itself stands there; the rest is carried as typed
		}
		for i, word := range words {
			if word == "JOB" {
				words[i] = job
			}
		}
	}
	return refuseUsage("fab job: " + "`" + strings.Join(append(words, kept...), " ") + "`")
}

// cutJobID is a job id that lost its last characters: fabd's hold 24 after job_.
var cutJobID = regexp.MustCompile("^job_[0-9a-f]{12,23}$")

// wholeJobID is the job a cut id means, for a verb that only reads. fabd answers it, to job.get alone, when exactly one job
// of the project starts so; the line above the answer names that job.
func wholeJobID(binding *fabd.Binding, project, job string) (string, error) {
	if !cutJobID.MatchString(job) {
		return job, nil
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.get", Fields: map[string]any{"project": project, "job": job}}, "")
	if err != nil {
		return "", err
	}
	doc, _ := reply["job"].(map[string]any)
	return readAs(job, doc), nil
}

func readAs(job string, doc map[string]any) string {
	whole := fabd.Str(doc["job_id"])
	if !cutJobID.MatchString(job) || whole == job || !strings.HasPrefix(whole, job) {
		return job
	}
	errf("%s is cut: read as %s, the one job of this project that starts so", job, whole)
	return whole
}

func dropNoopJSON(rest []string) []string {
	kept := make([]string, 0, len(rest))
	for _, word := range rest {
		if word != "--json" {
			kept = append(kept, word)
		}
	}
	return kept
}

// cmdJobWaiting is client.py's cmd_job(argv, wait_cancel): waitCancel (`fab kill` under the runner dialect) holds a cancel's
// zero to the job's end (withdrawalStands).
func cmdJobWaiting(argv []string, waitCancel bool) int {
	if len(argv) == 0 {
		return die("usage: fab job get|show|state|wait|log|list|cancel|kill|resize|priority|reconcile|artifacts|top JOB [--project P]; fab job --help says what each does")
	}
	verb := argv[0]
	if want, ok := jobWordNamesVerb(verb); ok {
		return jobWordRefusal(argv[1:], want)
	}
	if verb == "list" {
		return fabclient.Run(append([]string{"job"}, argv...))
	}
	if verb == "log" && keptHandsOff("job", argv) {
		return fabclient.Run(append([]string{"job"}, argv...))
	}
	argv = argv[1:]
	if verb == "kill" {
		verb = "cancel"
		waitCancel = true
	}
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	projectFlag, _, argv, err := take(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	key, _, argv, err := take(argv, "--key")
	if err != nil {
		return die(err.Error())
	}
	if key == "" {
		key = fabd.NewKey() // minted for every verb, printed only by two
	}
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	project := projectFlag
	if project == "" {
		project = binding.Project
	}
	var generation string
	var hasGeneration bool
	var reason string
	if verb == "cancel" {
		argv = expandEquals(argv, "--generation", "--reason")
		generation, hasGeneration, argv, err = take(argv, "--generation")
		if err != nil {
			return die(err.Error())
		}
		reason, _, argv, err = take(argv, "--reason")
		if err != nil {
			return die(err.Error())
		}
	}
	var job string
	if slices.Contains([]string{"get", "show", "status", "state", "wait", "log"}, verb) {
		// Options that take a value: the next word is the value, not the job. Built from the flags the verb switches
		// below already take (via take/flag, which the parity test's AST walk harvests) plus tailWords, so no flag
		// name is written as a literal here that the walk would read as a new flag of this function.
		takesValue := func(word string) bool {
			switch word {
			case "--timeout", "--offset", "--bytes", "--attempt", "--project", "--client-root", "--key":
				return true
			}
			return slices.Contains(tailWords, word)
		}
		job = ""
		// First pass: find the job (first non-option word that is not a value).
		skipNext := false
		for _, word := range argv {
			if skipNext {
				skipNext = false
				continue
			}
			if strings.HasPrefix(word, "-") {
				if takesValue(word) {
					skipNext = true
				}
				continue
			}
			job = word
			break
		}
		// Second pass: remove the job word from argv, keeping everything else in order.
		if job != "" {
			removed := false
			newArgv := make([]string, 0, len(argv))
			for _, word := range argv {
				if !removed && word == job {
					removed = true
					continue
				}
				newArgv = append(newArgv, word)
			}
			argv = newArgv
		}
	} else {
		job = ""
		if len(argv) > 0 && !strings.HasPrefix(argv[0], "-") {
			job = argv[0]
			argv = argv[1:]
		}
	}

	classifyJobErr := func(err error) int { return classifyJobErr(fabd.NotYourJob(err, project, job)) }

	if job == "" {
		return refuseUsage("fab job " + verb + ": name a job")
	}
	switch verb {
	case "get", "show", "status", "state", "wait", "log": // never a verb that writes
		if job, err = wholeJobID(binding, project, job); err != nil {
			return classifyJobErr(err)
		}
	}
	switch verb {
	case "get", "show", "status": // status is what a caller types for it first: the same read
		compact, rest := flag(argv, "--push-qualification-only")
		// `fab job get` prints the record as JSON already, so --json is a no-op it accepts: a caller that asks for
		// JSON by name (rust/crates/fleetd-gates/src/land/pushtests/job.rs does) is not refused for it.
		rest = dropNoopJSON(rest)
		if len(rest) != 0 {
			return die("fab job " + verb + ": unknown argument(s): " + strings.Join(rest, " ") + "; it takes --push-qualification-only")
		}
		fields := map[string]any{"project": project, "job": job}
		if compact {
			fields["push_qualification_only"] = true
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.get", Fields: fields}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		doc, ok := need(reply, "job")
		if !ok {
			return die("fab: job.get reply carried no job")
		}
		if jobDoc, _ := doc.(map[string]any); jobDoc != nil && !fabd.Truthy(jobDoc["terminal"]) && fabd.Str(jobDoc["placement_note"]) != "" {
			errf("job %s: %s", job, fabd.Str(jobDoc["placement_note"]))
		}
		fabd.StampJobID(doc)
		if jobDoc, _ := doc.(map[string]any); jobDoc != nil {
			if ended, said := jobDoc["terminal"].(bool); said && !ended {
				// The watchdog exposes the same line for follow and inside its timed observation.
				// Keep the structured attempt and timestamp, but say the line only once.
				unread, _ := jobDoc["node_unread"].(map[string]any)
				if why := fabd.Str(unread["reason"]); why != "" && why == fabd.Str(jobDoc["reason"]) {
					delete(unread, "reason")
				}
				jobDoc["wait_for_it"] = "not ended: `fab job wait " + job + "` waits for its end in one call and exits with its result; where your harness runs a command in the background, run that there and do not ask again"
			}
		}
		dumpIndent1(doc)
		return 0
	case "state":
		if len(argv) != 0 {
			return die("fab job state: unknown argument(s): " + strings.Join(argv, " ") + "; it takes no option")
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.get", Fields: map[string]any{"project": project, "job": job}}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		doc, ok := need(reply, "job")
		if !ok {
			return die("fab: job.get reply carried no job")
		}
		jobDoc, _ := doc.(map[string]any)
		if jobDoc == nil {
			return die("fab: job.get reply carried no job")
		}
		fmt.Println(fabd.Str(jobDoc["state"]))
		return 0
	case "wait":
		// --timeout SECONDS ends the wait there: report the last observed job state and exit 124.
		timeout, hasTimeout, rest, err := take(argv, "--timeout")
		if err != nil {
			return die(err.Error())
		}
		asJSON, rest := flag(rest, "--json")
		rest = dropNoopJSON(rest)
		if len(rest) != 0 {
			return die("fab job wait: unknown argument(s): " + strings.Join(rest, " ") + "; it takes --timeout SECONDS and --json")
		}
		deadline := time.Time{}
		if hasTimeout {
			secs, perr := strconv.ParseFloat(strings.TrimSpace(timeout), 64)
			if perr != nil || math.IsNaN(secs) || math.IsInf(secs, 0) || secs <= 0 {
				return die("fab: --timeout is a number of seconds above 0")
			}
			deadline = time.Now().Add(time.Duration(secs * float64(time.Second)))
		}
		final, err := fabd.FollowUntil(binding, project, job, false, deadline)
		if errors.Is(err, fabd.ErrWaitDeadline) {
			errf("%s", fabd.WaitDeadlineMessage(job, timeout, final))
			return 124
		}
		if err != nil {
			return classifyJobErr(err)
		}
		fabd.StampJobID(final)
		if !asJSON && fabd.Str(final["state"]) == "FAILED" {
			fmt.Println(jobEnding(job, final))
			printFailingLines(binding, project, job)
			errf("fab job log %s > FILE", job)
			return fabd.ExitFor(final)
		}
		if !asJSON {
			if tests := fabd.TestSummaryLine(final); tests != "" {
				fmt.Println(tests)
			}
			fmt.Printf("fab job log %s > FILE\n", job)
		} else {
			dumpIndent1(final)
		}
		// The record ends in fields, not in an answer: the verdict is the last line, on stderr beside the JSON.
		errf("%s", jobEnding(job, final))
		return fabd.ExitFor(final)
	case "log":
		offset, hasOffset, rest, err := take(argv, "--offset")
		if err != nil {
			return die(err.Error())
		}
		count, hasCount, rest, err := take(rest, "--bytes")
		if err != nil {
			return die(err.Error())
		}
		attempt, hasAttempt, rest, err := take(rest, "--attempt")
		if err != nil {
			return die(err.Error())
		}
		if hasAttempt && attempt == "" {
			return die("fab job log: --attempt names an attempt of the job")
		}
		size, rest := flag(rest, "--size")
		if len(rest) != 0 {
			last := ""
			if slices.Contains(tailWords, rest[0]) {
				last = ". For its last N lines: fab log " + job + " -n N"
			}
			return die("fab job log: unknown argument(s): " + strings.Join(rest, " ") + "; it takes --attempt ID, --offset N, --bytes M and --size" + last)
		}
		if hasOffset || hasCount || size {
			return printNodeLog(binding, project, job, attempt, offset, count, hasCount, size, os.Stdout)
		}
		printed := &countingWriter{to: os.Stdout}
		if err := fabd.PrintLog(binding, project, job, attempt, printed, os.Stderr); err != nil {
			return classifyJobErr(err)
		}
		if hasAttempt {
			return 0 // it ended, whatever its job does now
		}
		// A running job's log holds no more than it has printed: say so, or its banner reads as all it ever said.
		if reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.get", Fields: map[string]any{"project": project, "job": job}}, ""); err == nil {
			if doc, _ := reply["job"].(map[string]any); doc != nil {
				if words := unfinishedLog(job, doc); words != "" {
					errf("%s", words)
				} else if sayWhyEnded(job, doc) {
					return 0
				} else if printed.n == 0 && fabd.Truthy(doc["terminal"]) {
					errf("this log is empty: %s", jobEnding(job, doc))
				}
			}
		}
		return 0
	case "cancel":
		rest := argv
		if len(rest) != 0 {
			return die("fab job cancel: unknown argument(s): " + strings.Join(rest, " "))
		}
		fields := fabd.CancelFields(project, job, key, reason)
		if hasGeneration {
			fields["generation"] = generation
		}
		errf("key %s", key)
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.cancel", Fields: fields}, key)
		var nothing *fabd.Unchanged
		switch {
		case waitCancel && errors.As(err, &nothing):
			return die("fab: job " + job + " had already ended; nothing was stopped")
		case err != nil:
			return classifyJobErr(err)
		default:
			state, ok := need(reply, "state")
			if !ok {
				return die("fab: job.cancel reply carried no state")
			}
			fmt.Println(fabd.PyStr(state))
			if whose := fabd.Str(reply["whose"]); whose != "" {
				errf("%s", whose)
			}
			// A saved request isn't a confirmed stop. Keep stdout machine-readable and
			// let legacy kill verify withdrawal below, even on a replay of this key.
			if fabd.Str(state) == "CANCEL_REQUESTED" {
				pending := fabd.Str(reply["cancel_pending"])
				if pending == "" {
					doc, _ := reply["job"].(map[string]any)
					pending = fabd.Str(doc["cancel_pending"])
				}
				if strings.TrimSpace(pending) != "" {
					errf("job %s: cancellation accepted; %s", job, pending)
				}
			}
		}
		if waitCancel {
			stands, err := withdrawalStands(binding, project, job)
			if err != nil {
				return classifyJobErr(err)
			}
			if !stands {
				errf("job %s withdrawal UNKNOWN; cancellation accepted, but its end is not established", job)
				return fabd.UnknownExit()
			}
		}
		return 0
	case "resize":
		// A running job's grant moves between 1 and its ask, and its wall is raised (minutes from its start, never lowered):
		// the reply is the node's line, the kernel's read-back, and fabd's line for the wall.
		fields, _, err := resizeFields(argv)
		if err != nil {
			return die(err.Error())
		}
		fields["project"], fields["job"] = project, job
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.resize", Fields: fields}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		if _, asked := fields["wall_ms"]; asked {
			if _, raised := reply["wall_ms"]; !raised {
				// A fabd from before --wall-min moves the cores and drops the wall without a word: say so, never "raised".
				return die("fab: fabd raised no wall: it predates `fab job resize --wall-min`")
			}
		}
		said, ok := need(reply, "said")
		if !ok {
			return die("fab: job.resize reply carried no said")
		}
		fmt.Println(fabd.PyStr(said))
		return 0
	case "artifacts":
		path, asked, argv, err := take(argv, "--file")
		if err != nil {
			return die(err.Error())
		}
		to, named, argv, err := take(argv, "--to")
		if err != nil {
			return die(err.Error())
		}
		if len(argv) != 0 {
			return die("fab job artifacts: unknown argument(s): " + strings.Join(argv, " ") + "; it takes --file PATH [--to FILE]")
		}
		if (asked && path == "") || (named && (!asked || to == "")) {
			return die("fab job artifacts: --file PATH names one file of the job's artifacts, and --to FILE goes with it")
		}
		say := func(m string) { errf("%s", m) }
		if asked && !fabd.FetchArtifact(binding, project, job, path, to, say) || !asked && !fabd.FetchArtifacts(binding, project, job, say) {
			return fabd.ExitArtifact
		}
		return 0
	case "top":
		// A RUNNING job's cgroup read on its node (fabd op job.top): the rendered text, or the reading with --json.
		asJSON, rest := flag(argv, "--json")
		if len(rest) != 0 {
			return die("fab job top: unknown argument(s): " + strings.Join(rest, " "))
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.top", Fields: map[string]any{
			"project": project, "job": job,
		}}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		if asJSON {
			doc, ok := need(reply, "top")
			if !ok {
				return die("fab: job.top reply carried no top")
			}
			dumpIndent1(doc)
			return 0
		}
		text, ok := need(reply, "text")
		if !ok {
			return die("fab: job.top reply carried no text")
		}
		fmt.Print(fabd.PyStr(text))
		return 0
	case "reconcile":
		// decision = _take("--decision") or (argv.pop(0) if argv else
		// None): an empty --decision falls through to the positional, which is
		// never a flag word; what is left over is refused by name, as every fab job verb does.
		decision, _, rest, err := take(argv, "--decision")
		if err != nil {
			return die(err.Error())
		}
		if decision == "" && len(rest) > 0 && !strings.HasPrefix(rest[0], "-") {
			decision = rest[0]
			rest = rest[1:]
		}
		if len(rest) != 0 {
			return die("fab job reconcile: unknown argument(s): " + strings.Join(rest, " ") + "; it takes --decision not-started|failed")
		}
		var decisionVal any
		if decision != "" {
			decisionVal = decision
		}
		errf("key %s", key)
		_, err = fabd.CallRetrying(binding, proto.Request{Op: "job.reconcile", Fields: map[string]any{
			"project": project, "job": job, "key": key, "decision": decisionVal,
		}}, key)
		if err != nil {
			return classifyJobErr(err)
		}
		fmt.Println("RECONCILED")
		return 0
	}
	return die("fab job: unknown verb " + verb)
}

// ------------------------------------------------------------- config

func cmdConfig(argv []string) int {
	verb := "get"
	if len(argv) > 0 && !strings.HasPrefix(argv[0], "-") {
		verb = argv[0]
		argv = argv[1:]
	}
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	projectFlag, _, argv, err := take(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	filePath, whole, argv, err := take(argv, "--file")
	if err != nil {
		return die(err.Error())
	}
	key, _, argv, err := take(argv, "--key")
	if err != nil {
		return die(err.Error())
	}
	until, timed, argv, err := take(argv, "--until")
	if err != nil {
		return die(err.Error())
	}
	base, based, argv, err := take(argv, "--base-revision")
	if err != nil {
		return die(err.Error())
	}
	// Every word is judged before the first call: client.py dropped what it did not know, so a write asked to end by itself
	// would have been made with no end.
	fields := map[string]any{}
	switch {
	case slices.ContainsFunc(argv, func(a string) bool { return strings.HasPrefix(a, "--") }):
		return die("fab config: unknown argument(s): " + strings.Join(argv, " "))
	case verb == "get" && len(argv) == 1 && !strings.HasPrefix(argv[0], "-") && !whole && !timed && !based:
		// `fab config get KEY` reads the key from fabd's service-wide settings.
		fields["key"] = argv[0]
	case verb == "get" && (len(argv) > 0 || whole || timed || based):
		return die("fab config get: reads only --project and --client-root, and only this project's fabd config. " +
			"For the fleet's own settings, which is what a KEY names: fleet settings get KEY")
	case verb == "set" && whole && (len(argv) > 0 || timed):
		return die("fab config set: --file replaces the whole document; --until and SECTION.KEY VALUE write one setting without it")
	case verb == "set" && !whole:
		if len(argv) != 2 {
			return die("fab config set: name one setting as SECTION.KEY VALUE, or --file FILE")
		}
		var value any = argv[1] // a word that is no JSON is text
		if json.Valid([]byte(argv[1])) {
			if value, err = decodeDoc(argv[1]); err != nil {
				return die("fab config set: " + err.Error())
			}
		}
		fields["path"], fields["value"] = argv[0], value
		if timed {
			fields["until"] = until
		}
	}
	if based {
		n, err := strconv.ParseUint(base, 10, 53)
		if err != nil {
			return die("fab config set: --base-revision must be a whole number")
		}
		fields["base_revision"] = n
	}
	if key == "" {
		key = fabd.NewKey()
	}
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	project := projectFlag
	if project == "" {
		project = binding.Project
	}

	switch verb {
	case "get":
		if k, hasKey := fields["key"]; hasKey {
			ks, ok := k.(string)
			if !ok {
				return die("fab config get: key must be a string")
			}
			// `fab config get KEY`: first read the project's config doc; if KEY is there, print it.
			// Only else ask fabd for that service-wide key.
			projReply, err := fabd.CallRetrying(binding, proto.Request{Op: "config.get", Fields: map[string]any{
				"project": project,
			}}, "")
			if err != nil {
				return classifyJobErr(err)
			}
			if inForce, ok := projReply["in_force"]; ok {
				if v := lookupKey(inForce, ks); v != nil {
					fmt.Printf("%s = %v\n", ks, v)
					return 0
				}
			}
			// Not in the project's config; ask fabd for the service-wide value.
			reply, err := fabd.CallRetrying(binding, proto.Request{Op: "config.get", Fields: map[string]any{
				"key": ks,
			}}, "")
			if err != nil {
				return classifyJobErr(err)
			}
			dumpIndent1(reply)
			return 0
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "config.get", Fields: map[string]any{
			"project": project,
		}}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		dumpIndent1(reply) // the flat reply, {"ok":true,...} and all
		return 0
	case "set":
		if whole {
			data, err := os.ReadFile(filePath)
			if err != nil {
				return die(err.Error())
			}
			if fields["doc"], err = decodeDoc(string(data)); err != nil {
				return die("fab: --file is not JSON")
			}
		}
		fields["project"], fields["key"] = project, key
		errf("key %s", key)
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "config.set", Fields: fields}, key)
		if err != nil {
			return classifyJobErr(err)
		}
		replayed, ok := need(reply, "replayed")
		if !ok {
			return die("fab: config.set reply carried no replayed")
		}
		// {"revision": reply.get("revision"), "replayed": reply["replayed"]}
		// — .get allows null, the direct index does not.
		said := pyOrdered{{"revision", reply["revision"]}, {"replayed", replayed}}
		if ends, ok := reply["until"]; ok {
			said = append(said, pyOrdered{{"until", ends}}...)
		}
		fmt.Println(pyJSON(said, 0))
		return 0
	}
	return die("fab config: unknown verb " + verb)
}

// ------------------------------------------------------------- settings
//
// `fabc settings <tail>` forwards the old `fab settings` surface to
// fleetd (product "fab"). The tail is never flag-parsed here: --because,
// --project, --all and --owner-said belong to fleetd's ported
// cmd_settings. Only this client's own transport flags are lifted out:
// --sock/--timeout/--key-file, in "--flag value" or "--flag=value" form,
// last wins. `set`/`revert` tails take the mutating op; everything else
// (including no tail — bare `fab settings` lists every key) is a read.

func cmdSettings(args []string) int {
	path, kf, op, timeout, argv := sock.SettingsTail(args)
	if path == "" {
		path = sock.Resolve()
	}
	if path == "" {
		errf("no fleetd socket path (set FLEETD_SOCK)")
		return fabd.ExitRefused
	}
	if kf == "" {
		kf = os.Getenv("FLEETD_KEY_FILE")
	}
	if kf == "" {
		errf("no seat key (pass --key-file or set FLEETD_KEY_FILE)")
		return fabd.ExitRefused
	}
	key, err := seatkey.Load(kf)
	if err != nil {
		errf("%s", err)
		return fabd.ExitRefused
	}
	c, err := sock.DialKey(path, timeout, key)
	if err != nil {
		errf("%s", err)
		return fabd.ExitRefused
	}
	defer c.Close()
	resp, err := c.Call(proto.Request{Op: op, Fields: map[string]any{
		"product": "fab", "argv": argv}}, timeout)
	if err != nil {
		errf("%s", err)
		return fabd.ExitRefused
	}
	if !resp.OK {
		// The detail names what a refused write needs (the capability), so it is printed beside the code.
		errf("%s", resp.Text())
		return fabd.ExitRefused
	}
	return saySettings(resp.Data)
}

// ------------------------------------------------------------- whoami

func cmdWhoami(argv []string) int {
	binding, err := nodeBinding(&argv) // whoami still ignores leftovers
	if err != nil {
		return die(err.Error())
	}
	// identify(): a plain call, not call_retrying, exactly these four
	// keys, nulls for absent.
	reply, err := fabd.Call(binding, proto.Request{Op: "whoami"}, "", 0)
	if err != nil {
		return classifyJobErr(err)
	}
	fmt.Println(pyJSON(pyOrdered{
		{"principal", reply["principal"]}, {"fleet", reply["fleet"]},
		{"name", reply["name"]}, {"domain_id", reply["domain_id"]},
	}, 0))
	return 0
}

// unfinishedLog is what follows `fab job log JOB` of a job that has not ended; "" for an ended or UNKNOWN one.
// tailWords are what a caller types for the last lines of a log; `fab job log` takes none of them.
var tailWords = []string{"-n", "--lines", "--tail"}

type countingWriter struct {
	to io.Writer
	n  int
}

func (w *countingWriter) Write(p []byte) (int, error) {
	n, err := w.to.Write(p)
	w.n += n
	return n, err
}

func unfinishedLog(id string, doc map[string]any) string {
	state, node := fabd.PyStr(doc["state"]), fabd.Str(doc["node"])
	switch {
	case fabd.Truthy(doc["terminal"]) || state == "UNKNOWN":
		return ""
	case state == "ACCEPTED" || state == "DISPATCHED":
		return notStarted(id, state, node)
	}
	since := ""
	if attempts, _ := doc["attempts"].([]any); len(attempts) > 0 {
		last, _ := attempts[len(attempts)-1].(map[string]any)
		if ms, ok := fabd.NumIntOK(last["started_ms"]); ok && ms > 0 {
			since = " since " + time.UnixMilli(ms).Format("3:04 PM MST")
		}
	}
	return fmt.Sprintf("%s is running%s and its log holds no more than the above so far; `fab job log %s --offset 0 --follow` waits and prints the rest", id, since, id)
}
