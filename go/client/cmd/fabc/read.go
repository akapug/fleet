// fabc status|tail|capacity — the old `fab` read verbs as fabd calls.
//
// status.read and capacity.read answer grant-scoped; the render keeps the
// old text shape: "== host ==", "finished: N runs (exit=0:k)", the
// "<id> exit=N" machine row, and `fab tail`'s stderr status lines with
// its exit codes (the job's own, 2 for no log, 3 for a lost run, 0 on -n).
package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"sort"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// ------------------------------------------------------------- status

func cmdStatus(argv []string) int {
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	projectFlag, _, argv, err := take(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	job, _, argv, err := take(argv, "--job")
	if err != nil {
		return die(err.Error())
	}
	// The old bare --limit asks for the resident's configured row count. Only a
	// following FLAG ("--...") leaves it bare: "-1" is a value, so the
	// nonnegative check below refuses it rather than reading the default.
	for i := 0; i < len(argv); i++ {
		if argv[i] == "--limit" && (i+1 == len(argv) || strings.HasPrefix(argv[i+1], "--")) {
			argv = append(argv[:i+1], append([]string{"default"}, argv[i+1:]...)...)
			i++
		}
	}
	limit, limitFound, argv, err := take(argv, "--limit")
	if err != nil {
		return die(err.Error())
	}
	live, argv := flag(argv, "--live") // the engine's own state IS the live answer
	history, argv := flag(argv, "--history")
	asJSON, argv := flag(argv, "--json")
	host := ""
	if len(argv) > 0 && !strings.HasPrefix(argv[0], "-") {
		host = argv[0]
		argv = argv[1:]
	}
	if job == "" && len(argv) > 0 && !strings.HasPrefix(argv[0], "-") {
		job = argv[0] // `fab status <host> <id>`: the second positional is the old machine read
		argv = argv[1:]
	}
	if history && limitFound {
		return die("fab status: --history and --limit used together")
	}
	_ = argv // status ignores leftovers, as cmd_job does
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	project := projectFlag
	if project == "" {
		project = binding.Project
	}
	fields := map[string]any{"project": project, "live": live, "history": history}
	if host != "" {
		fields["host"] = host
	}
	if job != "" {
		fields["job"] = job
	}
	if limitFound {
		if limit == "default" {
			fields["limit"] = "default"
		} else {
			n, perr := strconv.Atoi(strings.TrimSpace(limit))
			if perr != nil || n < 0 {
				return die("fab: --limit needs a nonnegative whole number")
			}
			fields["limit"] = n
		}
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "status.read", Fields: fields}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	if job != "" {
		doc, ok := need(reply, "job")
		if !ok {
			return die("fab: status.read reply carried no job")
		}
		printExitRow(doc)
		return 0
	}
	if asJSON {
		fmt.Println(pyJSON(pyOrdered{
			{"v", 1}, {"now", reply["now"]}, {"scope", reply["scope"]}, {"executors", reply["executors"]},
			{"queued", reply["queued"]}, {"caller_waits", reply["caller_waits"]}, {"shares", reply["shares"]},
			{"sizes", reply["sizes"]},
		}, 0))
		return 0
	}
	return printStatus(reply, host != "")
}

// printExitRow is the old `--job` machine read: "<id> exit=<code>". A run
// with no exit record yet prints its state word instead of a number.
func printExitRow(v any) {
	doc, _ := v.(map[string]any)
	if code, ok := fabd.NumIntOK(doc["exit_code"]); ok {
		fmt.Printf("%s exit=%d\n", fabd.PyStr(doc["job_id"]), code)
		return
	}
	if fabd.RunnerDialect() {
		fmt.Println(fabd.RunnerRow(doc))
		return
	}
	fmt.Printf("%s %s\n", fabd.PyStr(doc["job_id"]), fabd.PyStr(doc["state"]))
}

// exitSortKey orders by_exit keys the way the old `sort -n` did: numeric
// when the key is a code, lexical for anything else.
func exitSortKey(key string) string {
	if n, err := strconv.Atoi(key); err == nil {
		return fmt.Sprintf("%012d", n)
	}
	return "\x7f" + key
}

// exitWord renders a finished row's tail: "exit=N" when the record has a
// code, the lower state word when it does not (a cancel without one).
func exitWord(row map[string]any) string {
	if code, ok := fabd.NumIntOK(row["exit_code"]); ok {
		return "exit=" + strconv.FormatInt(code, 10)
	}
	return strings.ToLower(fabd.PyStr(row["state"]))
}

// exitNote is the same read for `fab tail`'s stderr line: "exit 5" as the
// old heredoc printed it, the state word when there is no code.
func exitNote(row map[string]any) string {
	if code, ok := fabd.NumIntOK(row["exit_code"]); ok {
		return "exit " + strconv.FormatInt(code, 10)
	}
	return strings.ToLower(fabd.PyStr(row["state"]))
}

func printStatus(reply map[string]any, singleHost bool) int {
	executors, ok := need(reply, "executors")
	if !ok {
		return die("fab: status.read reply carried no executors")
	}
	for _, exAny := range executors.([]any) {
		ex, _ := exAny.(map[string]any)
		nodes, _ := ex["nodes"].([]any)
		for _, nodeAny := range nodes {
			node, _ := nodeAny.(map[string]any)
			if !singleHost {
				fmt.Printf("== %s ==\n", fabd.PyStr(node["node"]))
			}
			fin, _ := node["finished"].(map[string]any)
			total := fabd.NumInt(fin["total"])
			byExit, _ := fin["by_exit"].(map[string]any)
			keys := make([]string, 0, len(byExit))
			for key := range byExit {
				keys = append(keys, key)
			}
			sort.Slice(keys, func(i, j int) bool { return exitSortKey(keys[i]) < exitSortKey(keys[j]) })
			parts := make([]string, 0, len(keys))
			for _, key := range keys {
				parts = append(parts, fmt.Sprintf("exit=%s:%d", key, fabd.NumInt(byExit[key])))
			}
			// The old rollup verbatim: "(none)" for an empty census, the
			// --history pointer whenever any run finished.
			joined := strings.Join(parts, ", ")
			if joined == "" {
				joined = "none"
			}
			suffix := ""
			if total > 0 {
				suffix = ", --history for every row"
			}
			fmt.Printf("finished: %d runs (%s)%s\n", total, joined, suffix)
			for _, rowAny := range node["rows"].([]any) {
				row, _ := rowAny.(map[string]any)
				fmt.Printf("%s %s\n", fabd.PyStr(row["job_id"]), exitWord(row))
			}
			if fabd.Truthy(fin["truncated"]) {
				fmt.Printf("… %d more finished runs — --history for all, --limit N for the newest N\n",
					total-fabd.NumInt(fin["limit"]))
			}
			inflight, _ := node["inflight"].([]any)
			fmt.Println()
			fmt.Println("IN FLIGHT (priority / phase / reason):")
			for _, rowAny := range inflight {
				row, _ := rowAny.(map[string]any)
				detail := ""
				if fabd.Truthy(row["phase"]) {
					detail = " " + fabd.PyStr(row["phase"])
				}
				if fabd.Truthy(row["reason"]) {
					detail += " (" + fabd.PyStr(row["reason"]) + ")"
				}
				cores := ""
				if fabd.Truthy(row["grant"]) {
					cores = fmt.Sprintf(", %d/%d cores", fabd.NumInt(row["grant"]), max(1, fabd.NumInt(row["cpu_millicores"])/1000))
				}
				fmt.Printf("  %-16s %s%s — %s, %ds%s\n", fabd.PyStr(row["state"]), fabd.PyStr(row["job_id"]),
					detail, fabd.ServedBy(row), fabd.NumInt(row["age_s"]), cores)
			}
		}
	}
	for _, line := range append(fabd.ShareLines(reply), fabd.SizeLines(reply)...) {
		fmt.Println(line)
	}
	queued, _ := reply["queued"].([]any)
	if len(queued) > 0 {
		fmt.Println("QUEUED")
		if line := fabd.CallerWaitsLine(reply); line != "" {
			fmt.Println(line)
		}
		for _, rowAny := range queued {
			row, _ := rowAny.(map[string]any)
			reason := fabd.QueueSummary(row)
			fmt.Printf("  seq %-6s %s %s %d cores waited %ds %s %s\n", pyNum(row["seq"]),
				fabd.PyStr(row["job_id"]), fabd.PyStr(row["kind"]), fabd.NumInt(row["cpu_millicores"])/1000,
				fabd.NumInt(row["waited_s"]), reason, fabd.ServedBy(row))
		}
	}
	return 0
}

// ------------------------------------------------------------- tail

// printLogFrom pages job.log like PrintLog but from a byte offset and
// returns where it stopped, so a follow can resume. When the run finished
// between reads the live offset can sit past the stored tail's start: the
// reply's total/stored pair places the same bytes inside the stored file.
func printLogFrom(binding *fabd.Binding, project, jobID string, offset int64, out io.Writer) (int64, error) {
	adjusted := false
	for {
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": offset, "limit": 1 << 20,
		}}, "")
		if err != nil {
			return offset, err
		}
		data, err := fabd.B64Decode(fabd.Str(reply["text"]))
		if err != nil {
			return offset, fmt.Errorf("fabd job.log page is not base64: %v", err)
		}
		if len(data) > 0 {
			if _, err := out.Write(data); err != nil {
				return offset, err
			}
		}
		if !adjusted && len(data) == 0 && offset > 0 {
			if total, ok := fabd.NumIntOK(reply["total"]); ok {
				if stored, ok := fabd.NumIntOK(reply["stored"]); ok && offset > stored {
					offset = offset - (total - stored)
					if offset < 0 {
						offset = 0
					}
					adjusted = true
					continue
				}
			}
		}
		next, ok := reply["next"]
		if !ok {
			return offset, fmt.Errorf("fabd job.log page carried no next")
		}
		offset = fabd.NumInt(next)
		if fabd.Truthy(reply["eof"]) || len(data) == 0 {
			return offset, nil
		}
	}
}

const nodeLogUsage = "usage: fab job log JOB --offset N [--bytes M] | fab job log JOB --size"

// printNodeLog is client.py's _print_node_log: `fab job log JOB --offset N [--bytes M]` writes the log file on the
// job's node, raw, from byte N to N+M or its end, paged by fabd (read.page_bytes a page). A finished job's stored log
// is only its last log.tail_bytes; the node's file is whole. `--size` prints the file's bytes.
func printNodeLog(b *fabd.Binding, project, jobID, offsetArg, countArg string, hasCount, sizeOnly bool, out io.Writer) int {
	var offset int64
	if offsetArg != "" {
		n, err := strconv.ParseInt(strings.TrimSpace(offsetArg), 10, 64)
		if err != nil {
			return die(nodeLogUsage)
		}
		offset = n
	}
	want := int64(-1) // -1: to the end
	if hasCount {
		n, err := strconv.ParseInt(strings.TrimSpace(countArg), 10, 64)
		if err != nil || n < 0 {
			return die(nodeLogUsage)
		}
		want = n
	}
	if offset < 0 || (sizeOnly && hasCount) {
		return die(nodeLogUsage)
	}
	call := func(fields map[string]any) (map[string]any, error) {
		fields["project"], fields["job"], fields["node"] = project, jobID, true
		return fabd.CallRetrying(b, proto.Request{Op: "job.log", Fields: fields}, "")
	}
	if sizeOnly {
		reply, err := call(map[string]any{"offset": 0, "limit": 0})
		if err != nil {
			return classifyJobErr(err)
		}
		size, ok := fabd.NumIntOK(reply["size"])
		if !ok {
			errf("%s has no node yet, so no log to size", jobID)
			return fabd.ExitUnknown
		}
		fmt.Fprintln(out, size)
		return 0
	}
	for want != 0 {
		fields := map[string]any{"offset": offset}
		if want > 0 {
			fields["limit"] = want
		}
		reply, err := call(fields)
		if err != nil {
			return classifyJobErr(err)
		}
		data, err := fabd.B64Decode(fabd.Str(reply["text"]))
		if err != nil {
			return die(fmt.Sprintf("fabd job.log page is not base64: %v", err))
		}
		if len(data) > 0 {
			if _, err := out.Write(data); err != nil {
				return die(err.Error())
			}
		}
		next, ok := reply["next"]
		if !ok {
			return die("fabd job.log page carried no next")
		}
		offset = fabd.NumInt(next)
		if want > 0 {
			want -= int64(len(data))
		}
		if fabd.Truthy(reply["eof"]) || len(data) == 0 {
			break
		}
	}
	return 0
}

// waitOnce is one job.wait: the follow loop's step, unbundled so a tail can
// interleave log pages between waits. seen starts nil, like follow().
func waitOnce(b *fabd.Binding, project, jobID string, seen any) (map[string]any, any, error) {
	reply, err := fabd.CallFollowing(b, proto.Request{Op: "job.wait", Fields: map[string]any{
		"project": project, "job": jobID, "seen_revision": seen, "timeout_ms": fabd.TailWaitMS(b),
	}})
	if err != nil {
		return nil, seen, err
	}
	job, ok := reply["job"].(map[string]any)
	if !ok {
		return nil, seen, fmt.Errorf("fabd job.wait reply carried no job object")
	}
	return job, job["revision"], nil
}

// lastLines writes the log's last n lines, read backwards in pages, for a tail whose one reply would not fit a frame.
// The same bytes as job.log's own `lines`: a line ends at its newline, and the log's last byte ends none before it.
func lastLines(b *fabd.Binding, project, jobID string, n int, out io.Writer) error {
	page := func(offset, limit int64) (map[string]any, []byte, error) {
		reply, err := fabd.CallRetrying(b, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": offset, "limit": limit,
		}}, "")
		if err != nil {
			return nil, nil, err
		}
		data, err := fabd.B64Decode(fabd.Str(reply["text"]))
		if err != nil {
			return nil, nil, fmt.Errorf("fabd job.log page is not base64: %v", err)
		}
		return reply, data, nil
	}
	reply, _, err := page(0, 0)
	if err != nil {
		return err
	}
	total, ok := fabd.NumIntOK(reply["total"])
	if !ok {
		return fmt.Errorf("fabd job.log page carried no total")
	}
	var pages [][]byte // the newest first
	for end, seen := total, 0; end > 0 && seen < n; {
		start := max(0, end-1<<20)
		var data []byte
		for start+int64(len(data)) < end { // fabd's own page may be smaller than asked
			_, more, err := page(start+int64(len(data)), end-start-int64(len(data)))
			if err != nil {
				return err
			}
			if len(more) == 0 {
				return fmt.Errorf("fabd job.log ended at byte %d of %d", start+int64(len(data)), total)
			}
			data = append(data, more...)
		}
		for i := len(data) - 1; i >= 0; i-- {
			if data[i] != '\n' || start+int64(i) == total-1 {
				continue
			}
			if seen++; seen == n {
				data = data[i+1:]
				break
			}
		}
		pages, end = append(pages, data), start
	}
	for i := len(pages) - 1; i >= 0; i-- {
		if _, err := out.Write(pages[i]); err != nil {
			return err
		}
	}
	return nil
}

const logHelpText = `usage: fab log JOB [-n N] [--project P] [--client-root DIR]
       fab logs JOB [-n N] [--project P] [--client-root DIR]
       fab tail [HOST] JOB [-n N] [--project P] [--client-root DIR]

All three names read the same authorized job.log. A finished job prints its
stored log and returns its exit status; a running job follows to completion.
With -n N, print the last N lines now and return 0. fab status lists job IDs.
To search a whole log: fab job log JOB --offset 0 | grep -n PATTERN
`

func cmdTail(argv []string) int {
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	projectFlag, _, argv, err := take(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	count, countFound, argv, err := take(argv, "-n")
	if err != nil {
		return die(err.Error())
	}
	_, argv = flag(argv, "-f") // a follow to the end is what a plain `fab tail` already does
	_, argv = flag(argv, "--follow")
	var args []string
	for _, arg := range argv {
		if !strings.HasPrefix(arg, "-") {
			args = append(args, arg)
		}
	}
	if len(args) == 0 {
		return die(strings.TrimSpace(logHelpText))
	}
	// Old shape `fab tail <host> <id>`: the run's node is the job's own, so
	// only the last positional — the run id — still carries meaning.
	id := args[len(args)-1]
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	project := projectFlag
	if project == "" {
		project = binding.Project
	}
	reply, err := fabd.CallFollowing(binding, proto.Request{Op: "job.get", Fields: map[string]any{
		"project": project, "job": id,
	}})
	if err != nil {
		return classifyJobErr(err)
	}
	doc, _ := reply["job"].(map[string]any)
	if doc == nil {
		return die("fab: job.get reply carried no job")
	}
	id = readAs(id, doc)
	state := fabd.PyStr(doc["state"])
	if countFound {
		n, perr := strconv.Atoi(strings.TrimSpace(count))
		if perr != nil {
			return die("fab: -n is not a number")
		}
		page, err := fabd.CallRetrying(binding, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": id, "lines": n,
		}}, "")
		var refused *fabd.Refused
		if errors.As(err, &refused) && refused.Code == "TOO_LARGE" {
			err = lastLines(binding, project, id, n, os.Stdout)
		}
		if err != nil {
			return classifyJobErr(err)
		}
		data, derr := fabd.B64Decode(fabd.Str(page["text"]))
		if derr != nil {
			return die("fab: job.log lines page is not base64")
		}
		os.Stdout.Write(data)
		switch {
		case fabd.Truthy(doc["terminal"]):
			errf("finished, %s", exitNote(doc))
		case state == "UNKNOWN":
			errf("%s has no exit record and no live run (UNKNOWN)", id)
		case state == "DISPATCHED" || state == "ACCEPTED":
			errf("%s", notStarted(id, state, fabd.Str(doc["node"])))
		default:
			errf("%s is still running (%s)", id, state)
		}
		return 0
	}
	if fabd.Truthy(doc["terminal"]) {
		if !fabd.Truthy(doc["log_bytes"]) && !fabd.Truthy(doc["log_ref"]) && !fabd.Truthy(doc["node"]) {
			errf("fab tail: no log for %s", id)
			return fabd.ExitRefused
		}
		if err := fabd.PrintLog(binding, project, id, os.Stdout); err != nil {
			return classifyJobErr(err)
		}
		return fabd.ExitFor(doc)
	}
	// A tail streams: page what exists, wait on the job's revision (the event
	// channel), page again — never a snapshot plus an end wait that withholds
	// the middle.
	offset, err := printLogFrom(binding, project, id, 0, os.Stdout)
	if err != nil {
		return classifyJobErr(err)
	}
	var seen any
	var final map[string]any
	// The waits share one job.wait.mux stream (fabd.FollowScope); the log pages between them stay calls of their own.
	waits, end := fabd.FollowScope(binding, project)
	defer end()
	for {
		doc, rev, werr := waitOnce(waits, project, id, seen)
		if werr != nil {
			return classifyJobErr(werr)
		}
		seen = rev
		if fabd.Truthy(doc["terminal"]) || fabd.PyStr(doc["state"]) == "UNKNOWN" {
			final = doc
			break
		}
		offset, err = printLogFrom(binding, project, id, offset, os.Stdout)
		if err != nil {
			return classifyJobErr(err)
		}
	}
	if _, err := printLogFrom(binding, project, id, offset, os.Stdout); err != nil {
		return classifyJobErr(err)
	}
	if fabd.PyStr(final["state"]) == "UNKNOWN" {
		errf("%s ended without an exit record", id)
		return 3
	}
	errf("finished, %s", exitNote(final))
	return fabd.ExitFor(final)
}

// ------------------------------------------------------------- capacity

func cmdCapacity(argv []string) int {
	asJSON, argv := flag(argv, "--json")
	compact, argv := flag(argv, "--meter")
	check, argv := flag(argv, "--check")
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	projectFlag, _, argv, err := take(argv, "--project")
	if err != nil {
		return die(err.Error())
	}
	var hosts []string
	for _, arg := range argv {
		if !strings.HasPrefix(arg, "-") {
			hosts = append(hosts, arg)
		}
	}
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	project := projectFlag
	if project == "" {
		project = binding.Project
	}
	fields := map[string]any{"project": project}
	if len(hosts) > 0 {
		fields["host"] = hosts
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "capacity.read", Fields: fields}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	nodes, ok := need(reply, "nodes")
	if !ok {
		return die("fab: capacity.read reply carried no nodes")
	}
	meter, _ := reply["meter"].(map[string]any)
	checked := meterExit(meter, check)
	if asJSON {
		out := pyOrdered{
			{"v", 1}, {"now", reply["now"]}, {"scope", reply["scope"]}, {"fabd", reply["fabd"]},
			{"nodes", nodes}, {"queued", reply["queued"]}, {"shares", reply["shares"]}, {"sizes", reply["sizes"]}, {"meter", reply["meter"]},
		}
		// Every other field fabd's reply carries follows, in name order (absent or null ones stay out). queued lists
		// only the jobs this binding may read, and the binding follows the caller's directory; placement,
		// pin_waiting and hard_pinned count every project's waiting jobs, whoever asks. A reader that kept only the
		// listed rows read its own project's queue as the fleet's.
		named := map[string]bool{"ok": true}
		for _, kv := range out {
			named[kv[0].(string)] = true
		}
		var rest []string
		for k, v := range reply {
			if !named[k] && v != nil {
				rest = append(rest, k)
			}
		}
		sort.Strings(rest)
		for _, k := range rest {
			out = append(out, [2]any{k, reply[k]})
		}
		fmt.Println(pyJSON(out, 0))
		return checked
	}
	identity, _ := reply["fabd"].(map[string]any)
	release, _ := identity["release_commit"].(string)
	digest, _ := identity["policy_digest"].(string)
	if release == "" {
		release = "UNKNOWN"
	}
	if digest == "" {
		digest = "UNKNOWN"
	}
	fmt.Printf("fabd release %s policy %s\n", release, digest)
	if note, _ := identity["live_note"].(string); note != "" {
		fmt.Println(note)
	}
	if compact {
		lines, _ := meter["lines"].([]any)
		if len(lines) == 0 {
			fmt.Println("RESOURCE METER UNKNOWN: server has no measurements")
		}
		for _, line := range lines {
			fmt.Println(fabd.PyStr(line))
		}
		return checked
	}
	fmt.Printf("%-10s %-11s %-11s %-15s %-21s %s\n",
		"NODE", "STATE", "FREE-CORES", "CPU-SOURCE", "RUNNING", "QUEUED")
	// The one legend line: RUNNING's two numbers were read as a cap (naive r10 task 5).
	fmt.Println(capacityLegend)
	queued, _ := reply["queued"].([]any)
	for _, nodeAny := range nodes.([]any) {
		node, _ := nodeAny.(map[string]any)
		state := fabd.PyStr(node["state"])
		freeCores := "-"
		if state != "MAINT" && state != "EXCLUDED" {
			free, _ := node["free"].(map[string]any)
			freeCores = pyNum(free["cores"])
		}
		running, _ := node["running"].(map[string]any)
		runCell := fmt.Sprintf("%d/%s", fabd.NumInt(running["jobs"]), pyNum(running["cores"]))
		source, _ := node["load_source"].(string)
		if source == "" {
			source = "?"
		} else if age, ok := fabd.NumIntOK(node["sample_age_s"]); ok {
			source += fmt.Sprintf("@%ds", age)
		}
		fmt.Printf("%-10s %-11s %-11s %-15s %-21s %s\n",
			fabd.PyStr(node["host"]), state, freeCores, source, runCell, "-")
		if note, _ := node["shut_note"].(string); note != "" {
			fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), note)
		}
		if fabd.Truthy(node["probe_pending"]) && state != "LATE" {
			fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), fabd.PyStr(node["probe_pending_reason"]))
		}
		if unread, _ := node["unread_reason"].(string); unread != "" {
			fmt.Printf("  %s CPU unread: %s\n", fabd.PyStr(node["host"]), unread)
		}
		off, _ := node["off"].(string)
		switch {
		case off != "":
			fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), off)
		case fabd.Truthy(node["held"]):
			fmt.Printf("  %s held (booked or excluded)\n", fabd.PyStr(node["host"]))
		case state == "UNREACHABLE":
			fmt.Printf("  %s unreachable: %s\n", fabd.PyStr(node["host"]), fabd.PyStr(node["probe_error"]))
		case state == "NO_ANSWER":
			fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), fabd.PyStr(node["probe_error"]))
		default:
			if state == "LATE" {
				fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), fabd.PyStr(node["probe_error"]))
			}
			probe, _ := node["probe"].(map[string]any)
			if probe == nil {
				break
			}
			fmt.Printf("  %s probe%s\n", fabd.PyStr(node["host"]), probeFigures(probe))
		}
		ceiling := ""
		if claim := pyNum(node["claim_cores"]); node["claim_cores"] != nil && claim != pyNum(node["budget_cores"]) {
			ceiling = " claim=" + claim
			if fabd.Truthy(node["quiet_cores"]) && claim == pyNum(node["quiet_cores"]) {
				ceiling += " (quiet_cores)"
			}
		}
		fmt.Printf("  %s reserve=%s budget=%s%s\n", fabd.PyStr(node["host"]),
			pyNum(node["reserve_cores"]), pyNum(node["budget_cores"]), ceiling)
		if speed, _ := node["measured_speed"].(map[string]any); len(speed) > 0 {
			fmt.Printf("  %s speed declared=%s measured=%s (factor %s over %s comparisons, weight %s)\n", fabd.PyStr(node["host"]),
				pyNum(speed["declared"]), pyNum(speed["speed"]), pyNum(speed["factor"]), pyNum(speed["comparisons"]), pyNum(speed["weight"]))
		}
		if gb := fabd.NumInt(node["booked_mem_gb"]); gb > 0 {
			fmt.Printf("  %s booked mem=%dGB holder=%s (free memory counts at most RAM less it)\n", fabd.PyStr(node["host"]), gb, fabd.PyStr(node["booked_mem_holder"]))
		}
		if n := fabd.NumInt(node["wanted_cores"]); n > 0 {
			fmt.Printf("  %s wanted=%d cores (fab want: no new fab job takes them)\n", fabd.PyStr(node["host"]), n)
		}
		if holds, _ := node["research_holds"].(map[string]any); len(holds) > 0 {
			names := make([]string, 0, len(holds))
			for name := range holds {
				names = append(names, name)
			}
			sort.Strings(names)
			for _, name := range names {
				fmt.Printf("  %s research=%s cores (%s cpu.max holding a live unit: no new fab job takes them)\n",
					fabd.PyStr(node["host"]), pyNum(holds[name]), name)
			}
		}
		if fabd.Truthy(node["reboot"]) {
			fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), fabd.PyStr(node["reboot"]))
		}
		if gc, _ := node["gc"].(map[string]any); fabd.Truthy(gc["last_gc_line"]) {
			fmt.Printf("  %s %s\n", fabd.PyStr(node["host"]), fabd.PyStr(gc["last_gc_line"]))
		}
		if _, ok := node["gc"].(map[string]any); ok {
			for _, line := range fabd.GcClassLines(node) {
				fmt.Println(line)
			}
		}
	}
	for _, line := range append(fabd.ShareLines(reply), fabd.SizeLines(reply)...) {
		fmt.Println(line)
	}
	// The meter owns units, coverage and its bar on the server; both clients print that same projection.
	if meter, ok := reply["meter"].(map[string]any); ok {
		if lines, ok := meter["lines"].([]any); ok {
			for _, line := range lines {
				fmt.Println(fabd.PyStr(line))
			}
		}
	}
	if len(queued) > 0 {
		fmt.Println("QUEUED")
		if line := fabd.CallerWaitsLine(reply); line != "" {
			fmt.Println(line)
		}
		for _, rowAny := range queued {
			row, _ := rowAny.(map[string]any)
			reason := fabd.QueueSummary(row)
			fmt.Printf("  queued seq %-6s %s %s cores waited %ss %s\n", pyNum(row["seq"]),
				fabd.PyStr(row["job_id"]), pyNum(row["cores"]), pyNum(row["waited_s"]), reason)
		}
	}
	return checked
}

// meterExit never turns absent or insufficient measurements into a green check.
func meterExit(meter map[string]any, check bool) int {
	if !check {
		return 0
	}
	switch meter["state"] {
	case "RED":
		return 2
	case "OK":
		return 0
	default:
		return 3
	}
}

// capacityLegend says what each column of `fab capacity` counts, under its header.
const capacityLegend = "(RUNNING jobs/cores: jobs and held cores; FREE-CORES: core headroom, not an admission promise; " +
	"CPU-SOURCE: CPU sample source @age, ? unknown; " +
	"QUEUED: jobs waiting for a node)"

// probeFigures is what a node's probe read, each figure by its name, then the ones it did not read in words: a missing or
// negative figure is no number. live_jobs is a figure only some probes carry, so its absence is not told.
func probeFigures(probe map[string]any) string {
	read, unread := "", []string{}
	for _, f := range []struct{ key, name, unit, words string }{
		{"load", "load", "", "load"}, {"mem_mb", "mem", "MB", "memory"}, {"disk_mb", "disk", "MB", "disk"},
		{"live_jobs", "live", "", ""}, {"stale_s", "age", "s", ""},
	} {
		said := pyNum(probe[f.key])
		if age, err := strconv.ParseFloat(said, 64); err == nil && f.key == "stale_s" {
			said = fmt.Sprintf("%.0f", age)
		}
		if !strings.HasPrefix(said, "-") {
			if f.key != "stale_s" || fabd.Truthy(probe[f.key]) {
				read += " " + f.name + "=" + said + f.unit
			}
		} else if f.words != "" {
			unread = append(unread, f.words)
		}
	}
	if len(unread) == 0 {
		return read
	}
	if read != "" {
		read += ";"
	}
	return read + " not measured yet: " + strings.Join(unread, ", ")
}

// pyNum prints a decoded JSON number the way %-style verbs want it:
// integers bare, fractions shortest-form, an absent probe field "-".
func pyNum(v any) string {
	if v == nil {
		return "-"
	}
	switch t := v.(type) {
	case json.Number:
		if i, err := t.Int64(); err == nil {
			return strconv.FormatInt(i, 10)
		}
		if f, err := t.Float64(); err == nil {
			return strconv.FormatFloat(f, 'g', -1, 64)
		}
	case float64:
		if t == math.Trunc(t) {
			return strconv.FormatInt(int64(t), 10)
		}
		return strconv.FormatFloat(t, 'g', -1, 64)
	}
	return fabd.PyStr(v)
}

// notStarted is a job that has not begun to run, in the words fabd's resize refusal uses for the same state: a log that said
// "still running (DISPATCHED)" while resize refused NOT_RUNNING read as two answers to one question (fleet/naive-r8 task 15).
func notStarted(id, state, node string) string {
	if state == "DISPATCHED" {
		return fmt.Sprintf("%s is not running yet (DISPATCHED to %s: fabd is starting it there); `fab job get %s` says RUNNING once it runs", id, node, id)
	}
	return fmt.Sprintf("%s is not running yet (ACCEPTED: waiting for a node); `fab job get %s` says RUNNING once it runs", id, id)
}
