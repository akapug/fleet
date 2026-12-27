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

const taskCreation = "fab task add TITLE --act TEXT --due WHEN"
const taskScope = "native task verbs: show, list, priorities, history, handoff, add, claim, comment, close, observed, update, report and place, over the goal/task record that fab goal and fleet step write; a task enters it with: " + taskCreation + " (which mints the next task/N), or fleet step task/N --act TEXT --due WHEN on an id you already hold. claim takes a row through the one exclusive door, so a second taker is refused by name; place puts a listed row on a seat with room through the placement door. Other task verbs (assign) are not served by this client; nothing was changed"

func readUsage(domain string) string {
	if domain == "task" {
		return "Create a task: " + taskCreation + ".\nusage: fab task show ID [--json] [--ledger native|union] [--project NAME] | list [--all] [--all-projects] [--owner SEAT | --mine] [--project NAME] [--json] [--evidence] | history ID [--json] | priorities [--all] [--all-projects] [--owner SEAT | --mine] [--project NAME] [--json] | handoff ID SEAT [--because TEXT] [--project NAME] | claim ID [--because TEXT] [--force --reason TEXT [--apply]] | add TITLE... --act TEXT (--due WHEN | --recheck DUR) [--owner SEAT|UNOWNED] [--priority P0-P3] [--title TEXT] [--criterion TEXT]... [--ref REF]... [--affects SEAT]... [--go-live-down TEXT] [--project NAME] [--intent probe|scale] [--waits-for TEXT] [--after task/N|live:SHA|at:STAMP]... [--do TEXT --where TEXT --takes TEXT --if-not TEXT --tried TEXT] [--look 'KIND ARG' --look-must 'PHRASE'] | comment ID [--stdin] [--project NAME] TEXT... | close ID [--open-children-stay] [--repo PATH] [--because TEXT] [--cause WORD] [--learned TEXT] [--ended DATE] REASON... | reopen ID [--because TEXT] | observed ID --evidence TEXT [--close [--cause WORD]] [--open-children-stay] [--repo PATH] [--learned TEXT] [--ended DATE] | update ID (--priority P0-P3 | --project NAME --because TEXT | --due WHEN --because TEXT [--waits-for TEXT] | --recheck DUR --because TEXT | --add-label LABEL... | --remove-label LABEL... | --ref PATH [--ref PATH]... --because TEXT | --criterion TEXT [--criterion TEXT]... [--ref PATH]... --because TEXT | --intent probe|scale --because TEXT | --after task/N|live:SHA|at:STAMP|none [--after ...] | --do TEXT --where TEXT --takes TEXT --if-not TEXT --tried TEXT [--asked-before \"<what is different this time>\"] | --look 'KIND ARG' --look-must 'PHRASE' --because TEXT)\n       `observed` RECORDS what was seen and leaves the row OPEN; `close`, or `observed --close`, ENDS it.\n       --affects SEAT STOPS that seat: its process rests until the row's go-live step is recorded. It needs --go-live-down TEXT (what that step does that needs the seat down) and an author who is the owner, the seat itself or its lead, and never names a lead. A row that only concerns a seat mentions it in chat instead.\n       A close or observation that cites a commit is accepted when every sha it names is a commit on the trunk, and, when the row names a path, the commit touches it; a citation that does not verify is refused with the reason.\n       A row met by a chat row, with no commit, closes with `close ID 'met-by chat:ROW CRITERION...'`: the row is posted and later than the task, each criterion is quoted word for word, and the project's lead confirms it. A row no longer needed is not closed as done: `fleet step ID --abandon WHY` ends it, by the row's owner seat, its project's lead or the configured integrator; the owner alone ends his own ask.\n       Clock updates require the row owner, project lead or configured integrator; each extension is at most task.due_move_max_h hours.\n       A --due further out than its priority's tasks.due_max_h stands only with --waits-for TEXT naming what it waits for (a reset, a release, a person, a count of days, another row); without one it is brought to the priority's limit and one line says so. The reason rides on the row and `fab task show` shows it.\n       `update --ref PATH --because TEXT` corrects the repo-relative path the row named: the row's owner, its project's lead or the configured integrator may do it, the row's own refs take the new path, and the record's history keeps the old one beside the new with the reason. A close after it proves its commit against the corrected path. `update --intent probe|scale --because TEXT` corrects what the row states it is, by the same three: probe = local, never ships (the land door refuses its tips); a row that still says work is read as probe; scale = meant to ship. `update --criterion TEXT [--ref PATH] --because TEXT`, by the same three, adds what done is to a row filed without it; a criterion already there is never replaced.\n       report --producer --cause REF --event-id ID --priority P0-P3 --project NAME [--note TEXT] [--ref REF] [--kind KIND] [--owner SEAT] [--act TEXT (--due WHEN | --recheck DUR)] [--intent probe|scale] -- TITLE...\n       place ID (--on SEAT | --move-to SEAT | --hold WHY [--wait-for SEAT]) --role ROLE --brief REV [--why TEXT] | place ID --release WHY | health [--project NAME | --all-projects] [--json] | burn [--since NNs|NNm|NNh|NNd] [--project NAME] [--json]\n       A report creating new work requires --act and a due/recheck clock; counting an open cause keeps its act, owner and clock.\n" + taskScope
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
