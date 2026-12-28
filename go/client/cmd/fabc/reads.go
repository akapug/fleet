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

func supportedReadVerb(domain, verb string) bool {
	return domain == "task" && slices.Contains(taskVerbs, verb) ||
		domain == "work" && (verb == "list" || verb == "claim" || verb == "release" || verb == "stash" || verb == "gc" ||
			verb == "reap")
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
