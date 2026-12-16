// Command fabclient is gen5's pure-Go fabd CLI (task/13604), built directly on the exact
// gen3 fabd wire protocol shapes in go/fabclient (zero Python, zero gen3 bin/fabc).
package main

import (
	"cmp"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"math"
	"os"
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/akapug/fleet-gen5/go/fabclient"
	_ "github.com/akapug/fleet-gen5/go/internal/procs" // size this short-lived process before main
)

const (
	topUsage    = "usage: fab <test|run|build|job|nodes|capacity|whoami|tail|logs|status|book|maint|kill|gc|artifacts|agreement|mirror> [args...]"
	nodesUsage  = "usage: fab nodes [--json] [--client-root DIR]"
	whoamiUsage = "usage: fab whoami [--json] [--client-root DIR]"
	testUsage   = "usage: fab test|run|build [OPTIONS] -- CMD [ARGS...]\n" +
		"  --repo DIR, --ref REF, --tree SHA, --project P, --fabd-repo R, --kind KIND\n" +
		"  --patch FILE|- (run REF, else HEAD, with a -p1 diff applied, as one commit made here)\n" +
		"  --cores N[:M], --cores-max N, --memory-gb N, --scratch-gb N, --wall-min N\n" +
		"  --host H, --role R, --strict WHY, --executor E, --fallback, --require K=V, --quiet-node\n" +
		"  --hub-port PORT, --serves K=V, --input PATH, --artifact GLOB, --priority P, --p0, --research, --key K\n" +
		"  --suite NAME, --exact WHY, --slots N, --independent-of-key\n" +
		"  --isolated-home, --open-home, --isolated-network N, --isolated-toolchain T\n" +
		"  --snapshot, --no-snapshot, --detach, --json, --quiet, --cancel-on-exit, --client-root DIR\n" +
		"  --again JOB, --job-id ID, --steps FILE [--only NAME]..., --state NAME\n" +
		"  --control main, --cache-results, --rerun-since REF"
	jobUsage = "usage: fab job <get|list|log|cancel|wait|tail|top|artifacts|resize> [OPTIONS] [JOB_ID]"
	// resizeUsage is gen3 cmd/fabc's: a running job's cores move between 1 and its ask, its wall is raised only.
	resizeUsage = "usage: fab job resize JOB [--cores N] [--wall-min M]  (cores between 1 and the cores the job asked; " +
		"the wall in minutes from its start, raised only)"
	tailUsage = "usage: fab tail|logs [-n LINES] [-f|--follow] [--project P] [--client-root DIR] JOB_ID"
)

func main() {
	os.Exit(runRouted(os.Args[1:]))
}

func run(args []string) int {
	if len(args) == 0 {
		fmt.Fprintln(os.Stderr, topUsage)
		return 1
	}
	switch args[0] {
	case "-h", "--help":
		fmt.Println(topUsage)
		return 0
	case "help":
		if len(args) == 1 || isHelpWord(args[1]) {
			fmt.Println(topUsage)
			return 0
		}
		return run(normalizeRoutedLine([]string{args[1], "--help"}))
	case "nodes":
		return cmdNodes(args[1:])
	case "capacity":
		return cmdCapacity(args[1:])
	case "whoami":
		return cmdWhoami(args[1:])
	case "test":
		return cmdTest(args[1:])
	case "build", "run":
		return run(normalizeRoutedLine(args))
	case "job":
		return cmdJob(args[1:])
	case "tail":
		return cmdTail(args[1:])
	case "logs", "log":
		return cmdLogs(args[1:])
	case "status":
		return cmdStatus(args[1:])
	case "book":
		return cmdBook(args[1:])
	case "maint":
		return cmdMaint(args[1:])
	case "kill":
		return cmdKill(args[1:])
	case "gc":
		return cmdGC(args[1:])
	case "artifacts":
		return cmdArtifacts(args[1:])
	case "agreement":
		return cmdAgreement(args[1:])
	case "mirror":
		return cmdMirror(args[1:])
	default:
		fmt.Fprintf(os.Stderr, "fabclient: unknown command %q\n", args[0])
		return 1
	}
}

func exitForErr(err error) int {
	if code, ok := fabclient.SaidUnchanged(err); ok {
		return code
	}
	var refused *fabclient.Refused
	if errors.As(err, &refused) {
		fmt.Fprintf(os.Stderr, "fab: REFUSED %s\n", refused.Error())
		return fabclient.ExitRefused
	}
	var un *fabclient.Unreachable
	if errors.As(err, &un) {
		fmt.Fprintf(os.Stderr, "fab: %s\n", un.Error())
		return fabclient.UnknownExit()
	}
	fmt.Fprintf(os.Stderr, "fab: %v\n", err)
	return 1
}

// classifyTestErr matches gen3 cmd/fabc's cmdTest error lines: Unreachable prints the
// "no answer from fabd ... outcome UNKNOWN, retry with --key <key>" hint (94), and
// Refused prints "fab: REFUSED <CODE>: <detail> (key <key>)" (2) so staging/follow.go
// detects refusals and distinguishes them from dropped submits.
func classifyTestErr(err error, key string) int {
	if code, ok := fabclient.SaidUnchanged(err); ok {
		return code
	}
	var un *fabclient.Unreachable
	if errors.As(err, &un) {
		fmt.Fprintf(os.Stderr, "fab: no answer from fabd: %s; outcome UNKNOWN, retry with --key %s\n", un.Error(), key)
		return fabclient.UnknownExit()
	}
	var refused *fabclient.Refused
	if errors.As(err, &refused) {
		fmt.Fprintf(os.Stderr, "fab: REFUSED %s (key %s)\n", refused.Error(), key)
		return fabclient.ExitRefused
	}
	fmt.Fprintf(os.Stderr, "fab: %v\n", err)
	return 1
}

func cmdNodes(args []string) int {
	clientRoot := ""
	asJSON := false
	for i := 0; i < len(args); i++ {
		a := args[i]
		flagName, eqVal, hasEq := a, "", false
		if strings.HasPrefix(a, "--") {
			flagName, eqVal, hasEq = strings.Cut(a, "=")
		}
		switch flagName {
		case "-h", "--help":
			if hasEq {
				fmt.Fprintf(os.Stderr, "fab: unknown argument %q\n", a)
				return 1
			}
			fmt.Println(nodesUsage)
			return 0
		case "--json":
			if hasEq {
				fmt.Fprintf(os.Stderr, "fab: unknown argument %q\n", a)
				return 1
			}
			asJSON = true
		case "--client-root":
			if hasEq {
				clientRoot = eqVal
			} else {
				if i+1 >= len(args) {
					fmt.Fprintln(os.Stderr, "fab: --client-root needs a value")
					return 1
				}
				i++
				clientRoot = args[i]
			}
		default:
			fmt.Fprintf(os.Stderr, "fab: unknown argument %q\n", a)
			return 1
		}
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	nodes, err := fabclient.NodeList(b)
	if err != nil {
		return exitForErr(err)
	}
	if asJSON {
		out, err := json.Marshal(nodes)
		if err != nil {
			fmt.Fprintf(os.Stderr, "fab: %v\n", err)
			return 1
		}
		fmt.Println(string(out))
		return 0
	}
	fmt.Print(renderNodes(nodes))
	return 0
}

func cmdWhoami(args []string) int {
	clientRoot := ""
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-h", "--help":
			fmt.Println(whoamiUsage)
			return 0
		case "--json":
		case "--client-root":
			if i+1 >= len(args) {
				fmt.Fprintln(os.Stderr, "fab: --client-root needs a value")
				return 1
			}
			i++
			clientRoot = args[i]
		default:
			fmt.Fprintf(os.Stderr, "fab: unknown argument %q\n", args[i])
			return 1
		}
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	reply, err := fabclient.Whoami(b)
	if err != nil {
		return exitForErr(err)
	}
	out, err := json.Marshal(reply)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab: %v\n", err)
		return 1
	}
	fmt.Println(string(out))
	return 0
}

func cmdTest(args []string) int {
	return cmdTestRouted(args, nil)
}

func cmdTestRouted(args []string, onboard func() string) int {
	// --patch beside --control or --push-qualification-json refuses before any other word is read, as gen3's cmd_test did
	// (client.py: "the job would not run the patched tree"), whichever parser owns those two flags.
	if name := fabclient.PatchConflict(args); name != "" {
		fmt.Fprintf(os.Stderr, "fab: --patch conflicts with %s: the job would not run the patched tree; drop one\n", name)
		return 1
	}
	var (
		clientRoot     string
		repoDir        string
		ref            string
		treePin        string
		project        string
		repoID         string
		kind           string
		cores          string
		coresMax       string
		memory         string
		scratch        string
		wall           string
		inputPath      string
		followOutside  bool
		artifacts      []string
		hubPortsRaw    []string
		requires       []string
		servesRaw      []string
		host           string
		role           string
		strict         string
		executor       string
		fallback       bool
		network        string
		toolchain      string
		openHome       bool
		isolatedHome   bool
		snapshot       bool
		noSnapshot     bool
		detach         bool
		asJSON         bool
		quiet          bool
		quietNode      bool
		cancelOnExit   bool
		noSupersede    bool
		suite          string
		coresExact     string
		exactNamed     bool
		priorityNamed  bool
		p0             bool
		research       bool
		focus          bool
		supersedeNamed string
		key            string
		priority       string
		minSpeed       string
		speedNamed     bool
		compilerUse    string
		patchSource    string
		patchNamed     bool
		fabSource      bool
		fabSourceParts = map[string]string{}
		command        []string
		cargoWords     []string
		lane           laneC    // --again, --steps, --only, --job-id, --control, --cache-results, --rerun-since, --state
		optionWords    []string // each option word before `--`, in order: gen3's conflict checks read them (replay.go)
	)
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--" {
			command = args[i+1:]
			break
		}
		flagName, eqVal, hasEq := a, "", false
		if strings.HasPrefix(a, "--") {
			flagName, eqVal, hasEq = strings.Cut(a, "=")
			optionWords = append(optionWords, flagName)
		}
		needVal := func(flag string) (string, bool) {
			if hasEq {
				return eqVal, true
			}
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "--") {
				fmt.Fprintf(os.Stderr, "fab: %s needs a value\n", flag)
				return "", false
			}
			i++
			return args[i], true
		}
		needBool := func() bool {
			if hasEq {
				fmt.Fprintf(os.Stderr, "fab: unknown flag %q\n", a)
				return false
			}
			return true
		}
		if taken, ok := lane.take(flagName, needVal, needBool); taken {
			if !ok {
				return 1
			}
			continue
		}
		switch flagName {
		case "-h", "--help":
			if !needBool() {
				return 1
			}
			fmt.Println(testUsage)
			return 0
		case "--client-root":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			clientRoot = v
		case "--repo":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			repoDir = v
		case "--ref":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			ref = v
		case "--tree":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			treePin = v
		case "--project":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			project = v
		case "--repo-id", "--fabd-repo":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			repoID = v
		case "--kind":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			kind = v
		case "--suite":
			// The project's ci.suites entry the job runs (gen3 client.py:1812): its kind when none is named, and its argv
			// when no command follows (fabd fills both).
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			suite = v
		case "--cores":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			cores = v
		case "--cores-max", "--cores-exact":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			coresMax = v
		case "--exact":
			// --exact WHY places the job all or nothing on its --cores N, the reason recorded (gen3 client.py:1839).
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			coresExact, exactNamed = v, true
		case "--slots":
			// No slots on fabd: --cores is the job's weight (gen3 client.py:1881). Accepted so a command line moves over.
			if _, ok := needVal(flagName); !ok {
				return 1
			}
		case "--memory-gb":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			memory = v
		case "--scratch-gb":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			scratch = v
		case "--wall-min":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			wall = v
		case "--input":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			inputPath = v
		case "--input-follow-outside":
			if !needBool() {
				return 1
			}
			followOutside = true
		case "--artifact":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			artifacts = append(artifacts, v)
		case "--hub-port":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			hubPortsRaw = append(hubPortsRaw, v)
		case "--require":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			if v == "" {
				fmt.Fprintln(os.Stderr, "fab: --require needs KIND=VALUE")
				return 1
			}
			requires = append(requires, v)
		case "--serves":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			servesRaw = append(servesRaw, v)
		case "--host":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			host = v
		case "--role":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			role = v
		case "--strict":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			strict = v
		case "--executor":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			executor = v
		case "--fallback":
			if !needBool() {
				return 1
			}
			fallback = true
		case "--isolated-network":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			network = v
		case "--isolated-toolchain":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			toolchain = v
		case "--isolated-home":
			if !needBool() {
				return 1
			}
			isolatedHome = true
		case "--open-home":
			if !needBool() {
				return 1
			}
			openHome = true
		case "--snapshot":
			if !needBool() {
				return 1
			}
			snapshot = true
		case "--no-snapshot":
			if !needBool() {
				return 1
			}
			noSnapshot = true
		case "--detach":
			if !needBool() {
				return 1
			}
			detach = true
		case "--json":
			if !needBool() {
				return 1
			}
			asJSON = true
		case "--quiet":
			if !needBool() {
				return 1
			}
			quiet = true
		case "--quiet-node":
			if !needBool() {
				return 1
			}
			quietNode = true
		case "--cancel-on-exit":
			if !needBool() {
				return 1
			}
			cancelOnExit = true
		case "--no-supersede":
			if !needBool() {
				return 1
			}
			noSupersede = true
		case "--independent-of-key":
			// No key is shared unless asked for (gen3 client.py:1880): a legacy no-op.
			if !needBool() {
				return 1
			}
		case "--supersede-key":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			supersedeNamed = v
		case "--key":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			key = v
		case "--priority":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			priority, priorityNamed = v, true
		case "--p0":
			if !needBool() {
				return 1
			}
			p0 = true
		case "--research":
			if !needBool() {
				return 1
			}
			research = true
		case "--focus":
			if !needBool() {
				return 1
			}
			focus = true
		case "--plan":
			fmt.Fprintln(os.Stderr, "fab: --plan needs a no-write preview, which this fab does not serve. Nothing was submitted")
			return 1
		case "--volume":
			fmt.Fprintln(os.Stderr, "fab: --volume cannot guarantee a node data mount on this fab. Nothing was submitted")
			return 1
		case "--min-core-speed":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			minSpeed, speedNamed = v, true
		case "--compiler-use":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			compilerUse = v
		case "--patch":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			patchSource, patchNamed = v, true
		case "--fab-source":
			if !needBool() {
				return 1
			}
			fabSource = true
		case "--fab-source-repo", "--fab-source-commit", "--fab-source-tree":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			fabSourceParts[flagName] = v
		default:
			// fab build with no -- is cargo build plus the words left over, which are cargo's own flags (gen3
			// fabd/client.py cmd_test default_kind CARGO_BUILD).
			if kind == "CARGO_BUILD" && (strings.HasPrefix(a, "-") || len(cargoWords) > 0) {
				cargoWords = append(cargoWords, a)
				continue
			}
			if strings.HasPrefix(a, "-") {
				fmt.Fprintf(os.Stderr, "fab: unknown flag %q\n", a)
				return 1
			}
			command = args[i:]
			i = len(args)
		}
	}
	// The --kind the caller named: CARGO_BUILD is the build verb's own (route.go injectDefaultKind), never the caller's.
	kindNamed := kind
	coresAsked := cores != "" || coresMax != ""
	if kindNamed == "CARGO_BUILD" {
		kindNamed = ""
	}
	if msg := lane.argRefusal(optionWords, command, kindNamed); msg != "" {
		fmt.Fprintln(os.Stderr, msg)
		return 1
	}
	// CARGO_BUILD is the build verb's word, never a job kind: the job is a BUILD (gen3 client.py:1969-1973), so fabd
	// books and places it as one (a gen3 fabd refuses any other word: INVALID, kind must be one of TEST, BUILD, LAND).
	// `fab build --again JOB` reruns JOB's own command (client.py: no cargo build is made up for a rerun).
	if kind == "CARGO_BUILD" {
		if len(command) == 0 && !lane.againNamed && !lane.stepsNamed {
			command = append([]string{"cargo", "build"}, cargoWords...)
		} else if len(cargoWords) > 0 {
			fmt.Fprintf(os.Stderr, "fab: unknown flag %q\n", cargoWords[0])
			return 1
		}
		kind = "BUILD"
	}
	if followOutside && inputPath == "" {
		fmt.Fprintln(os.Stderr, "fab: --input-follow-outside is about an --input; name one")
		return 1
	}
	// --fab-source[-repo|-commit|-tree] (gen3 computeoptions.take; the same check as fleetd-fab compute_options.rs:413-422,
	// which Go cannot link): a partial triple refuses as gen3 did. Any source then refuses before a fabd call, since gen5
	// fabd lays out no independent source (gen3 fabd/nodejob.py source_room) and would run the job without it.
	if len(fabSourceParts) > 0 && (fabSourceParts["--fab-source-repo"] == "" ||
		fabSourceParts["--fab-source-commit"] == "" || fabSourceParts["--fab-source-tree"] == "") {
		fmt.Fprintln(os.Stderr, "fab: explicit --fab-source needs --fab-source-repo, --fab-source-commit and --fab-source-tree together")
		return 1
	}
	if fabSource || len(fabSourceParts) > 0 {
		fmt.Fprintln(os.Stderr, "fab: --fab-source: gen5 fabd lays out no independent source (gen3 fabd/nodejob.py source_room is"+
			" not ported), so the job would run without it; nothing was sent")
		return 1
	}
	// --p0 and --research name a priority class (gen3 client.py:1863-1865); fabd maps research to its research class.
	named := 0
	for _, chosen := range []bool{priorityNamed, p0, research} {
		if chosen {
			named++
		}
	}
	if named > 1 {
		fmt.Fprintln(os.Stderr, "fab: --p0, --research and --priority are one option; name only one")
		return 1
	}
	if p0 {
		priority = "p0"
	} else if research {
		priority = "research"
	}
	// gen3 sent focus beside --plan's no-write preview (fabd/testoptions.py:178), and fabd's focused selection is not
	// ported: refuse here, never run the whole suite under a focused ask.
	if focus {
		fmt.Fprintln(os.Stderr, "fab: --focus previews a native module selection beside --plan, and this fab serves neither the preview nor the selection; name the modules after -- instead. Nothing was submitted")
		return 1
	}
	cancelOnExit = cancelOnExit || os.Getenv("FAB_CANCEL_ON_EXIT") == "1"
	if compilerUse != "" && compilerUse != "none" && compilerUse != "rust" {
		fmt.Fprintln(os.Stderr, "fab: --compiler-use needs none or rust")
		return 1
	}
	if !speedNamed {
		minSpeed, speedNamed = os.LookupEnv("FAB_MIN_CORE_SPEED")
	}
	var speedMilli int64
	if speedNamed {
		milli, err := fabclient.MinCoreSpeedMilli(minSpeed)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
		speedMilli = milli
	}
	leastCores, cores, err := fabclient.CoresRange(cores)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	var threadsMax int
	if coresMax != "" {
		ceilLeast, ceilHigh, err := fabclient.CoresRange(coresMax)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
		if leastCores == 0 {
			leastCores = ceilLeast
		}
		if cores == "" {
			cores = ceilHigh
		}
		if ceilHigh != "" && ceilHigh != "all" && ceilHigh != "auto" {
			n, err := strconv.Atoi(strings.TrimSpace(ceilHigh))
			if err != nil || n <= 0 {
				fmt.Fprintf(os.Stderr, "fab: --cores-max is not a positive whole number (%q)\n", coresMax)
				return 1
			}
			threadsMax = n
		}
	}
	if cores == "all" || cores == "auto" {
		cores = ""
	}
	if exactNamed && (cores == "" || leastCores > 0) {
		fmt.Fprintln(os.Stderr, "fab: --exact WHY needs --cores N (one number, no MIN:MAX): it is the reason the job must start on exactly N cores")
		return 1
	}
	hubPorts, err := parseHubPorts(hubPortsRaw)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	if len(hubPorts) > 0 && detach {
		fmt.Fprintln(os.Stderr, "fab: --hub-port cannot be used with --detach: forwarding lives only while the client stays attached")
		return 1
	}
	if len(command) == 0 && suite == "" && !lane.againNamed && !lane.stepsNamed {
		fmt.Fprintln(os.Stderr, "fab: test requires a command after -- (or --suite NAME)")
		return 1
	}
	if toolchain != "" && openHome {
		fmt.Fprintln(os.Stderr, "fab: --isolated-toolchain conflicts with --open-home")
		return 1
	}
	if repoDir == "" {
		repoDir = "."
	}
	if code := fabclient.CheckSubmitDisk(clientRoot); code != 0 {
		return code
	}
	var patch []byte
	if patchNamed {
		if patch, err = fabclient.ReadPatch(patchSource, os.Stdin); err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
	}
	serves, err := servesWords(servesRaw, repoDir)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	if onboard != nil {
		if refused := onboard(); refused != "" {
			fmt.Fprintf(os.Stderr, "fab: REFUSED: %s\n", refused)
			return fabclient.ExitRefused
		}
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	if project == "" {
		project = b.Project
	}
	if repoID == "" {
		repoID = b.Repo
	}
	// gen3 client.py: the carrier's policy and each port's caller listener are proven before anything is sent.
	var carrier *fabclient.Carrier
	if len(hubPorts) > 0 {
		policy, err := fabclient.ReadHubPortPolicy(project)
		if err == nil {
			carrier, err = fabclient.NewCarrier(hubPorts, policy)
		}
		if err != nil {
			fmt.Fprintf(os.Stderr, "fab: %v\n", err)
			return 1
		}
		defer carrier.Close()
	}
	var again *rerun
	if lane.againNamed {
		if kindNamed == "LAND" {
			fmt.Fprintln(os.Stderr, "fab: --again reruns tests, builds and runs; --kind LAND would land again")
			return 1
		}
		if again, err = againSource(b, project, lane.again, repoDir); err != nil {
			var said refusal
			if errors.As(err, &said) {
				fmt.Fprintln(os.Stderr, said)
				return 1
			}
			return exitForErr(err)
		}
		if len(command) == 0 && len(again.argv) == 0 {
			fmt.Fprintf(os.Stderr, "fab: --again %s: the job's record names no command; name a replacement after --. Nothing was submitted\n", lane.again)
			return 1
		}
		if slices.Contains(excludeHosts(os.Getenv("FAB_EXCLUDE_HOSTS")), again.node) {
			fmt.Fprintf(os.Stderr, "fab: --again %s: FAB_EXCLUDE_HOSTS names %s, the node it ran on; unset it for this rerun\n",
				lane.again, again.node)
			return 1
		}
		// Exactly `--ref TIP --tree TREE --host NODE --strict WHY`, with the source's kind, suite, placement asks and asked
		// cores and recorded memory/scratch/wall limits; an explicit option here stands over its own field.
		ref, treePin, host, strict = again.tip, again.tree, again.node, "rerun where "+lane.again+" ran"
		if kindNamed == "" && again.kind != "" {
			kind = again.kind
		}
		suite = cmp.Or(suite, again.suite)
		role, executor = cmp.Or(role, again.role), cmp.Or(executor, again.executor)
		if len(requires) == 0 {
			requires = again.requires
		}
		if !quiet {
			same := "same"
			if len(command) > 0 {
				same = "replaced"
			}
			fmt.Fprintf(os.Stderr, "fab: again: %s on %s, tip %s tree %s, command %s\n", lane.again, host, ref[:min(12, len(ref))],
				treePin[:min(12, len(treePin))], same)
		}
		if len(command) == 0 {
			command = again.argv
		}
	}
	if key == "" {
		key = lane.jobID // client.py: the runner's name for a run is the key that makes a rerun the same run
	}
	minted := key == ""
	if minted {
		key = fabclient.NewKey()
	}
	say := func(msg string) {
		if !quiet {
			fmt.Fprintf(os.Stderr, "fab: %s\n", msg)
		}
	}
	if lane.observes() {
		dirty, err := fabclient.Git(repoDir, "status", "--porcelain", "--untracked-files=normal")
		if err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		if dirty != "" {
			fmt.Fprintln(os.Stderr, "fab: native observations/push qualification require a clean committed checkout (or --control main)")
			return 1
		}
	}
	var tip, tree string
	if patchNamed {
		base := ref
		if base == "" {
			base = "HEAD"
		}
		var from string
		if tip, tree, from, err = fabclient.Patched(repoDir, base, patch); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		label := patchSource
		if patchSource == "-" {
			label = "standard input"
		}
		say(fmt.Sprintf("patch: %s (tree %s) is %s plus %s", tip, tree, from, label))
		if tip, err = fabclient.ShallowSafe(repoDir, tip, tree, fabclient.Held(b, project, repoID)); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
	} else if ref != "" {
		if tip, err = fabclient.Git(repoDir, "rev-parse", "--verify", "--end-of-options", ref+"^{commit}"); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		if tree, err = fabclient.Git(repoDir, "rev-parse", "--verify", tip+"^{tree}"); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		if tip, err = fabclient.ShallowSafe(repoDir, tip, tree, fabclient.Held(b, project, repoID)); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
	} else if noSnapshot && !snapshot {
		if tip, err = fabclient.Git(repoDir, "rev-parse", "--verify", "HEAD^{commit}"); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		if tree, err = fabclient.Git(repoDir, "rev-parse", "--verify", tip+"^{tree}"); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		if tip, err = fabclient.ShallowSafe(repoDir, tip, tree, fabclient.Held(b, project, repoID)); err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
	} else {
		tip, tree, err = fabclient.SnapshotSafe(repoDir, fabclient.Held(b, project, repoID))
		if err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
	}
	if treePin != "" && treePin != tree {
		fmt.Fprintf(os.Stderr, "fab: this snapshot's tree is %s, and --tree names %s\n", tree, treePin)
		return 1
	}
	if !quiet {
		note := ""
		if minted {
			note = " (minted; a rerun without --key is a new job)"
		}
		fmt.Fprintf(os.Stderr, "fab: key %s%s\n", key, note)
	}
	if shippedTree, err := fabclient.ShipSource(b, repoDir, project, repoID, tip, say); err != nil {
		return classifyTestErr(err, key)
	} else if shippedTree != "" {
		tree = shippedTree
	}
	if treePin != "" && treePin != tree {
		fmt.Fprintf(os.Stderr, "fab: this snapshot's tree is %s, and --tree names %s\n", tree, treePin)
		return 1
	}

	if lane.stepsNamed {
		path, err := stepsPath(repoDir, lane.stepsFile)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
		command, kind = stepsCommand(path, lane.only), "TEST"
	}
	fields := map[string]any{
		"project": project,
		"repo":    repoID,
		"key":     key,
		"tip":     tip,
		"tree":    tree,
	}
	// kind = --kind or (TEST if a command follows): a bare --suite takes its suite's kind and argv from fabd.
	if len(command) > 0 {
		fields["argv"] = command
		if kind == "" {
			kind = "TEST"
		}
	}
	if kind != "" {
		fields["kind"] = kind
	}
	if suite != "" {
		fields["suite"] = suite
	}
	if exactNamed {
		fields["cores_exact"] = coresExact
	}
	if toolchain != "" {
		fields["isolated_toolchain"] = toolchain
		fields["isolated_home"] = true
	} else if openHome {
		fields["isolated_home"] = false
	} else if isolatedHome {
		fields["isolated_home"] = true
	}
	if network != "" {
		fields["isolated_network"] = network
	}
	resources, err := fabclient.TestResources(cores, memory, scratch, wall)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	if leastCores > 0 {
		if resources == nil {
			resources = map[string]any{}
		}
		resources["cpu_min_millicores"] = int64(leastCores) * 1000
	}
	if again != nil && len(again.resources) > 0 {
		// The rerun's recorded limits in wire units; an explicit option replaces only its own field (client.py).
		merged := maps.Clone(again.resources)
		if coresAsked {
			delete(merged, "cpu_millicores")
			delete(merged, "cpu_min_millicores") // an explicit --cores names its own least, or none
		}
		maps.Copy(merged, resources)
		resources = merged
	}
	if resources != nil {
		fields["resources"] = resources
	}
	if threadsMax > 0 {
		fields["threads_max"] = threadsMax
	}
	if len(hubPorts) > 0 {
		fields["hub_ports"] = hubPorts
	}
	if serves != nil {
		fields["serves"] = serves
	}
	if priority != "" {
		fields["priority"] = priority
	}
	if lane.control != "" {
		fields["control"] = lane.control
	}
	if lane.cacheResults {
		fields["cache_results"] = true
	}
	if lane.rerunNamed {
		since, err := fabclient.Git(repoDir, "rev-parse", "--verify", "--end-of-options", lane.rerunSince+"^{commit}")
		if err != nil {
			fmt.Fprintf(os.Stderr, "%v\n", err)
			return 1
		}
		if _, err := fabclient.ShipSource(b, repoDir, project, repoID, since, say); err != nil {
			return exitForErr(err)
		}
		fields["rerun_since"] = since
	}
	if lane.state != "" {
		fields["state"] = lane.state
	}
	if compilerUse != "" {
		fields["compiler_use"] = compilerUse
	}
	if !cancelOnExit && fabclient.KeepOnLoss(b) {
		fields["keep_on_loss"] = true
		if !detach {
			fields["attached"] = true
		}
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
	if quietNode {
		placement["quiet"] = true
	}
	if speedNamed {
		placement["min_core_speed_milli"] = speedMilli
	}
	if excluded := excludeHosts(os.Getenv("FAB_EXCLUDE_HOSTS")); len(excluded) > 0 {
		placement["exclude_hosts"] = excluded
	}
	if len(placement) > 0 {
		fields["placement"] = placement
	}
	var inputDigest string
	if inputPath != "" {
		digest, err := fabclient.ShipInputFollowing(b, project, repoID, inputPath, followOutside, say)
		if err != nil {
			return classifyTestErr(err, key)
		}
		inputDigest = digest
		fields["input"] = digest
	}
	if !noSupersede && kind != "LAND" {
		// A rerun is a probe beside the branch's runs, never their replacement: it supersedes only by a named key.
		mark := supersedeNamed
		if mark == "" && again == nil {
			servesLane, _ := serves["lane"].(string)
			patchDigest := ""
			if patchNamed {
				patchDigest = fmt.Sprintf("%x", sha256.Sum256(patch))
			}
			mark = fabclient.SupersedeKey(repoDir, command, ref, servesLane, patchDigest, inputDigest)
		}
		if mark != "" {
			fields["supersede_key"] = mark
		}
	}
	if len(artifacts) > 0 {
		fields["artifacts"] = artifacts
	}

	if carrier != nil {
		// The preview picks the node, the carrier forwards to that one node, so the submit's pin is hard.
		chosen, err := fabclient.HubPortPreview(b, fields, key, fabclient.NumInt(resources["wall_ms"]), quiet)
		if err != nil {
			return classifyTestErr(err, key)
		}
		pinned, _ := fields["placement"].(map[string]any)
		if pinned == nil {
			pinned = map[string]any{}
		}
		pinned["host"], pinned["strict"] = chosen, "hub-port carrier forwards to this node"
		fields["placement"] = pinned
		if err := carrier.Start(chosen); err != nil {
			fmt.Fprintf(os.Stderr, "fab: %v\n", err)
			return 1
		}
		if !carrier.Alive() {
			fmt.Fprintln(os.Stderr, "fab: hub-port carrier ended before submission; nothing was submitted")
			return 1
		}
	}
	reply, err := fabclient.SubmitRetrying(b, fields, key)
	if err != nil {
		return classifyTestErr(err, key)
	}
	jobID := fabclient.Str(reply["job"])
	if jobID == "" {
		fmt.Fprintln(os.Stderr, "fab: job.submit reply carried no job")
		return 1
	}
	projectID := fabclient.Str(reply["project_id"])
	if projectID == "" {
		projectID = project
	}
	// client.py's ask_note line, even when quiet: an exact ask held past its kind's learned use is the submitter's to fix.
	if note := fabclient.Str(reply["ask_note"]); note != "" {
		fmt.Fprintf(os.Stderr, "fab: WARNING: %s\n", note)
	}
	if note := fabclient.Str(reply["compiler_note"]); note != "" && !quiet {
		fmt.Fprintf(os.Stderr, "fab: %s\n", note)
	}
	_ = fabclient.RecordJobRoot(jobID, clientRoot, projectID, repoID)
	if detach {
		if asJSON {
			var receipt any
			if raw, ok := reply["receipt"].(string); ok && raw != "" {
				_ = json.Unmarshal([]byte(raw), &receipt)
			}
			doc := map[string]any{
				"job":      jobID,
				"project":  projectID,
				"key":      key,
				"receipt":  receipt,
				"replayed": reply["replayed"],
				"state":    reply["state"],
			}
			out, _ := json.Marshal(doc)
			fmt.Println(string(out))
		} else if !quiet {
			suffix := ""
			if fabclient.Truthy(reply["replayed"]) {
				suffix = " REPLAYED"
			}
			fmt.Fprintf(os.Stderr, "fab: job %s %s%s\n", jobID, fabclient.PyStr(reply["state"]), suffix)
		}
		return 0
	}

	// Attached execution: the submission's receipt line (client.py's; scripts/land reads a red's job from it), then follow
	// to the terminal state holding the job (a TERM cancels it under --cancel-on-exit), print the whole log, fetch any
	// artifacts, and exit with the job's exit status.
	if !quiet {
		var receipt map[string]any
		raw, _ := reply["receipt"].(string)
		dec := json.NewDecoder(strings.NewReader(raw))
		dec.UseNumber()
		if err := dec.Decode(&receipt); err != nil {
			fmt.Fprintln(os.Stderr, "fab: job.submit reply carried no receipt")
			return 1
		}
		commit, ok := fabclient.NumIntOK(receipt["commit_seq"])
		if !ok || fabclient.Str(receipt["outcome"]) == "" || fabclient.Str(receipt["receipt_id"]) == "" {
			fmt.Fprintln(os.Stderr, "fab: job.submit receipt carried no outcome, receipt_id or commit_seq")
			return 1
		}
		suffix := ""
		if fabclient.Truthy(reply["replayed"]) {
			suffix = " REPLAYED"
		}
		fmt.Fprintf(os.Stderr, "fab: job %s %s (receipt %s, commit %d)%s\n", jobID, fabclient.Str(receipt["outcome"]),
			fabclient.Str(receipt["receipt_id"]), commit, suffix)
	}
	held := fabclient.HoldJob(b, projectID, jobID, key, os.Stdout, cancelOnExit)
	final, err := fabclient.Follow(b, projectID, jobID, quiet)
	held.Release()
	carrier.Close() // the forward lives exactly as long as the job this client follows
	if err != nil {
		return classifyTestErr(err, key)
	}
	logged := &fabclient.LineEnd{W: os.Stdout}
	if err := fabclient.PrintWholeLog(b, projectID, jobID, logged, os.Stderr); err != nil {
		return classifyTestErr(err, key)
	}
	code := fabclient.ExitFor(final)
	delivered := len(artifacts) == 0 || !fabclient.Truthy(final["terminal"]) || fabclient.FetchArtifacts(b, projectID, jobID, say)
	// The command's exit footer is the run's last line, after the artifact lines: a reader that binds the run to it
	// (GT's sharded gate, gen3 landfast) finds it whatever the client's own exit says.
	if footer := fabclient.ExitFooter(final); footer != "" {
		if logged.Open {
			footer = "\n" + footer
		}
		fmt.Println(footer)
	}
	if !delivered && code == 0 {
		return fabclient.ExitArtifact
	}
	return code
}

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

func cmdJob(args []string) int {
	if len(args) == 0 {
		fmt.Fprintln(os.Stderr, jobUsage)
		return 1
	}
	verb := args[0]
	if isHelpWord(verb) {
		fmt.Println(jobUsage)
		return 0
	}
	rest := args[1:]
	// The verb is judged before its flags: the front hands this client every job call whose root gen3's probes miss
	// (another seat's job, usually), writes included, and a verb it lacked once answered as its first flag
	// ('fab: unknown flag "--cores"' for a resize fabd was never asked).
	switch verb {
	case "get", "list", "log", "cancel", "wait", "top", "artifacts", "resize":
	case "reconcile":
		// Gen5 op_job_reconcile runs a queue-wide placement pass, ignoring job and decision.
		// Refuse before sending: even checking for a receipt afterwards would be too late.
		const detail = "fab job reconcile is unavailable: fabd's job.reconcile runs a queue-wide placement pass and ignores the job and decision, so no per-job reconcile is served yet"
		if len(rest) == 1 && isHelpWord(rest[0]) {
			fmt.Println(jobUsage + "\n" + detail)
			return 0
		}
		return exitForErr(&fabclient.Refused{Code: "UNSERVED", Detail: detail})
	case "tail":
		return cmdTail(rest)
	default:
		fmt.Fprintf(os.Stderr, "fab job: unknown verb %q (%s)\n", verb, jobUsage)
		return 1
	}
	var clientRoot, project, key, reason, submittedBy, generation string
	var cores, wallMin string
	var hasCores, hasWallMin bool
	var running, sizeOnly, asJSON, hasGeneration bool
	var limit int
	var before *int64
	var offset int64
	var hasOffset bool
	var hasBytes bool
	var bytesLimit int64 = -1
	var positional []string

	for i := 0; i < len(rest); i++ {
		a := rest[i]
		flagName, eqVal, hasEq := a, "", false
		if strings.HasPrefix(a, "--") {
			flagName, eqVal, hasEq = strings.Cut(a, "=")
		}
		needVal := func(flag string) (string, bool) {
			if hasEq {
				return eqVal, true
			}
			if i+1 >= len(rest) {
				fmt.Fprintf(os.Stderr, "fab: %s needs a value\n", flag)
				return "", false
			}
			i++
			return rest[i], true
		}
		switch flagName {
		case "-h", "--help":
			if verb == "resize" {
				fmt.Println(resizeUsage)
			} else {
				fmt.Println(jobUsage)
			}
			return 0
		case "--cores", "--wall-min":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			if flagName == "--cores" {
				cores, hasCores = v, true
			} else {
				wallMin, hasWallMin = v, true
			}
		case "--decision":
			fmt.Fprintf(os.Stderr, "fab job %s: --decision is fab job reconcile's\n", verb)
			return 1
		case "--client-root":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			clientRoot = v
		case "--project":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			project = v
		case "--key":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			key = v
		case "--reason":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			reason = v
		case "--generation":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			generation = v
			hasGeneration = true
		case "--submitted-by":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			submittedBy = v
		case "--running":
			running = true
		case "--json":
			asJSON = true
		case "--size":
			sizeOnly = true
		case "--limit":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			n, err := strconv.Atoi(strings.TrimSpace(v))
			if err != nil {
				fmt.Fprintln(os.Stderr, "fab: --limit is not a number")
				return 1
			}
			limit = n
		case "--before":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			n, err := strconv.ParseInt(v, 10, 64)
			if err != nil || n <= 0 || strings.TrimSpace(v) != v || strings.HasPrefix(v, "+") {
				fmt.Fprintln(os.Stderr, "fab: --before needs a positive row cursor (a page's next_before)")
				return 1
			}
			before = &n
		case "--offset":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			n, err := strconv.ParseInt(strings.TrimSpace(v), 10, 64)
			if err != nil || n < 0 {
				fmt.Fprintln(os.Stderr, "fab: --offset is not a non-negative number")
				return 1
			}
			hasOffset = true
			offset = n
		case "--bytes":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			n, err := strconv.ParseInt(strings.TrimSpace(v), 10, 64)
			if err != nil || n < 0 {
				fmt.Fprintln(os.Stderr, "fab: --bytes is not a non-negative number")
				return 1
			}
			hasBytes = true
			bytesLimit = n
		default:
			if strings.HasPrefix(a, "-") {
				fmt.Fprintf(os.Stderr, "fab job %s: unknown flag %q (%s)\n", verb, a, jobUsage)
				return 1
			}
			positional = append(positional, a)
		}
	}
	if verb != "resize" && (hasCores || hasWallMin) {
		fmt.Fprintf(os.Stderr, "fab job %s: --cores and --wall-min are fab job resize's (%s)\n", verb, resizeUsage)
		return 1
	}
	var resize map[string]any
	if verb == "resize" {
		if len(positional) != 1 {
			fmt.Fprintf(os.Stderr, "fab job resize: name a job (%s)\n", resizeUsage)
			return 1
		}
		fields, err := resizeFields(cores, hasCores, wallMin, hasWallMin)
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			return 1
		}
		resize = fields
	}
	var targetJobID string
	if len(positional) == 1 && verb != "list" {
		targetJobID = positional[0]
	}
	b, err := fabclient.BindForJob(clientRoot, project, targetJobID)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	if project == "" {
		project = b.Project
	}

	switch verb {
	case "list":
		reply, err := fabclient.JobList(b, project, running, limit, before, submittedBy)
		if err != nil {
			return exitForErr(err)
		}
		if asJSON {
			out, _ := json.Marshal(map[string]any{
				"jobs":        reply["jobs"],
				"next_before": reply["next_before"],
			})
			fmt.Println(string(out))
			return 0
		}
		out, _ := json.Marshal(reply["jobs"])
		fmt.Println(string(out))
		return 0
	case "get":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job get: name a job")
			return 1
		}
		doc, err := fabclient.JobGet(b, project, positional[0])
		if err != nil {
			return exitForErr(err)
		}
		out, _ := json.Marshal(doc)
		fmt.Println(string(out))
		return 0
	case "wait":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job wait: name a job")
			return 1
		}
		final, err := fabclient.Follow(b, project, positional[0], false)
		if err != nil {
			return exitForErr(err)
		}
		out, _ := json.Marshal(final)
		fmt.Println(string(out))
		return fabclient.ExitFor(final)
	case "log":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job log: name a job")
			return 1
		}
		jobID := positional[0]
		if sizeOnly {
			reply, err := fabclient.JobLog(b, project, jobID, 0, 0, true)
			if err != nil {
				return exitForErr(err)
			}
			if size, ok := fabclient.NumIntOK(reply["size"]); ok {
				fmt.Println(size)
				return 0
			}
			if total, ok := fabclient.NumIntOK(reply["total"]); ok {
				fmt.Println(total)
				return 0
			}
			fmt.Fprintf(os.Stderr, "fab: %s has no node yet, so no log to size\n", jobID)
			return fabclient.ExitUnknown
		}
		if hasOffset || hasBytes {
			if err := printNodeLogPages(b, project, jobID, offset, bytesLimit, os.Stdout); err != nil {
				return exitForErr(err)
			}
			return 0
		}
		if err := fabclient.PrintLog(b, project, jobID, os.Stdout); err != nil {
			return exitForErr(err)
		}
		return 0
	case "cancel":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job cancel: name a job")
			return 1
		}
		var reply map[string]any
		var err error
		if hasGeneration {
			if key == "" {
				key = fabclient.NewKey()
			}
			fields := fabclient.CancelFields(project, positional[0], key, reason)
			fields["generation"] = generation
			reply, err = fabclient.CallRetrying(b, fabclient.Request{Op: "job.cancel", Fields: fields}, key)
		} else {
			reply, err = fabclient.JobCancel(b, project, positional[0], key, reason)
		}
		if err != nil {
			return exitForErr(err)
		}
		fmt.Println(fabclient.PyStr(reply["state"]))
		return 0
	case "top":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job top: name a job")
			return 1
		}
		reply, err := fabclient.JobTop(b, project, positional[0])
		if err != nil {
			return exitForErr(err)
		}
		if asJSON {
			var doc any
			if top, ok := reply["top"]; ok {
				doc = top
			} else if fabclient.Str(reply["job_id"]) != "" {
				m := make(map[string]any, len(reply))
				for k, v := range reply {
					if k != "ok" {
						m[k] = v
					}
				}
				doc = m
			} else {
				fmt.Fprintln(os.Stderr, "fab: job.top reply carried no top")
				return 1
			}
			out, err := json.Marshal(doc)
			if err != nil {
				fmt.Fprintf(os.Stderr, "fab: %v\n", err)
				return 1
			}
			fmt.Println(string(out))
			return 0
		}
		if text, ok := reply["text"]; ok {
			fmt.Print(fabclient.PyStr(text))
			return 0
		}
		if jobID := fabclient.Str(reply["job_id"]); jobID != "" {
			fmt.Printf("%s state=%s host=%s cores=%d (min=%d max=%d)\n",
				jobID, fabclient.Str(reply["state"]), dash(reply["host"]),
				fabclient.NumInt(reply["allocated_cores"]), fabclient.NumInt(reply["min_cores"]),
				fabclient.NumInt(reply["max_cores"]))
			return 0
		}
		fmt.Fprintln(os.Stderr, "fab: job.top reply carried no text")
		return 1
	case "artifacts":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job artifacts: name a job")
			return 1
		}
		say := func(msg string) {
			fmt.Fprintf(os.Stderr, "fab: %s\n", msg)
		}
		if !fabclient.FetchArtifacts(b, project, positional[0], say) {
			return fabclient.ExitArtifact
		}
		return 0
	case "resize":
		// gen3 cmd/fabc's resize: the node's line (fabd's said), and a wall asked of a fabd that drops it said, never "raised".
		resize["project"], resize["job"] = project, positional[0]
		reply, err := fabclient.CallRetrying(b, fabclient.Request{Op: "job.resize", Fields: resize}, "")
		if err != nil {
			return exitForErr(err)
		}
		if _, asked := resize["wall_ms"]; asked {
			if _, raised := reply["wall_ms"]; !raised {
				fmt.Fprintln(os.Stderr, "fab: fabd raised no wall: it predates `fab job resize --wall-min`")
				return 1
			}
		}
		said, ok := reply["said"]
		if !ok {
			fmt.Fprintln(os.Stderr, "fab: job.resize reply carried no said")
			return 1
		}
		fmt.Println(fabclient.PyStr(said))
		return 0
	default:
		fmt.Fprintf(os.Stderr, "fab job: unknown verb %q\n", verb)
		return 1
	}
}

// resizeFields is gen3 cmd/fabc's: --cores and --wall-min as job.resize's cores and wall_ms, one or both; --wall-min is
// minutes, a decimal allowed as at submit, sent as whole milliseconds.
func resizeFields(cores string, hasCores bool, wall string, hasWall bool) (map[string]any, error) {
	if !hasCores && !hasWall {
		return nil, errors.New(resizeUsage)
	}
	fields := map[string]any{}
	if hasCores {
		n, err := strconv.Atoi(strings.TrimSpace(cores))
		if err != nil || n < 1 {
			return nil, errors.New(resizeUsage)
		}
		fields["cores"] = n
	}
	if hasWall {
		f, err := strconv.ParseFloat(strings.TrimSpace(wall), 64)
		if err != nil {
			return nil, errors.New("fab: --wall-min is not a number")
		}
		if math.IsNaN(f) || math.IsInf(f, 0) || f <= 0 {
			return nil, errors.New("fab: --wall-min is minutes above 0")
		}
		fields["wall_ms"] = int64(f * 60000)
	}
	return fields, nil
}

// printNodeLogPages reads the node log from offset up to want bytes (want < 0 reads to eof),
// looping across fabd's per-page cap (DEFAULT_LOG_PAGE_BYTES) as gen3 cmd/fabc/read.go:333-362 does.
func printNodeLogPages(b *fabclient.Binding, project, jobID string, offset, want int64, out io.Writer) error {
	for want != 0 {
		reply, err := fabclient.JobLog(b, project, jobID, offset, want, true)
		if err != nil {
			return err
		}
		data, err := fabclient.B64Decode(fabclient.Str(reply["text"]))
		if err != nil {
			return fmt.Errorf("job.log page is not base64: %v", err)
		}
		if want > 0 && int64(len(data)) > want {
			data = data[:want]
		}
		if len(data) > 0 {
			if _, err := out.Write(data); err != nil {
				return err
			}
		}
		if want > 0 {
			want -= int64(len(data))
		}
		if fabclient.Truthy(reply["eof"]) || len(data) == 0 || want == 0 {
			break
		}
		rawNext, ok := reply["next"]
		if !ok {
			return fmt.Errorf("job.log page carried no next")
		}
		next, ok := fabclient.NumIntOK(rawNext)
		if !ok || next <= offset {
			return fmt.Errorf("job.log page made no progress (offset %d, next %v)", offset, rawNext)
		}
		offset = next
	}
	return nil
}

func cmdTail(args []string) int {
	var clientRoot, project string
	var lines int
	var hasLines bool
	var positional []string
	for i := 0; i < len(args); i++ {
		a := args[i]
		switch a {
		case "-h", "--help":
			fmt.Println(tailUsage)
			return 0
		case "--client-root":
			if i+1 >= len(args) {
				fmt.Fprintln(os.Stderr, "fab: --client-root needs a value")
				return 1
			}
			i++
			clientRoot = args[i]
		case "--project":
			if i+1 >= len(args) {
				fmt.Fprintln(os.Stderr, "fab: --project needs a value")
				return 1
			}
			i++
			project = args[i]
		case "-n":
			if i+1 >= len(args) {
				fmt.Fprintln(os.Stderr, "fab: -n needs a value")
				return 1
			}
			i++
			n, err := strconv.Atoi(strings.TrimSpace(args[i]))
			if err != nil || n < 0 {
				fmt.Fprintln(os.Stderr, "fab: -n is not a non-negative number")
				return 1
			}
			lines = n
			hasLines = true
		case "-f", "--follow":
			// plain `fab tail` already follows live jobs to completion
		default:
			if strings.HasPrefix(a, "-") {
				fmt.Fprintf(os.Stderr, "fab: unknown flag %q\n", a)
				return 1
			}
			positional = append(positional, a)
		}
	}
	if len(positional) == 0 {
		fmt.Fprintln(os.Stderr, "fab tail: name a job")
		return 1
	}
	// Legacy shape `fab tail <host> <id>`: take last positional as job ID.
	jobID := positional[len(positional)-1]
	b, err := fabclient.BindForJob(clientRoot, project, jobID)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	if project == "" {
		project = b.Project
	}
	code, err := fabclient.Tail(b, project, jobID, lines, hasLines, os.Stdout, os.Stderr)
	if err != nil {
		return exitForErr(err)
	}
	return code
}

func cmdLogs(args []string) int {
	return cmdTail(args)
}
