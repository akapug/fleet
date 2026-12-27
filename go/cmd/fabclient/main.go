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
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strconv"
	"strings"
	"time"
	"unicode"

	"github.com/akapug/fleet/go/fabclient"
	_ "github.com/akapug/fleet/go/internal/procs" // size this short-lived process before main
)

const (
	topUsage    = "usage: fab <test|run|build|job|nodes|capacity|whoami|tail|logs|status|book|maint|kill|gc|artifacts|agreement|mirror> [args...]"
	nodesUsage  = "usage: fab nodes [--json] [--client-root DIR]"
	whoamiUsage = "usage: fab whoami [--json] [--own-connection] [--project P] [--client-root DIR]"
	testUsage   = "usage: fab test|run|build [OPTIONS] -- CMD [ARGS...]\n" +
		"  --repo DIR, --ref REF, --tree SHA, --project P, --fabd-repo R, --kind KIND\n" +
		"  --patch FILE|- (run REF, else HEAD, with a -p1 diff applied, as one commit made here)\n" +
		"  --cores N[:M], --cores-max N, --memory-gb N, --scratch-gb N, --wall-min N\n" +
		"  --host H, --strict WHY, --executor E, --fallback, --require K=V, --quiet-node, --work-kind KIND\n" +
		"  --hub-port PORT, --serves K=V, --input PATH, --artifact GLOB, --priority P, --p0, --research, --key K\n" +
		"      --input PATH is files beside the checkout, read at $FAB_INPUT_DIR; the job still builds --repo, never PATH\n" +
		"  --send FILE, --send-loose     untracked files go with the folder; --send names one kept back for its secret's name,\n" +
		"      --send-loose sends them also past fab.loose_files_max_mb\n" +
		"  --suite NAME, --exact WHY, --slots N, --independent-of-key\n" +
		"  --isolated-home, --open-home, --isolated-network N\n" +
		"  --docker                      the node's docker socket for this job; needs the grant job.docker\n" +
		"      a browser (Chromium) started in an ordinary job ends at once: its own sandbox needs user namespaces, which a job does not get;\n" +
		"      --require probe=own-kernel runs the command in a small machine of its own, which has them\n" +
		"  --snapshot, --no-snapshot, --detach, --json, --quiet, --cancel-on-exit, --client-root DIR\n" +
		"      the job's output prints whole when it ends, not as it runs: fab job log JOB --offset 0 --follow streams it\n" +
		"      --json prints one JSON object as stdout's last line: the finished job, or with --detach the submit's receipt\n" +
		"      a detached background job still in line after 60 min (dispatch.overtaken_after_min) is cancelled once its\n" +
		"      commit lands on main or its lane's newer head holds it; --no-supersede keeps it\n" +
		"  --no-supersede                keep this branch's older queued runs, and this one when its lane or main moves on\n" +
		"  --no-answer-reuse             job.fabtest_trial's answer reuse never stands in for this run\n" +
		"  --again JOB, --job-id ID\n" +
		"  --booking B                 the booking this job draws from (FAB_BOOKING when absent); only its holder may name it\n" +
		"  not served, and refused by name: --steps, --state, --control, --cache-results, --rerun-since, --focus, --plan,\n" +
		"  --volume, --role, --isolated-toolchain"
	jobUsage = "usage: fab job <get|show|state|list|log|cancel|kill|wait|tail|top|artifacts|resize|priority> [OPTIONS] [JOB_ID]\n" +
		"  fab job get JOB             the job's whole record as JSON\n" +
		"  fab job show JOB            the same record get prints (a synonym for get)\n" +
		"  fab job state JOB           the job's one word: its state (RUNNING, SUCCEEDED, ...)\n" +
		"  fab job wait JOB [--timeout SECONDS]   follow it to the end; exits with its result, or 124 when SECONDS end first\n" +
		"  fab job log JOB [--offset N] --follow   its log from byte N on as it grows, to the job's end; exits with its result\n" +
		"  fab job list --waiting        this project's waiting jobs, one line each with why it waits\n" +
		"  fab job list --failed [--json]   failed jobs with id, lane, seat, and ready log_cmd\n" +
		"  fab job artifacts JOB [--file PATH [--to FILE]]   its result files, or only that one, into FILE or .fab-artifacts/JOB.files/PATH\n" +
		"  fab job priority JOB CLASS    put your own waiting job in another class: p0, normal or background"
	resizeUsage = "usage: fab job resize JOB [--cores N] [--wall-min M]  (cores between 1 and the cores the job asked; " +
		"the wall in minutes from its start, raised only)"
	tailUsage = "usage: fab tail|logs [-n LINES] [-f|--follow] [--project P] [--client-root DIR] JOB_ID\n" +
		"to search a whole log: fab job log JOB_ID --offset 0 | grep -n PATTERN"
)

func main() {
	if len(os.Args) == 3 && os.Args[1] == fabclient.WaitCarrierVerb { // started by a follow (go/fabclient/waitcarrier.go)
		os.Exit(fabclient.ServeWaitCarrier(os.Args[2], os.Stdin))
	}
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

// notYourJob says what fabd's bare DENIED means for a verb that names a job: it answers so for a job of another project
// and for one this login holds no grant on, and never which.
func notYourJob(err error, project, job string) error {
	var refused *fabclient.Refused
	if job == "" || !errors.As(err, &refused) || refused.Code != "FORBIDDEN" || refused.Detail != "DENIED" {
		return err
	}
	return &fabclient.Refused{Code: refused.Code, Reply: refused.Reply,
		Detail: fmt.Sprintf("%s is not in project %s, or your login may not read it; --project P names the job's own", job, project)}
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
	project := ""
	ownConnection := false
	for i := 0; i < len(args); i++ {
		a := args[i]
		flagName, eqVal, hasEq := a, "", false
		if strings.HasPrefix(a, "--") {
			flagName, eqVal, hasEq = strings.Cut(a, "=")
		}
		switch flagName {
		case "-h", "--help":
			fmt.Println(whoamiUsage)
			return 0
		case "--json":
		case "--own-connection":
			ownConnection = true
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
		case "--project":
			if hasEq {
				project = eqVal
			} else {
				if i+1 >= len(args) {
					fmt.Fprintln(os.Stderr, "fab: --project needs a value")
					return 1
				}
				i++
				project = args[i]
			}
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
	if project != "" {
		b.Project = project
	}
	if ownConnection && b.Gateway != nil {
		door := *b.Gateway
		door.NoMux = true
		b.Gateway = &door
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
		booking        string
		bookingNamed   bool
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
		docker         bool
		snapshot       bool
		noSnapshot     bool
		detach         bool
		asJSON         bool
		quiet          bool
		quietNode      bool
		workKind       string
		cancelOnExit   bool
		noSupersede    bool
		noAnswerReuse  bool // --no-answer-reuse: job.fabtest_trial's arm (b) may not answer this run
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
		excludeAsked   []string // --exclude-host, beside FAB_EXCLUDE_HOSTS
		sendNamed      []string // --send, untracked files that go whatever their name
		sendLoose      bool     // --send-loose, untracked files that go whatever their size
		speedNamed     bool
		compilerUse    string
		patchSource    string
		patchNamed     bool
		fabSource      bool
		fabSourceParts = map[string]string{}
		pushQualRaw    string
		pushQualNamed  bool
		secretNames    []string
		unservedFlag   string
		command        []string
		cargoWords     []string
		lane           laneC    // --again, --steps, --only, --job-id, --control, --cache-results, --rerun-since, --state
		optionWords    []string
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
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			coresExact, exactNamed = v, true
		case "--slots":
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
			// A job stages one directory: a second --input replaced the first, which was dropped without a word.
			if inputPath != "" {
				fmt.Fprintln(os.Stderr, "fab: a job takes one --input: put both under one directory; nothing was sent")
				return 2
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
		case "--booking":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			booking, bookingNamed = v, true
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
		case "--send":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			sendNamed = append(sendNamed, v)
		case "--host":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			host = v
		case "--exclude-host":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			named := excludeHosts(v)
			if len(named) == 0 {
				fmt.Fprintln(os.Stderr, "fab: --exclude-host needs a node's name")
				return 1
			}
			excludeAsked = append(excludeAsked, named...)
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
		case "--send-loose":
			if !needBool() {
				return 1
			}
			sendLoose = true
		case "--open-home":
			if !needBool() {
				return 1
			}
			openHome = true
		case "--docker":
			// The ask for the node's docker socket: the submit key "docker", which the fabd admits only for a
			// principal holding the explicit grant job.docker (server.rs resolve_and_authorize_sandbox_caps).
			if !needBool() {
				return 1
			}
			docker = true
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
		case "--work-kind":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			workKind = v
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
		case "--no-answer-reuse":
			if !needBool() {
				return 1
			}
			noAnswerReuse = true
		case "--independent-of-key":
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
		case "--steps", "--only":
			fmt.Fprintf(os.Stderr, "fab: %s: fabd runs no step plans; name the command after --. Nothing was submitted\n", flagName)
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
		case "--push-qualification-json":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			pushQualRaw, pushQualNamed = v, true
		case "--secret":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			secretNames = append(secretNames, v)
		case "--isolated-limits", "--isolated-sockets",
			"--gate-authority", "--gate-class", "--gate-execution-s", "--gate-expected-tree",
			"--gate-identity-json", "--gate-label", "--gate-queue-s", "--gate-request-key":
			if _, ok := needVal(flagName); !ok {
				return 1
			}
			if unservedFlag == "" {
				unservedFlag = flagName
			}
		default:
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
	if msg := lane.argRefusal(optionWords); msg != "" {
		fmt.Fprintln(os.Stderr, msg)
		return 1
	}
	if unservedFlag != "" {
		fmt.Fprintf(os.Stderr, "fab: %s is not served on this fab. Nothing was submitted\n", unservedFlag)
		return 1
	}
	var pushQualification map[string]any
	if pushQualNamed {
		if err := json.Unmarshal([]byte(pushQualRaw), &pushQualification); err != nil || pushQualification == nil {
			fmt.Fprintln(os.Stderr, "fab: --push-qualification-json needs a JSON scope object")
			return 1
		}
	}
	if kind == "CARGO_BUILD" {
		if len(command) == 0 && !lane.againNamed {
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
	if len(fabSourceParts) > 0 && (fabSourceParts["--fab-source-repo"] == "" ||
		fabSourceParts["--fab-source-commit"] == "" || fabSourceParts["--fab-source-tree"] == "") {
		fmt.Fprintln(os.Stderr, "fab: explicit --fab-source needs --fab-source-repo, --fab-source-commit and --fab-source-tree together")
		return 1
	}
	if fabSource || len(fabSourceParts) > 0 {
		fmt.Fprintln(os.Stderr, "fab: --fab-source: fabd lays out no independent source (separate source-room layout is"+
			" not supported), so the job would run without it; nothing was sent")
		return 1
	}
	if !bookingNamed {
		booking = os.Getenv("FAB_BOOKING")
	}
	excluded := excludeHosts(os.Getenv("FAB_EXCLUDE_HOSTS") + "," + strings.Join(excludeAsked, ","))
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
	if focus {
		fmt.Fprintln(os.Stderr, "fab: --focus previews a native module selection beside --plan, and this fab serves neither the preview nor the selection; name the modules after -- instead. Nothing was submitted")
		return 1
	}
	cancelOnExit = cancelOnExit || os.Getenv("FAB_CANCEL_ON_EXIT") == "1"
	// A pair in which one word would be read and the other dropped without a word.
	switch {
	case snapshot && (noSnapshot || ref != "" || patchNamed || lane.againNamed):
		fmt.Fprintln(os.Stderr, "fab: --snapshot sends the working tree, so it goes with none of --no-snapshot, --ref, --patch and"+
			" --again: drop one. Nothing was submitted")
		return 1
	case len(sendNamed) > 0 && (noSnapshot && !snapshot || ref != "" || patchNamed || lane.againNamed):
		fmt.Fprintln(os.Stderr, "fab: --send names a file git does not track, and --no-snapshot, --ref, --patch and --again send a commit:"+
			" drop one. Nothing was submitted")
		return 1
	case openHome && isolatedHome:
		fmt.Fprintln(os.Stderr, "fab: --open-home and --isolated-home ask for opposite homes: drop one. Nothing was submitted")
		return 1
	case supersedeNamed != "" && (noSupersede || kind == "LAND"):
		fmt.Fprintln(os.Stderr, "fab: --supersede-key is not read with --no-supersede or --kind LAND: drop one. Nothing was submitted")
		return 1
	}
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
	if len(hubPorts) > 0 && fallback {
		fmt.Fprintln(os.Stderr, "fab: --hub-port cannot be used with --fallback: the port is forwarded to one node, so the job cannot move to another")
		return 1
	}
	if !lane.againNamed { // a rerun keeps what its own record required
		requires = append(excludeHosts(os.Getenv("FAB_REQUIRE")), requires...) // a list as FAB_EXCLUDE_HOSTS is one
	}
	if len(command) == 0 && suite == "" && !lane.againNamed {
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
	serves, err := servesWords(servesRaw, repoDir, ref)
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
		if slices.Contains(excluded, again.node) {
			by := "FAB_EXCLUDE_HOSTS"
			if slices.Contains(excludeAsked, again.node) {
				by = "--exclude-host"
			}
			fmt.Fprintf(os.Stderr, "fab: --again %s: %s names %s, the node it ran on; unset it for this rerun\n",
				lane.again, by, again.node)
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
	ran := fabclient.Ran{}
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
		tip, tree, err = fabclient.SnapshotSafe(repoDir, fabclient.Held(b, project, repoID),
			fabclient.Sending{Dirty: &ran, Named: sendNamed, Quiet: quiet, Loose: sendLoose, Limits: fabclient.LooseLimits})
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
	// A rerun keeps its source job's command, and --control runs the trunk, not this tree.
	if !lane.againNamed && lane.control == "" {
		var folder string
		if command, folder = fabclient.CargoFolder(repoDir, tip, command); folder != "" {
			say(fmt.Sprintf("test: the checkout's root has no Cargo.toml: runs in %s/", folder))
		}
	}
	say(buildsWords(tip, repoDir, inputPath))
	if shippedTree, err := fabclient.ShipSource(b, repoDir, project, repoID, tip, say); err != nil {
		return classifyTestErr(err, key)
	} else if shippedTree != "" {
		tree = shippedTree
	}
	if treePin != "" && treePin != tree {
		fmt.Fprintf(os.Stderr, "fab: this snapshot's tree is %s, and --tree names %s\n", tree, treePin)
		return 1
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
	if docker {
		fields["docker"] = true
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
	if noAnswerReuse {
		fields["no_answer_reuse"] = true
	}
	if !cancelOnExit && fabclient.KeepOnLoss(b) {
		fields["keep_on_loss"] = true
	}
	if !detach {
		// This client follows the job: fabd reaps it once no follower has read it for client.lost_grace_s. A bounded caller
		// (--cancel-on-exit) says so too: killed outright, it sends no cancel.
		fields["attached"] = true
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
	if workKind != "" {
		placement["work_kind"] = workKind
	}
	if speedNamed {
		placement["min_core_speed_milli"] = speedMilli
	}
	if len(excluded) > 0 {
		placement["exclude_hosts"] = excluded
	}
	if avoid := excludeHosts(os.Getenv("FAB_AVOID_HOSTS")); len(avoid) > 0 {
		placement["avoid_hosts"] = avoid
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
		if at := fabclient.LaneHead(repoDir, ref); at != nil && again == nil {
			fields["lane_head"] = at
		}
	}
	if len(artifacts) > 0 {
		fields["artifacts"] = artifacts
	}
	if pushQualification != nil {
		fields["push_qualification"] = pushQualification
	}
	if len(secretNames) > 0 {
		fields["secrets"] = secretNames
	}
	if booking != "" {
		fields["booking"] = booking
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
	// job.fabtest_trial arm (b): fabd answered with an earlier green job's, nothing ran — say so even when quiet.
	if reply["fabtest_reuse"] != nil {
		fmt.Fprintln(os.Stderr, fabtestReuseSaid)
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

	// Attached execution: the submission's receipt line (client.py's; a land reads a red's job from it), then follow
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
		if reply["fabtest_reuse"] == nil {
			fmt.Fprintf(os.Stderr, "fab: job %s: its output prints here whole when it ends; watch it now: fab job log %s --offset 0 --follow (if a tool cuts this output, the failed tests stand at the end of that log)\n", jobID, jobID)
		}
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
	cleanGreen := code == 0 && fabclient.Str(final["reason"]) == "" && !zeroTestsRan(final)
	hinted := false
	if cleanGreen && reply["fabtest_reuse"] == nil && trialStamped(final) {
		if logged.Open {
			fmt.Println()
		}
		fmt.Println(fabtestHint)
		logged.Open = false
		hinted = true
	}
	if cleanGreen && reply["fabtest_reuse"] == nil && !hinted && fabclient.LandingProject(project) {
		if logged.Open {
			fmt.Println()
		}
		fmt.Println(landingGreen(final))
		logged.Open = false
	}
	if ran.Files > 0 {
		fmt.Fprintf(os.Stderr, "fab: this is not commit %s alone: it runs with %d uncommitted files\n", ran.Head, ran.Files)
	}
	if line := testSummaryLine(final); line != "" {
		if logged.Open {
			fmt.Println()
		}
		fmt.Println(line)
		logged.Open = false
	}
	if footer := fabclient.ExitFooter(final); footer != "" {
		if logged.Open {
			footer = "\n" + footer
		}
		fmt.Println(footer)
		logged.Open = false
	}
	// --json: the finished job's object is stdout's last line, after the log and the footer, as bin/fabc-client prints it
	// (go/client/cmd/fabc). A caller that reads no object there takes the job for one that never ran.
	if asJSON {
		if logged.Open {
			fmt.Println()
		}
		out, err := json.Marshal(final)
		if err != nil {
			fmt.Fprintf(os.Stderr, "fab: the job record does not encode as JSON: %v\n", err)
			return 1
		}
		fmt.Println(string(out))
	}
	if !delivered && code == 0 {
		return fabclient.ExitArtifact
	}
	return code
}

// excludeHosts reads a list of node names, split on commas and spaces: FAB_EXCLUDE_HOSTS and --exclude-host (fabd never
// runs the job there: it waits, and its reason names them), and FAB_AVOID_HOSTS (a wish fabd drops, with a note on the
// job, once node.pin_patience_s passes and no other node fits).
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
	switch verb {
	case "get", "show", "status", "state", "list", "log", "cancel", "kill", "wait", "top", "artifacts", "resize", "priority":
	case "reconcile":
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
	var running, waiting, failed, sizeOnly, follow, asJSON, hasGeneration, pushQualOnly bool
	var limit int
	var before *int64
	var offset int64
	var hasOffset bool
	var hasBytes bool
	var bytesLimit int64 = -1
	var deadline time.Time
	var timeout string
	var positional []string
	var file, to string
	var hasFile, hasTo bool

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
		case "--timeout":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			secs, err := strconv.ParseFloat(strings.TrimSpace(v), 64)
			if verb != "wait" || err != nil || !(secs > 0 && secs <= 1e9) {
				fmt.Fprintln(os.Stderr, "fab: --timeout is a number of seconds above 0, and fab job wait's")
				return 1
			}
			timeout, deadline = v, time.Now().Add(time.Duration(secs*float64(time.Second)))
		case "--file", "--to":
			v, ok := needVal(flagName)
			if !ok {
				return 1
			}
			if flagName == "--file" {
				file, hasFile = v, true
			} else {
				to, hasTo = v, true
			}
		case "--running":
			running = true
		case "--waiting":
			waiting = true
		case "--failed":
			failed = true
		case "--json":
			asJSON = true
		case "--push-qualification-only":
			pushQualOnly = true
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
		case "-f", "--follow":
			follow = true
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
				if verb == "get" && a == "--json" {
					// `fab job get` prints JSON already; --json is a no-op it accepts.
					asJSON = true
					continue
				}
				fmt.Fprintf(os.Stderr, "fab job %s: unknown flag %q (%s)\n", verb, a, jobUsage)
				return 1
			}
			positional = append(positional, a)
		}
	}
	if follow && (verb != "log" || sizeOnly) {
		fmt.Fprintln(os.Stderr, "fab: --follow is fab job log JOB [--offset N] --follow")
		return 1
	}
	if verb != "resize" && (hasCores || hasWallMin) {
		fmt.Fprintf(os.Stderr, "fab job %s: --cores and --wall-min are fab job resize's (%s)\n", verb, resizeUsage)
		return 1
	}
	if (hasFile || hasTo) && (verb != "artifacts" || file == "" || (hasTo && to == "")) {
		fmt.Fprintln(os.Stderr, "fab: --file PATH [--to FILE] is fab job artifacts JOB's: PATH names one file of its artifacts")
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
	if waiting && (verb != "list" || running || failed || limit > 0 || before != nil || submittedBy != "") {
		fmt.Fprintln(os.Stderr, "fab job list --waiting names every waiting job of the project; it takes --project and --json only")
		return 1
	}
	if failed && (verb != "list" || running) {
		fmt.Fprintln(os.Stderr, "fab job list --failed takes no --running or --waiting, and is fab job list's")
		return 1
	}
	if verb == "priority" && len(positional) != 2 {
		fmt.Fprintf(os.Stderr, "fab job priority: name a job and its class (%s)\n", jobUsage)
		return 1
	}
	if verb == "kill" {
		verb = "cancel"
	}
	var targetJobID string
	if (len(positional) == 1 || verb == "priority") && verb != "list" {
		targetJobID = positional[0]
	}
	b, err := fabclient.BindForJob(clientRoot, project, targetJobID)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	explicitProject := project
	if project == "" {
		project = b.Project
	}
	exitForErr := func(err error) int { return exitForErr(notYourJob(err, project, targetJobID)) }

	switch verb {
	case "get", "show", "status", "state", "wait", "log": // never a verb that writes
		if len(positional) == 1 {
			if positional[0], err = wholeJobID(b, project, positional[0]); err != nil {
				return exitForErr(err)
			}
		}
	}
	switch verb {
	case "list":
		if waiting {
			return printWaiting(b, project, asJSON)
		}
		stateFilter := ""
		if failed {
			stateFilter = "FAILED"
		}
		reply, err := fabclient.JobListWithState(b, project, running, stateFilter, limit, before, submittedBy)
		if err != nil {
			return exitForErr(err)
		}
		if failed {
			enrichFailedJobs(reply["jobs"], explicitProject)
		} else {
			stampJobListIDs(reply["jobs"])
		}
		jobs, _ := reply["jobs"].([]any)
		if asJSON {
			doc := map[string]any{"jobs": reply["jobs"], "next_before": reply["next_before"]}
			if held, cut := reply["held_since"]; cut {
				doc["held_since"] = held
			}
			out, _ := json.Marshal(doc)
			fmt.Println(string(out))
		} else {
			out, _ := json.Marshal(reply["jobs"])
			fmt.Println(string(out))
		}
		if row, more := fabclient.NumIntOK(reply["next_before"]); more {
			// Said of the asked --limit too: 200 rows with nothing said read as all there are.
			why := "the most one answer holds (read.page_rows)"
			if limit > 0 && len(jobs) >= limit {
				why = "the --limit asked"
			}
			fmt.Fprintf(os.Stderr, "fab job list: cut at %d jobs, %s; older ones: --before %d\n", len(jobs), why, row)
		} else if held, cut := fabclient.NumIntOK(reply["held_since"]); cut && !more {
			fmt.Fprintf(os.Stderr, "fab job list: fabd lists finished jobs submitted since %s; an older one reads by its id (fab job get JOB)\n", dayClockZ(held+1))
		}
		return 0
	case "get", "show", "status": // status is what a caller types for it first: the same read
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job "+verb+": name a job")
			return 1
		}
		var doc map[string]any
		var err error
		if pushQualOnly {
			reply, rerr := fabclient.CallRetrying(b, fabclient.Request{
				Op:     "job.get",
				Fields: map[string]any{"project": project, "job": positional[0], "push_qualification_only": true},
			}, "")
			if rerr != nil {
				return exitForErr(rerr)
			}
			doc, _ = reply["job"].(map[string]any)
			if doc == nil {
				fmt.Fprintln(os.Stderr, "fab: job.get reply carried no job")
				return 1
			}
		} else {
			doc, err = fabclient.JobGet(b, project, positional[0])
			if err != nil {
				return exitForErr(err)
			}
		}
		stampJobID(doc)
		out, _ := json.Marshal(doc)
		fmt.Println(string(out))
		return 0
	case "state":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job state: name a job")
			return 1
		}
		doc, err := fabclient.JobGet(b, project, positional[0])
		if err != nil {
			return exitForErr(err)
		}
		fmt.Println(fabclient.PyStr(doc["state"]))
		return 0
	case "wait":
		if len(positional) != 1 {
			fmt.Fprintln(os.Stderr, "fab job wait: name a job")
			return 1
		}
		final, err := fabclient.FollowUntil(b, project, positional[0], false, deadline)
		if errors.Is(err, fabclient.ErrWaitDeadline) {
			fmt.Fprintf(os.Stderr, "fab: job %s still runs: the wait ended on its --timeout %s; `fab job wait %s` goes on from there\n", positional[0], timeout, positional[0])
			return 124
		}
		if err != nil {
			return exitForErr(err)
		}
		stampJobID(final)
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
		if follow {
			if hasBytes {
				fmt.Fprintln(os.Stderr, "fab job log: --follow goes to the job's end; it takes no --bytes")
				return 1
			}
			code, err := fabclient.FollowLog(b, project, jobID, offset, os.Stdout, os.Stderr)
			if err != nil {
				return exitForErr(err)
			}
			return code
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
		var delivered bool
		if hasFile {
			delivered = fabclient.FetchArtifact(b, project, positional[0], file, to, say)
		} else {
			delivered = fabclient.FetchArtifacts(b, project, positional[0], say)
		}
		if !delivered {
			return fabclient.ExitArtifact
		}
		return 0
	case "priority":
		reply, err := fabclient.CallRetrying(b, fabclient.Request{Op: "job.priority",
			Fields: map[string]any{"project": project, "job": positional[0], "priority": positional[1]}}, "")
		if err != nil {
			return exitForErr(err)
		}
		fmt.Println(fabclient.PyStr(reply["said"]))
		return 0
	case "resize":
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

func stampJobID(doc any) {
	m, _ := doc.(map[string]any)
	if m == nil {
		return
	}
	if id := fabclient.Str(m["job_id"]); id != "" && fabclient.Str(m["id"]) == "" {
		m["id"] = id
	}
}

func stampJobListIDs(rows any) {
	items, _ := rows.([]any)
	for _, item := range items {
		stampJobID(item)
	}
}

// enrichFailedJobs ensures every `fab job list --failed` row carries top-level id, job_id, lane, seat (from serves,
// never submitted_by), and the ready log command (`fab job log ID [--project P]`).
func enrichFailedJobs(rows any, explicitProject string) {
	items, _ := rows.([]any)
	for _, item := range items {
		m, _ := item.(map[string]any)
		if m == nil {
			continue
		}
		stampJobID(m)
		id := fabclient.Str(m["id"])
		serves, _ := m["serves"].(map[string]any)
		m["seat"] = strings.TrimSpace(fabclient.Str(serves["seat"]))
		m["lane"] = strings.TrimSpace(fabclient.Str(serves["lane"]))
		if id != "" {
			cmd := "fab job log " + id
			if explicitProject != "" {
				cmd += " --project " + explicitProject
			}
			m["log_cmd"] = cmd
		}
	}
}

// printWaiting is `fab job list --waiting`: the waiting jobs `fab status` lists under QUEUED, alone, each with its reason.
func printWaiting(b *fabclient.Binding, project string, asJSON bool) int {
	reply, err := fabclient.StatusRead(b, fabclient.StatusOptions{Project: project, Live: true})
	if err != nil {
		return exitForErr(err)
	}
	queued, ok := reply["queued"].([]any)
	if !ok {
		fmt.Fprintln(os.Stderr, "fab: status.read reply carried no queued jobs")
		return 1
	}
	if asJSON {
		stampJobListIDs(queued)
		out, _ := json.Marshal(queued)
		fmt.Println(string(out))
		return 0
	}
	if len(queued) == 0 {
		fmt.Println("no job of this project waits")
	}
	// A job that may run on one box alone, while that box is off on purpose, is no wait of fab's: it stands apart, last.
	boxOff := func(rowAny any) bool {
		row, _ := rowAny.(map[string]any)
		return strings.Contains(fabclient.QueueReason(row), "; waits for its box: ")
	}
	sort.SliceStable(queued, func(i, j int) bool { return !boxOff(queued[i]) && boxOff(queued[j]) })
	apart := false
	for _, rowAny := range queued {
		if !apart && boxOff(rowAny) {
			apart = true
			fmt.Println("waiting for a box that is off on purpose:")
		}
		row, _ := rowAny.(map[string]any)
		fmt.Printf("%s %s %d cores waited %ds %s: %s\n", fabclient.PyStr(row["job_id"]), fabclient.PyStr(row["priority"]),
			fabclient.NumInt(row["cpu_millicores"])/1000, fabclient.NumInt(row["waited_s"]), fabclient.ServedBy(row),
			strings.Join(strings.Fields(fabclient.QueueReason(row)), " "))
	}
	return 0
}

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

// cutJobID is a job id that lost its last characters: fabd's hold 24 after job_.
var cutJobID = regexp.MustCompile("^job_[0-9a-f]{12,23}$")

// wholeJobID is the job a cut id means, for a verb that only reads, as the kept client has it. fabd answers it, to job.get
// alone, when exactly one job of the project starts so; the line above the answer names that job.
func wholeJobID(b *fabclient.Binding, project, job string) (string, error) {
	if !cutJobID.MatchString(job) {
		return job, nil
	}
	doc, err := fabclient.JobGet(b, project, job)
	if err != nil {
		return "", err
	}
	whole := fabclient.Str(doc["job_id"])
	if whole == job || !strings.HasPrefix(whole, job) {
		return job, nil
	}
	fmt.Fprintf(os.Stderr, "fab: %s is cut: read as %s, the one job of this project that starts so\n", job, whole)
	return whole, nil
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
	if jobID, err = wholeJobID(b, project, jobID); err != nil {
		return exitForErr(err)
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

func buildsWords(tip, repoDir, inputPath string) string {
	if abs, err := filepath.Abs(repoDir); err == nil {
		repoDir = abs
	}
	words := fmt.Sprintf("builds commit %.12s of %s", tip, repoDir)
	if inputPath != "" {
		words += fmt.Sprintf("; --input %s is data beside it at $FAB_INPUT_DIR, not what is built", inputPath)
	}
	return words
}
