// fabc — the compiled fabd client: `fab test`, `fab build`, `fab job`,
// `fab config`, `fab status`, `fab tail`, `fab capacity`, `fab land`,
// `fab agreement`, `fabc whoami`.
// A port of fabd/client.py's in-scope verbs onto client/internal/fabd;
// admin and client-init stay on the Python client.
// Same exit codes: the job's own, 94 UNKNOWN (retry with --key),
// 2 refusal, 130 cancelled, 1 usage.
//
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
	"math"
	"os"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/akapug/fleet/client/internal/commandhelp"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

func main() {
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
	// Help is decided here, before any verb runs: no verb parses help itself, so none can act on it (repo-backup
	// --help ran a backup, 11-06; here `fab client-init --help` made a key pair and `fab capacity --help` probed nodes).
	if verb.help != nil {
		if page, ok := verb.help(argv[1:]); ok {
			// job is command-only: help cannot bless a word absent from its
			// own grammar. A real leaf still owns all following job/flag data.
			if argv[0] == "job" && len(argv) > 1 && argv[1] != "help" && !strings.HasPrefix(argv[1], "-") &&
				!slices.Contains(helpSubjects("job", page), "job "+argv[1]) {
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
		help := args
		if len(args) == 2 && supportedReadVerb(domain, args[0]) {
			help = args[1:]
		}
		ok := len(help) == 1 && (help[0] == "--help" || help[0] == "-h" || help[0] == "help")
		return readUsage(domain) + "\n", ok && readUsage(domain) != ""
	}
}

const (
	configUsage    = "usage: fab config [get] | fab config set --file FILE [--key K] [--project P] [--client-root DIR]\nfab config: this project's fabd config, read or replaced whole.\n"
	statusUsage    = "usage: fab status [HOST] [JOB] [--job ID] [--live] [--history | --limit N] [--json] [--project P] [--client-root DIR]\nfab status: the jobs fabd holds for this project, the nodes they run on, and each project's share of the pool.\n"
	capacityUsage  = "usage: fab capacity [HOST...] [--json] [--meter] [--check] [--project P] [--client-root DIR]\nfab capacity: live probes, running load, queue and claimed/used resource meter. --meter: compact view; --check: exit 2 RED, 3 UNKNOWN, 0 OK.\n" + capacityLegend + "\n"
	whoamiUsage    = "usage: fab whoami [--client-root DIR] [--own-connection]\nfab whoami: the fleet and principal this binding authenticates as, from fabd's own answer.\n--own-connection uses a private gateway connection, never a shared master.\n"
	agreementUsage = "usage: fab agreement publish --file FILE [--project P --fabd-repo R]\n"
	trunkUsage     = "usage: fab trunk declare --ref refs/heads/BRANCH [--apply] [--base-revision N] [--key KEY]\n"
	prUsage        = "usage: fleet pr open HEAD --base BASE --tip SHA --title TITLE | reviews NUMBER | merge NUMBER --tip SHA\n"
)

// verbs is fabc's dispatch table, the one place a verb is found and its help answered. A new verb is a row here, and the
// help walk (TestEveryVerbsHelpIsInert) reaches it with no other change.
var verbs map[string]fabVerb

func init() {
	verbs = map[string]fabVerb{
		"gate":           {help: gateHelp, run: cmdGate},
		"ci":             {help: asked(ciUsage), run: cmdCI},
		"derive":         {help: asked(deriveUsage), run: cmdDerive},
		"cell":           {help: asked(cellUsage), run: cmdCell},
		"modules":        {help: asked(modulesUsage), run: func(a []string) int { return cmdInspect("modules", a) }},
		"testset":        {help: asked(testsetUsage), run: func(a []string) int { return cmdInspect("testset", a) }},
		"compose":        {help: asked(composeUsage), run: func(a []string) int { return cmdInspect("compose", a) }},
		"test":           {help: asked(verbHelp("test")), run: func(a []string) int { return cmdTest(a, "TEST") }},
		"build":          {help: asked(verbHelp("build")), run: func(a []string) int { return cmdTest(a, "CARGO_BUILD") }},
		"run":            {help: asked(verbHelp("run")), run: func(a []string) int { return cmdTest(a, "BUILD") }},
		"jest":           {help: asked(helpText), run: func(a []string) int { return cmdJS("jest", a) }},
		"vitest":         {help: asked(helpText), run: func(a []string) int { return cmdJS("vitest", a) }},
		"js":             {help: asked(helpText), run: func(a []string) int { return cmdJS("js", a) }},
		"maint":          {help: asked(helpText), run: cmdMaint},
		"book":           {help: asked(helpText), run: cmdBook},
		"gc":             {help: asked(helpText), run: cmdGc},
		"disk":           {help: asked(helpText), run: cmdDisk},
		"wake":           {help: asked(helpText), run: cmdWake},
		"sleep":          {help: asked(helpText), run: func(a []string) int { return cmdPower("sleep", a) }},
		"down":           {help: asked(helpText), run: func(a []string) int { return cmdPower("down", a) }},
		"up":             {help: asked(helpText), run: func(a []string) int { return cmdPower("up", a) }},
		"want":           {help: asked(helpText), run: cmdWant},
		"job":            {help: asked(jobHelp + "\n"), run: cmdJob},
		"kill":           {help: asked(jobHelp + "\n"), run: func(a []string) int { return cmdOldForm("cancel", a) }},
		"artifacts":      {help: asked(jobHelp + "\n"), run: func(a []string) int { return cmdOldForm("artifacts", a) }},
		"nodes":          {help: asked(nodesUsage), run: cmdNodes},
		"trunk":          {help: asked(trunkUsage), run: func(a []string) int { return cmdWorkflow("trunk", a) }},
		"pr":             {help: asked(prUsage), run: func(a []string) int { return cmdWorkflow("pr", a) }},
		"config":         {help: asked(configUsage), run: cmdConfig},
		"catalog":        {help: asked(catalogUsage), run: cmdCatalog},
		"storage-matrix": {help: asked("usage: fab storage-matrix [--measure] [--json]\n"), run: cmdStorageMatrix},
		"scratch":        {help: asked("usage: fab scratch small|big|durable [--name N]\n       fab scratch restore PATH [--force]\n       fab scratch evicted [--session S] [--json]\nRestore preserves the archive and uncertain recovery candidates; reclamation retains its current writer.\n"), run: cmdScratch},
		"release":        {help: asked("usage: fab release nightly [status] [--target NAME] [--repo PATH] [--trunk REF] [--public URL] [--gh-repo OWNER/NAME]\nStatus is read only. Timer installation: fab release nightly --install-timer [--host HOST]. One night of fleet 0.1's trunk (keeper verdict, fronts built, door mint that selects nothing, census of a flip): fab release nightly run [--target NAME] [--repo PATH] [--trunk REF] [--public URL] [--gh-repo OWNER/NAME] [--hub-dir PATH] [--timer]. Public rehearsal backs up read-only and checks the native export; --hub-dir supplies owner-only local-names.json and private-needles.txt. Never publishes or activates.\n"), run: cmdRelease},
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
	fmt.Fprintln(os.Stderr, "usage: fabc test|build|run|jest|vitest|js|NODE|land|agreement|job|kill|artifacts|nodes|config|status|tail|log|logs|capacity|maint|book|gc|disk|wake|want|whoami|settings|task|work <tail> ...; fabc --help")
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
// `fab jest|vitest|js` are the old runner's thin spellings over a TEST job
// (2026-08-26: jest ran on the laptop because fab had no door). One table:
// the verb names the runner the remote script execs; every other word is
// the job's own flags or the runner's args, unchanged from `fab test`.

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
	"--open-home": true, "--fallback": true, "--help": true, "-h": true}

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

func unknownTestArgs(argv, command []string, defaultKind string) string {
	msg := "fab: unknown argument(s): " + strings.Join(argv, " ")
	if len(command) > 0 || strings.HasPrefix(argv[0], "-") {
		return msg
	}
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
	if i := slices.Index(argv, "--"); i >= 0 {
		command = argv[i+1:]
		argv = argv[:i]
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
	// makes a pin or FAB_EXCLUDE_HOSTS hard, WHY recorded (fabd/client.py reads them the same).
	strict, strictFound, argv, err := take(argv, "--strict")
	if err != nil {
		return die(err.Error())
	}
	if strict != "" && host == "" && len(excludeHosts(os.Getenv("FAB_EXCLUDE_HOSTS"))) == 0 {
		return die("fab: --strict WHY needs --host NODE or FAB_EXCLUDE_HOSTS: it is the reason that pin or exclusion is hard (capability belongs in --require or --role, never --host)")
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
	requires, argv, err := takeAll(argv, "--require")
	if err != nil {
		return die(err.Error())
	}
	// A node data volume the job reads or writes in place, by the name the
	// node inventory declares (fabd/client.py takes it the same way).
	volumes, argv, err := takeAll(argv, "--volume")
	if err != nil {
		return die(err.Error())
	}
	// --cores-max and --cores-exact name a ceiling on the job's threads as
	// well as its share; plain --cores lets it grow into idle cores.
	cores, _, argv, err := take(argv, "--cores")
	if err != nil {
		return die(err.Error())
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
	// An ask is a range: N is its useful most, MIN:MAX names its least too, and
	// --exact WHY places it all or nothing on N (fabd/client.py cores_range).
	exact, exactFound, argv, err := take(argv, "--exact")
	if err != nil {
		return die(err.Error())
	}
	least, cores, err := coresRange(cores)
	if err != nil {
		return die(err.Error())
	}
	ceilingLeast, ceiling, err := coresRange(ceiling)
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
	// The ported gen1 value options also accept --name=value, before the opaque command separator.
	expanded := []string{}
	for _, word := range argv {
		name, value, hasValue := strings.Cut(word, "=")
		if hasValue && (name == "--priority" || name == "--control" || name == "--rerun-since") {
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
	serves, err := servesWords(servesNamed, repoDir)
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
	control, controlFound, argv, err := take(argv, "--control")
	if err != nil {
		return die(err.Error())
	}
	rerunSince, rerunFound, argv, err := take(argv, "--rerun-since")
	if err != nil {
		return die(err.Error())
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
	cacheResults, argv := flag(argv, "--cache-results")
	cacheResults = cacheResults || observed
	focus, argv := flag(argv, "--focus")
	plan, argv := flag(argv, "--plan")
	_, argv = flag(argv, "--independent-of-key") // no key is shared unless asked for
	toolchain, _, argv, err := take(argv, "--isolated-toolchain")
	if err != nil {
		return die(err.Error())
	}
	// The native supervisor owns the selected private or borrowed toolchain.
	if toolchain != "" && toolchain != "private-job-v1" && toolchain != "warm-rust-v1" {
		return die("--isolated-toolchain needs private-job-v1 or warm-rust-v1")
	}
	jobIDFlag, _, argv, err := take(argv, "--job-id") // the runner's name for a run: here, the key that makes a rerun the same run
	if err != nil {
		return die(err.Error())
	}
	treePin, _, argv, err := take(argv, "--tree") // the runner's check that the snapshot is this tree
	if err != nil {
		return die(err.Error())
	}
	inputPath, _, argv, err := take(argv, "--input")
	if err != nil {
		return die(err.Error())
	}
	artifacts, argv, err := takeAll(argv, "--artifact")
	if err != nil {
		return die(err.Error())
	}
	secretNames, argv, err := takeAll(argv, "--secret")
	if err != nil {
		return die(err.Error())
	}
	for _, moved := range []string{"--min-core-speed", "--isolated-limits", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree"} {
		if slices.Contains(argv, moved) {
			return die("fab: " + moved + " is handled by this release's bin/fabc native launcher, not the compiled client directly")
		}
	}
	// --quiet-node: the job measures time (a FLEET_TEST_QUIET module), so fabd starts it only on a node whose measured
	// load per thread is within placement.timing_max_load_per_thread, as fabd/client.py sends it.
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
	var detach, asJSON, quiet, openHome, cancelOnExit bool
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
	// --isolated-home is the default here; accepted so a command line moves
	// over unchanged. flag() removes one occurrence, as _flag does.
	_, argv = flag(argv, "--isolated-home")
	// `fab build` with no `--` is cargo build plus the words left over, which
	// are cargo's own flags; the job stays a BUILD. Words after `--` are the
	// command's, never cargo's, and `fab run` takes no sugar (fabd/client.py
	// reads default_kind CARGO_BUILD the same way).
	if defaultKind == "CARGO_BUILD" {
		if len(command) == 0 {
			command, argv = append([]string{"cargo", "build"}, argv...), nil
		}
		defaultKind = "BUILD"
		if kind == "CARGO_BUILD" {
			kind = "BUILD"
		}
	}
	if len(argv) > 0 {
		return die(unknownTestArgs(argv, command, defaultKind))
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

	// repo_dir = _git(repo_dir, "rev-parse", "--show-toplevel") if ref is
	// None or isdir(repo_dir) else None. "ref is None" is --ref ABSENT —
	// --ref "" is falsy but not None, so it still takes the isdir path.
	// The else leaves repo_dir None in Python; here "" makes every later
	// git call fail the way _git(None) does — exit 1 either way.
	// `--ref +COMMIT:REF` is the old runner's carrier, not the commit to test: COMMIT rides beside the snapshot and the
	// job's room holds it as REF (gen 2's trunk keeper ships its module-data audit engine so; 11-08 every keeper run read
	// "git rev-parse failed: Needed a single revision" and judged nothing). The tip stays the checkout's own.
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
	if (cacheResults || rerunFound || pushFound) && !controlFound {
		dirt, err := fabd.Git(repoDir, "status", "--porcelain", "--untracked-files=normal")
		if err != nil {
			return die(err.Error())
		}
		if dirt != "" {
			return die("fab: native observations/push qualification require a clean committed checkout (or --control main)")
		}
	}
	var tip, tree string
	if ref != "" {
		tip, err = fabd.Git(repoDir, "rev-parse", "--verify", ref+"^{commit}")
		if err != nil {
			return die(err.Error())
		}
		tree, err = fabd.Git(repoDir, "rev-parse", tip+"^{tree}")
		if err != nil {
			return die(err.Error())
		}
		if repoDir != "" {
			if tip, err = fabd.ShallowSafe(repoDir, tip, tree); err != nil {
				return die(err.Error())
			}
		}
	} else {
		// One git start reads HEAD, its tree, the git dir and the shallow flag (fabd.SnapshotSafe).
		tip, tree, err = fabd.SnapshotSafe(repoDir)
		if err != nil {
			return die(err.Error())
		}
	}

	if treePin != "" && treePin != tree {
		return die(fmt.Sprintf("fab: this snapshot's tree is %s, and --tree names %s", tree, treePin))
	}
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

	// The protected region: ship, submit, follow, log — Unreachable and
	// Refused are the only answers with their own exit codes; everything
	// else (git, a missing receipt field) exits 1 inside the same try.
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
	if priorityFound {
		fields["priority"] = priority
	}
	if !noSupersede && !plan && kind != "LAND" {
		if supersedeMark == "" {
			lane, _ := serves["lane"].(string)
			supersedeMark = supersedeKey(repoDir, command, ref, lane)
		}
		if supersedeMark != "" {
			fields["supersede_key"] = supersedeMark
		}
	}
	if serves != nil {
		fields["serves"] = serves
	}
	if controlFound {
		fields["control"] = control
	}
	if cacheResults {
		fields["cache_results"] = true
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
	if rerunFound {
		since, err := fabd.Git(repoDir, "rev-parse", "--verify", rerunSince+"^{commit}")
		if err != nil {
			return die(err.Error())
		}
		if _, err := fabd.ShipSource(binding, repoDir, project, repoID, since, say); err != nil {
			return classifyTestErr(err, key)
		}
		fields["rerun_since"] = since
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
	if !cancelOnExit && fabd.KeepOnLoss(binding) {
		// Server-first rollout: old servers refuse this field rather than silently admit unbounded kept work.
		fields["keep_on_loss"] = true
		if !detach {
			// This client follows the job: fabd reaps it once no follower has read it for client.lost_grace_s.
			fields["attached"] = true
		}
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
	// The seat's FAB_EXCLUDE_HOSTS rides with the request, as fabd/client.py
	// sends it; the server refuses to place on any named node (fleet/682).
	if excluded := excludeHosts(os.Getenv("FAB_EXCLUDE_HOSTS")); len(excluded) > 0 {
		placement["exclude_hosts"] = excluded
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
		digest, err := shipInput(binding, project, repoID, inputPath, say)
		if err != nil {
			return classifyTestErr(err, key)
		}
		fields["input"] = digest
	}
	if len(artifacts) > 0 {
		fields["artifacts"] = artifacts
	}
	if len(secretNames) > 0 {
		fields["secrets"] = secretNames
	}

	reply, err := submitRetrying(binding, fields, key)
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
	rememberJobRoot(jobID, clientRoot, binding)
	if selected, ok := reply["tip"].(string); ok {
		tip = selected
	}
	if observation, ok := reply["test_options"].(map[string]any); ok && !quiet && observation["cache_reuse"] != nil {
		errf("cache reuse %s: %s", fabd.Str(observation["cache_reuse"]), fabd.Str(observation["cache_reason"]))
	}
	// client.py's ask_note line, even when quiet: an exact ask held past its kind's learned use (fabd/kinduse.py advise).
	askNote, _ := reply["ask_note"].(string)
	if askNote != "" {
		errf("WARNING: %s", askNote)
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
	if fabd.RunnerDialect() {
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
		}
		return 0
	}
	held := holdJob(binding, projectID, jobID, key, os.Stdout, cancelOnExit)
	job, err := fabd.FollowSeeing(binding, projectID, jobID, quiet, see)
	held.release()
	if err != nil {
		return lost(err)
	}
	logged := &fabd.LineEnd{W: os.Stdout}
	if err := fabd.PrintWholeLog(binding, projectID, jobID, logged, os.Stderr); err != nil {
		return lost(err)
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
	if len(artifacts) > 0 && fabd.Truthy(job["terminal"]) && !fetchArtifacts(binding, projectID, jobID, say) && code == 0 {
		return exitArtifact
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

// testResources ports the resource flags: float() then int() — truncation
// toward zero; NaN and Inf are the ValueError/OverflowError exit-1 path.
// expectFromEnv is fabd/client.py's expect_from_env: FAB_EXPECT_S, the wall
// the caller expects at core speed 1.0 in seconds, and FAB_REPLACE_X, the
// multiple of it past which fabd may move the running job once to a faster
// node. nil when FAB_EXPECT_S is unset, unreadable or not above 0; an
// unreadable or non-positive FAB_REPLACE_X declares the wall alone.
// FAB_EXPECT_SPEEDS, NODE=SPEED words split on commas and whitespace, is the
// core speed the caller measured its own work at on each node (speeds_milli,
// thousandths, the first 64 names in order); a malformed word is left out.
// Python's round() is round-half-even, so the same words give the same request.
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

// expectNode is the node name fabd/server.py EXPECT_NODE accepts; expectSpeed
// the plain decimal fabd/client.py expect_from_env reads.
var (
	expectNode  = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)
	expectSpeed = regexp.MustCompile(`^(?:\d+(?:\.\d*)?|\.\d+)$`)
)

// excludeHosts is fabd/client.py's FAB_EXCLUDE_HOSTS reading: split on
// commas and whitespace, empties dropped, deduplicated and sorted.
func excludeHosts(raw string) []string {
	seen := map[string]bool{}
	out := []string{}
	for _, name := range strings.FieldsFunc(raw, func(r rune) bool { return r == ',' || unicode.IsSpace(r) }) {
		if !seen[name] {
			seen[name] = true
			out = append(out, name)
		}
	}
	slices.Sort(out)
	return out
}

// coresRange reads --cores as (least, most): "N" is (0, "N"), "MIN:MAX" is
// (MIN, "MAX"); all, auto and "" pass through (fabd/client.py cores_range).
func coresRange(word string) (int, string, error) {
	low, high, ranged := strings.Cut(word, ":")
	if !ranged {
		return 0, word, nil
	}
	lo, lerr := strconv.Atoi(low)
	hi, herr := strconv.Atoi(high)
	if lerr != nil || herr != nil || lo < 1 || lo > hi {
		return 0, "", fmt.Errorf("fab: --cores MIN:MAX needs whole numbers with 1 <= MIN <= MAX (got %q)", word)
	}
	return lo, high, nil
}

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

// resizeFields is `fab job resize`'s --cores and --wall-min as job.resize's cores and wall_ms, one or both (fabd/client.py's
// resize branch): --wall-min is minutes, a decimal allowed as at submit, sent as whole milliseconds.
func resizeFields(argv []string) (map[string]any, error) {
	cores, hasCores, argv, err := take(argv, "--cores")
	if err != nil {
		return nil, err
	}
	wall, hasWall, _, err := take(argv, "--wall-min")
	if err != nil {
		return nil, err
	}
	if !hasCores && !hasWall {
		return nil, errors.New(resizeUsage)
	}
	fields := map[string]any{}
	if hasCores {
		n, perr := strconv.Atoi(strings.TrimSpace(cores))
		if perr != nil || n < 1 {
			return nil, errors.New(resizeUsage)
		}
		fields["cores"] = n
	}
	if hasWall {
		f, perr := strconv.ParseFloat(strings.TrimSpace(wall), 64)
		if perr != nil {
			return nil, errors.New("fab: --wall-min is not a number")
		}
		if math.IsNaN(f) || math.IsInf(f, 0) || f <= 0 {
			return nil, errors.New("fab: --wall-min is minutes above 0")
		}
		fields["wall_ms"] = int64(f * 60000)
	}
	return fields, nil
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
  fab job get JOB                  the job as JSON: state, node, resources and grant (the cores it holds now)
  fab job wait JOB                 follow it to the end; exits with its result
  fab job log JOB                  its log (fab log JOB -n N prints the last N lines)
  fab job log JOB --offset N [--bytes M]   the log file on its node from byte N, to N+M or its end
                                   (the stored log keeps only its last log.tail_bytes); --size prints its bytes
  fab job list [--limit N] [--running]   this project's jobs; --running only the live ones (queued through
                                   CANCEL_REQUESTED); any other word is refused
  fab job cancel JOB [--generation G]   stop it; gate jobs require their accepted generation
  fab job resize JOB --cores N     move a RUNNING job's cores, between 1 and the cores it asked; a shrink lowers
                                   its CPU share (CPUWeight), a hard cap only where the node sets a CPUQuota; asked
                                   before the job has a node, it is recorded and applies at start
  fab job resize JOB --wall-min M  raise a job's wall to M minutes from its start, never lower nor under the
                                   time it has run, at most job.wall_extend_max_min; --cores may go with it
  fab job reconcile JOB --decision not-started|failed   settle a launch fabd could not observe
  fab job artifacts JOB            fetch its result files
  fab job top JOB [--json]         what a RUNNING job's processes are doing on its node, no ssh: cpu.max,
                                   CPUWeight, cpu.stat, cpu/io/memory pressure, the busiest processes over one
                                   sample (job.top_sample_s) and the busiest one's threads
fab status lists job ids.`

func cmdJob(argv []string) int { return cmdJobWaiting(argv, false) }

// cmdJobWaiting is client.py's cmd_job(argv, wait_cancel): waitCancel (`fab kill` under the runner dialect) holds a cancel's
// zero to the job's end (withdrawalStands).
func cmdJobWaiting(argv []string, waitCancel bool) int {
	if len(argv) == 0 {
		return die("usage: fab job get|wait|log|list|cancel|resize|reconcile|artifacts|top JOB [--project P]; fab job --help says what each does")
	}
	verb := argv[0]
	argv = argv[1:]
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
	job := ""
	if len(argv) > 0 && !strings.HasPrefix(argv[0], "-") {
		job = argv[0]
		argv = argv[1:]
	}

	// list answers before the name-a-job check, and --limit is taken
	// inside the try — its errors exit 1 like the Python's ValueError.
	if verb == "list" {
		limit, _, rest, err := take(argv, "--limit")
		if err != nil {
			return die(err.Error())
		}
		argv = rest
		live, rest := flag(argv, "--running")
		argv = rest
		// 11-21: `--running` was dropped unread, so cancelled and finished jobs read as the running list.
		if job != "" || len(argv) > 0 {
			words := argv
			if job != "" {
				words = append([]string{job}, argv...)
			}
			return die("fab job list: unknown " + strings.Join(words, " ") + "; it takes --limit N and --running")
		}
		var limitVal any
		if limit != "" {
			n, perr := strconv.Atoi(strings.TrimSpace(limit))
			if perr != nil {
				return die("fab: --limit is not a number")
			}
			limitVal = n
		}
		fields := map[string]any{"project": project, "limit": limitVal}
		if live {
			fields["live"] = true
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.list", Fields: fields}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		jobs, ok := need(reply, "jobs")
		if !ok {
			return die("fab: job.list reply carried no jobs")
		}
		dumpIndent1(jobs)
		return 0
	}
	if job == "" {
		return die("fab job " + verb + ": name a job")
	}
	switch verb {
	case "get":
		compact, _ := flag(argv, "--push-qualification-only")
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
		// A job that ran off its pin, or was moved off a node it overran, says so on stderr ahead of the record,
		// never only inside it (client.py's job get).
		if jobDoc, _ := doc.(map[string]any); jobDoc != nil {
			for _, note := range []string{"placement_note", "overrun_note"} {
				if fabd.Str(jobDoc[note]) != "" {
					errf("job %s: %s", job, fabd.Str(jobDoc[note]))
				}
			}
		}
		dumpIndent1(doc)
		return 0
	case "wait":
		final, err := fabd.Follow(binding, project, job, false)
		if err != nil {
			return classifyJobErr(err)
		}
		dumpIndent1(final)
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
		size, _ := flag(rest, "--size")
		if hasOffset || hasCount || size {
			return printNodeLog(binding, project, job, offset, count, hasCount, size, os.Stdout)
		}
		if err := fabd.PrintLog(binding, project, job, os.Stdout); err != nil {
			return classifyJobErr(err)
		}
		return 0
	case "cancel":
		generation, hasGeneration, rest, err := take(argv, "--generation")
		if err != nil {
			return die(err.Error())
		}
		if len(rest) != 0 {
			return die("fab job cancel: unknown argument(s): " + strings.Join(rest, " "))
		}
		fields := map[string]any{"project": project, "job": job, "key": key}
		if hasGeneration {
			fields["generation"] = generation
		}
		errf("key %s", key)
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.cancel", Fields: fields}, key)
		var nothing *fabd.Unchanged
		switch {
		case waitCancel && errors.As(err, &nothing):
			fmt.Println(nothing.Line) // an ended job's cancel is the one no-op line (unchanged.py); its end is still read
		case err != nil:
			return classifyJobErr(err)
		default:
			state, ok := need(reply, "state")
			if !ok {
				return die("fab: job.cancel reply carried no state")
			}
			fmt.Println(fabd.PyStr(state))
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
		fields, err := resizeFields(argv)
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
		if !fetchArtifacts(binding, project, job, func(m string) { errf("%s", m) }) {
			return exitArtifact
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
		// None): an empty --decision falls through to the positional.
		decision, _, rest, err := take(argv, "--decision")
		if err != nil {
			return die(err.Error())
		}
		argv = rest
		if decision == "" && len(argv) > 0 {
			decision = argv[0]
			argv = argv[1:]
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
	if len(argv) > 0 {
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
	filePath, _, argv, err := take(argv, "--file")
	if err != nil {
		return die(err.Error())
	}
	key, _, argv, err := take(argv, "--key")
	if err != nil {
		return die(err.Error())
	}
	_ = argv // cmd_config ignores leftovers, as client.py does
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
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "config.get", Fields: map[string]any{
			"project": project,
		}}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		dumpIndent1(reply) // the flat reply, {"ok":true,...} and all
		return 0
	case "set":
		data, err := os.ReadFile(filePath)
		if err != nil {
			return die(err.Error())
		}
		doc, err := decodeDoc(string(data))
		if err != nil {
			return die("fab: --file is not JSON")
		}
		errf("key %s", key)
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "config.set", Fields: map[string]any{
			"project": project, "doc": doc, "key": key,
		}}, key)
		if err != nil {
			return classifyJobErr(err)
		}
		replayed, ok := need(reply, "replayed")
		if !ok {
			return die("fab: config.set reply carried no replayed")
		}
		// {"revision": reply.get("revision"), "replayed": reply["replayed"]}
		// — .get allows null, the direct index does not.
		fmt.Println(pyJSON(pyOrdered{
			{"revision", reply["revision"]}, {"replayed", replayed},
		}, 0))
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
	var data struct {
		RC  int      `json:"rc"`
		Out []string `json:"out"`
		Err []string `json:"err"`
	}
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		return die("fab: settings answer: " + err.Error())
	}
	for _, line := range data.Out {
		fmt.Println(line)
	}
	for _, line := range data.Err {
		fmt.Fprintln(os.Stderr, line)
	}
	if data.RC < 0 || data.RC > 255 {
		data.RC = 2
	}
	return data.RC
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
