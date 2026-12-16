package main

import (
	"fmt"
	"os"
	"strconv"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
	"github.com/akapug/fleet/client/internal/workverbs"
)

// readTimeoutMS is the existing v1 client per-phase default, not task policy.
const readTimeoutMS = 2000

// Native task verbs are served by fleetd from need 3's goal/task record
// (fleetd/follow.py): show, list and priorities read it, handoff names a new
// owner seat on it, comment records authenticated evidence, and close/observed
// advance its native lifecycle. Other task verbs are refused before transport.
const taskCreation = "fab task add TITLE --act TEXT --due WHEN"
const taskScope = "native task verbs: show, list, priorities, history, handoff, add, claim, comment, close, observed, update, report and place, over the goal/task record that fab goal and fleet step write; a task enters it with: " + taskCreation + " (which mints the next task/N), or fleet step task/N --act TEXT --due WHEN on an id you already hold. claim takes a row through the one exclusive door, so a second taker is refused by name; place puts a listed row on a seat with room through the placement door. Other task verbs (assign) are not served by this client; nothing was changed"

func readUsage(domain string) string {
	if domain == "task" {
		// KEEP THIS EQUAL TO fleetd/follow.py's TASK_USAGE: this is the same page, printed by this client when no fleetd
		// answers. tests/test_routed_verb_joins_every_registry.py reads both and fails when they drift.
		return "Create a task: " + taskCreation + ".\nusage: fab task show ID [--json] [--ledger native|union] | list [--all] [--all-projects] [--owner SEAT | --mine] [--json] [--evidence] | history ID | priorities [--all] [--json] | handoff ID SEAT [--because TEXT] | claim ID [--because TEXT] [--force --reason TEXT [--apply]] | add TITLE... --act TEXT (--due WHEN | --recheck DUR) [--owner SEAT|UNOWNED] [--priority P0-P3] [--title TEXT] [--criterion TEXT]... [--ref REF]... [--affects SEAT]... [--go-live-down TEXT] [--new] | comment ID TEXT... | close ID [--open-children-stay] REASON... | observed ID --evidence TEXT [--close] | update ID (--priority P0-P3 | --project NAME --because TEXT | --due WHEN --because TEXT | --recheck DUR --because TEXT)\n       `observed` RECORDS what was seen and leaves the row OPEN; `close`, or `observed --close`, ENDS it.\n       --affects SEAT STOPS that seat: its process rests until the row's go-live step is recorded. It needs --go-live-down TEXT (what that step does that needs the seat down) and an author who is the owner, the seat itself or its lead, and never names a lead. A row that only concerns a seat mentions it in chat instead.\n       Clock updates require the row owner, project lead or configured integrator; each extension is at most task.due_move_max_h hours.\n       report --producer --cause REF --event-id ID --priority P0-P3 --project NAME [--note TEXT] [--ref REF] [--kind KIND] [--owner SEAT] [--act TEXT (--due WHEN | --recheck DUR)] -- TITLE...\n       place ID (--on SEAT | --move-to SEAT | --hold WHY) --role ROLE --brief REV [--why TEXT] | place ID --release WHY\nA report creating new work requires --act and a due/recheck clock; counting an open cause keeps its act, owner and clock.\n" + taskScope
	}
	if domain == "work" {
		// The surface is one table in client/internal/workverbs, shared with what bare `fab work` answers
		// (cmd/fleet/workread.go): the two pages used to be two hand-typed literals and had drifted apart.
		return workverbs.HelpPage()
	}
	return ""
}

func supportedReadVerb(domain, verb string) bool {
	return domain == "task" && (verb == "show" || verb == "list" || verb == "priorities" || verb == "history" || verb == "handoff" ||
		verb == "add" || verb == "claim" || verb == "comment" || verb == "close" || verb == "observed" || verb == "update" || verb == "report" ||
		verb == "place") ||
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
			return req, "", "", 0, fmt.Errorf("fab task: unsupported verb; %s", taskScope)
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
	// A listing past one page prints page by page as it arrives (fleetd/pager.py); reply is then the rest of it.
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
