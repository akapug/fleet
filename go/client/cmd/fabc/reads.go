package main

import (
	"fmt"
	"os"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/commandhelp"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
	"github.com/akapug/fleet/client/internal/workverbs"
)

// readTimeoutMS is the existing v1 client per-phase default, not task policy.
const readTimeoutMS = 2000

const taskCreation = "fab task add TITLE --act TEXT --due WHEN"
const taskScope = "over the goal/task record that fab goal and fleet step write; a task enters it with: " + taskCreation + " (which mints the next task/N), or fleet step task/N --act TEXT --due WHEN on an id you already hold. claim takes a row through the one exclusive door, so a second taker is refused by name; place puts a listed row on a seat with room through the placement door. Other task verbs (assign) are not served by this client; nothing was changed"

func readUsage(domain string) string {
	if domain == "task" {
		return "Create a task: " + taskCreation + ".\n" + commandhelp.TaskPage
	}
	if domain == "work" {
		// The surface is one table in client/internal/workverbs, shared with what bare `fab work` answers
		// (cmd/fleet/workread.go): the two pages used to be two hand-typed literals and had drifted apart.
		return workverbs.HelpPage()
	}
	return ""
}

// taskVerbs is the one list of the task verbs served here: the check and the refusal's words both read it, so a
// verb cannot be served while its help calls it unsupported.
var taskVerbs = []string{"show", "list", "priorities", "history", "handoff", "add", "claim", "comment", "close",
	"observed", "update", "report", "place", "reopen", "health", "burn"}

// taskVerbExamples is one line per task verb: the example that `fab task VERB --help` prints after the verb's own
// segment. Words are taken from the page; no flag is invented.
var taskVerbExamples = map[string]string{
	"show":       "fab task show ID [--json]",
	"list":       "fab task list [--all] [--json]",
	"priorities": "fab task priorities [--json]",
	"history":    "fab task history ID [--json]",
	"handoff":    "fab task handoff ID SEAT [--because TEXT]",
	"add":        "fab task add TITLE --act TEXT --due WHEN",
	"claim":      "fab task claim ID [--because TEXT]",
	"comment":    "fab task comment ID TEXT",
	"close":      "fab task close ID SHA 'SEEN: ...'",
	"observed":   "fab task observed ID --evidence TEXT",
	"update":     "fab task update ID --priority P0-P3 --because TEXT",
	"report":     "fab task report --producer --cause REF --event-id ID --priority P0-P3 --project NAME",
	"place":      "fab task place ID --on SEAT --role ROLE --brief REV",
	"reopen":     "fab task reopen ID [--because TEXT]",
	"health":     "fab task health [--json]",
	"burn":       "fab task burn [--json]",
}

// taskVerbSegment returns the verb's own segment from the first "usage:" line of commandhelp.TaskPage, or "" when the
// verb has no segment there (place and standdown have their own pages). The line is split by " | " at bracket-depth 0;
// the segment that starts with the verb is returned, ready to write as "usage: fab task VERB ...".
func taskVerbSegment(verb string) string {
	page := commandhelp.TaskPage
	at := strings.Index(page, "usage:")
	if at < 0 {
		return ""
	}
	line := page[at:]
	if end := strings.IndexByte(line, '\n'); end >= 0 {
		line = line[:end]
	}
	// Split by " | " only at bracket-depth 0: `[--comments | --all]` and
	// `(--due WHEN | --recheck DUR)` are one option each, not two segments.
	var segs []string
	depth := 0
	start := 0
	for i := 0; i < len(line)-2; i++ {
		switch line[i] {
		case '[', '(':
			depth++
		case ']', ')':
			if depth > 0 {
				depth--
			}
		case '|':
			// Check for " | " at bracket-depth 0: space before, space after.
			if depth == 0 && i > 0 && line[i-1] == ' ' && line[i+1] == ' ' {
				segs = append(segs, line[start:i-1])
				i += 1 // skip past the space after '|'
				start = i + 1
			}
		}
	}
	segs = append(segs, line[start:])
	var matches []string
	for _, seg := range segs {
		seg = strings.TrimSpace(seg)
		// The first segment starts with "usage: fab task ", strip that prefix.
		if strings.HasPrefix(seg, "usage: fab task ") {
			seg = strings.TrimPrefix(seg, "usage: fab task ")
		}
		if seg == verb || strings.HasPrefix(seg, verb+" ") {
			matches = append(matches, seg)
		}
	}
	// A verb may have more than one segment (`list` also has `list --mine --moved [--since ...]`); every served
	// form goes, joined by " | " the way the usage line itself separates them.
	return strings.Join(matches, " | ")
}

func supportedReadVerb(domain, verb string) bool {
	return domain == "task" && slices.Contains(taskVerbs, verb) ||
		domain == "work" && (verb == "list" || verb == "claim" || verb == "release" || verb == "stash" || verb == "gc" ||
			verb == "reap" || verb == "repair-remote")
}

// leaseTimeoutMS is the least a work lease verb waits: a claim cuts a room and a release proves landedness under the claims
// lock, past a read's deadline.
const leaseTimeoutMS = 120000

// readRequest forwards selectors verbatim. Only fleetd transport flags are
// consumed here; the canonical reader owns task and work policy and output.
func readRequest(domain string, argv []string) (proto.Request, string, string, time.Duration, error) {
	var req proto.Request
	if len(argv) == 0 || !supportedReadVerb(domain, argv[0]) {
		if domain == "task" {
			return req, "", "", 0, fmt.Errorf("fab task: unsupported verb; native task verbs: %s, %s", strings.Join(taskVerbs, ", "), taskScope)
		}
		if usage := readUsage(domain); usage != "" {
			return req, "", "", 0, fmt.Errorf("fab %s: unsupported read verb\n%s", domain, usage)
		}
		return req, "", "", 0, fmt.Errorf("fab %s: unsupported read verb", domain)
	}
	op := domain + "." + argv[0]
	args := argv[1:]
	var literal []string
	for i, arg := range args {
		if arg == "--" {
			literal, args = args[i:], args[:i]
			break
		}
	}
	path, _, args, err := take(args, "--sock")
	if err != nil {
		return req, "", "", 0, err
	}
	if path == "" {
		path = sock.Resolve()
	}
	keyPath, _, args, err := take(args, "--key-file")
	if err != nil {
		return req, "", "", 0, err
	}
	if keyPath == "" {
		keyPath = os.Getenv("FLEETD_KEY_FILE")
	}
	ms, found, args, err := take(args, "--timeout")
	if err != nil {
		return req, "", "", 0, err
	}
	timeoutMS := readTimeoutMS
	if domain == "work" && argv[0] != "list" {
		timeoutMS = leaseTimeoutMS
	}
	if found {
		timeoutMS, err = strconv.Atoi(ms)
		if err != nil || timeoutMS <= 0 || int64(timeoutMS) > int64((1<<63-1)/int64(time.Millisecond)) {
			return req, "", "", 0, fmt.Errorf("fab %s: --timeout needs positive milliseconds", domain)
		}
	}
	cwd, err := os.Getwd()
	if err != nil {
		return req, "", "", 0, err
	}
	args = append(args, literal...)
	if args == nil {
		args = []string{}
	}
	req = proto.Request{Op: op, Fields: map[string]any{"args": args, "cwd": cwd}}
	return req, path, keyPath, time.Duration(timeoutMS) * time.Millisecond, nil
}

func cmdRead(domain string, argv []string) int {
	// A task verb this client does not serve (assign, unknown...) is refused below by name; no other `fab` on PATH
	// is asked to run it, since there is no older release to hand it to.
	req, path, keyPath, timeout, err := readRequest(domain, argv)
	if err != nil {
		return die(err.Error())
	}
	if keyPath == "" {
		return die("no seat key (pass --key-file or set FLEETD_KEY_FILE)")
	}
	key, err := seatkey.Load(keyPath)
	if err != nil {
		return die(err.Error())
	}
	client, err := sock.DialKey(path, timeout, key)
	if err != nil {
		return die(err.Error())
	}
	defer client.Close()
	reply, err := client.CallPaged(req, timeout, os.Stdout)
	if err != nil {
		return die(err.Error())
	}
	if !reply.OK {
		fmt.Fprintf(os.Stderr, "fab: %s: %s\n", req.Op, reply.Text())
		return 2
	}
	answer, err := proto.DecodeReadAnswer(reply.Data)
	if err != nil {
		return die("fleetd returned an " + err.Error())
	}
	return answer.Print(os.Stdout, os.Stderr)
}
