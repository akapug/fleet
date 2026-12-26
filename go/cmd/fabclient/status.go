package main

import (
	"cmp"
	"encoding/json"
	"fmt"
	"maps"
	"math"
	"os"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/go/fabclient"
)

const statusUsage = "usage: fab status [HOST] [JOB] [--job ID] [--live] [--history | --limit [N]] [--json] [--project P] [--client-root DIR]\n" +
	"       fab status --waits [--window-min M] [--until EPOCH|RFC3339] [--project P] [--json] [--client-root DIR]\n" +
	"       fab status --pass-overs [--job ID] [--window-min M] [--project P] [--json] [--client-root DIR]\n" +
	"fab status: the jobs fabd holds for this project, the nodes they run on, and each project's share of the pool.\n" +
	"fab status --waits: every job you may read submitted in the last M minutes (fabd's read.waits_window_s by default), with\n" +
	"its submitted, started and finished times, priority, submitter and node, and its queue wait p50/p95 by priority.\n" +
	"fab status --pass-overs: why jobs waited since fabd started: the minutes each placement rule kept jobs off each node.\n"

func cmdStatus(args []string) int {
	var clientRoot, project, host, job, windowMin, until string
	var waits, passOvers, asJSON, live, history, windowFound, untilFound, limitFound, limitDefault bool
	var limitPtr *int

	if done, code := parseCLIFlags(args, cliFlagSpec{
		usage:    statusUsage,
		errUsage: statusUsage,
		bools: map[string]*bool{
			"--waits":      &waits,
			"--pass-overs": &passOvers,
			"--json":       &asJSON,
			"--live":       &live,
			"--history":    &history,
		},
		strs: map[string]*string{
			"--client-root": &clientRoot,
			"--project":     &project,
			"--job":         &job,
			"--window-min":  &windowMin,
			"--until":       &until,
		},
		seen: map[string]*bool{
			"--window-min": &windowFound,
			"--until":      &untilFound,
		},
		custom: func(name, eqVal string, hasEq bool, argv []string, i *int) (bool, int) {
			if name != "--limit" {
				return false, 0
			}
			limitFound = true
			if !hasEq && (*i+1 == len(argv) || argv[*i+1] == "-h" || strings.HasPrefix(argv[*i+1], "--")) {
				limitPtr, limitDefault = nil, true
				return true, 0
			}
			raw := eqVal
			if !hasEq {
				*i++
				raw = argv[*i]
			}
			n, perr := strconv.Atoi(strings.TrimSpace(raw))
			if perr != nil || n < 0 {
				fmt.Fprintln(os.Stderr, "fab: --limit needs a nonnegative whole number")
				return true, 1
			}
			limitPtr, limitDefault = &n, false
			return true, 0
		},
		onPos: func(a string) bool {
			if host == "" {
				host = a
			} else if job == "" {
				job = a
			} else {
				return false
			}
			return true
		},
	}); done {
		return code
	}
	if passOvers {
		if waits || host != "" || live || history || limitFound || untilFound {
			fmt.Fprintln(os.Stderr, "fab status: --pass-overs takes only --job, --window-min, --project and --json")
			return 1
		}
		return cmdStatusPassOvers(clientRoot, project, job, windowMin, windowFound, asJSON)
	}
	if !waits {
		if windowFound || untilFound {
			fmt.Fprintln(os.Stderr, "fab status: --window-min and --until go with --waits")
			return 1
		}
		if history && limitFound {
			fmt.Fprintln(os.Stderr, "fab status: --history and --limit used together")
			return 1
		}
		return cmdStatusPlain(clientRoot, project, host, job, live, history, limitPtr, limitDefault, asJSON)
	}
	if host != "" || job != "" || live || history || limitFound {
		fmt.Fprintln(os.Stderr, "fab status: --waits does not take HOST, JOB, --job, --live, --history, or --limit")
		return 1
	}
	return cmdStatusWaits(clientRoot, project, windowMin, windowFound, until, untilFound, asJSON)
}

func cmdStatusPlain(clientRoot, project, host, job string, live, history bool, limit *int, limitDefault, asJSON bool) int {
	var b *fabclient.Binding
	var err error
	if job != "" {
		b, err = fabclient.BindForJob(clientRoot, project, job)
	} else {
		b, err = fabclient.Bind(clientRoot)
	}
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	reply, err := fabclient.StatusRead(b, fabclient.StatusOptions{
		Project:      project,
		Host:         host,
		Job:          job,
		Live:         live,
		History:      history,
		Limit:        limit,
		LimitDefault: limitDefault,
	})
	if err != nil {
		return exitForErr(err)
	}
	if job != "" {
		doc, ok := reply["job"]
		if !ok || doc == nil {
			fmt.Fprintln(os.Stderr, "fab: status.read reply carried no job")
			return 1
		}
		printExitRow(doc)
		return 0
	}
	if asJSON {
		if _, hasExec := reply["executors"]; hasExec {
			return printJSON(versionedReplyDoc(reply, "now", "scope", "executors", "queued", "caller_waits", "shares", "sizes"))
		}
		return printJSON(versionedReplyDoc(reply))
	}
	return printStatusText(reply, host != "")
}

func cmdStatusWaits(clientRoot, project, windowMin string, windowFound bool, until string, untilFound, asJSON bool) int {
	fields := map[string]any{"waits": true}
	if project != "" {
		fields["project"] = project
	}
	if windowFound && !windowSeconds(fields, windowMin) {
		return 1
	}
	if untilFound {
		at, err := strconv.ParseInt(strings.TrimSpace(until), 10, 64)
		if err != nil {
			stamp, perr := time.Parse(time.RFC3339, strings.TrimSpace(until))
			if perr != nil {
				fmt.Fprintln(os.Stderr, "fab status: --until needs epoch seconds or an RFC 3339 time (2026-12-08T17:00:00Z)")
				return 1
			}
			at = stamp.Unix()
		}
		fields["until"] = at
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	reply, err := fabclient.CallRetrying(b, fabclient.Request{Op: "status.read", Fields: fields}, "")
	if err != nil {
		return exitForErr(err)
	}
	doc, ok := reply["waits"].(map[string]any)
	if !ok {
		fmt.Fprintln(os.Stderr, "fab status --waits: this fabd's status.read carried no waits; it predates the read (queue_waits)")
		return 1
	}
	if held, cut := fabclient.NumIntOK(doc["held_since"]); cut {
		fmt.Fprintf(os.Stderr, "fab status --waits: cut: fabd's record lists finished jobs submitted since %s, and this window starts at %s\n",
			dayClockZ(held+1), dayClockZ(fabclient.NumInt(doc["since"])))
	}
	if asJSON {
		return printJSON(map[string]any{"v": 1, "now": reply["now"], "scope": reply["scope"], "waits": doc})
	}
	rows, _ := doc["rows"].([]any)
	fmt.Printf("fab status --waits: %s .. %s, %d jobs by submit time (scope %s); wait = started - submitted\n",
		clockZ(doc["since"]), clockZ(doc["until"]), len(rows), fabclient.Str(reply["scope"]))
	summary, _ := doc["summary"].(map[string]any)
	for _, name := range slices.Sorted(maps.Keys(summary)) {
		slot, _ := summary[name].(map[string]any)
		line := fmt.Sprintf("  %-10s jobs=%d started=%d p50=%s p95=%s max=%s unstarted=%d", name,
			fabclient.NumInt(slot["jobs"]), fabclient.NumInt(slot["started"]), seconds(slot["wait_p50_s"]),
			seconds(slot["wait_p95_s"]), seconds(slot["wait_max_s"]), fabclient.NumInt(slot["unstarted"]))
		if fabclient.NumInt(slot["unstarted"]) > 0 {
			line += " (oldest " + seconds(slot["unstarted_oldest_s"]) + ")"
		}
		fmt.Println(line)
	}
	printKindUse(doc["by_kind"])
	printOutsideView(doc["outside_view"])
	for _, rowAny := range rows {
		row, _ := rowAny.(map[string]any)
		started := row["started_at"]
		if started == nil {
			started = row["admitted_at"]
		}
		fmt.Printf("  %s %-10s %-5s %-9s %-8s submitted=%s started=%s finished=%s wait=%s serves=%s\n",
			fabclient.Str(row["job_id"]), fabclient.Str(row["priority"]), dash(row["kind"]), fabclient.Str(row["state"]),
			dash(row["node"]), clockZ(row["submitted_at"]), clockZ(started), clockZ(row["finished_at"]), seconds(row["wait_s"]),
			fabclient.ServedBy(row))
	}
	return 0
}

// windowSeconds puts --window-min into the request as window_s, or says why it cannot.
func windowSeconds(fields map[string]any, windowMin string) bool {
	minutes, err := strconv.ParseFloat(strings.TrimSpace(windowMin), 64)
	secs := math.Round(minutes * 60)
	if err != nil || minutes <= 0 || math.IsInf(minutes, 0) || math.IsNaN(minutes) || secs < 1 || secs >= math.MaxInt64 {
		fmt.Fprintln(os.Stderr, "fab status: --window-min needs a positive number of minutes, at least one second and within an int64 of seconds")
		return false
	}
	fields["window_s"] = int64(secs)
	return true
}

// cmdStatusPassOvers prints fabd's placement pass-over table (status.read pass_overs): one line a rule and node, the
// longest waits first, or one job's own stretches.
func cmdStatusPassOvers(clientRoot, project, job, windowMin string, windowFound, asJSON bool) int {
	fields := map[string]any{"pass_overs": true}
	if project != "" {
		fields["project"] = project
	}
	if windowFound && !windowSeconds(fields, windowMin) {
		return 1
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	reply, err := fabclient.CallRetrying(b, fabclient.Request{Op: "status.read", Fields: fields}, "")
	if err != nil {
		return exitForErr(err)
	}
	doc, ok := reply["pass_overs"].(map[string]any)
	if !ok {
		fmt.Fprintln(os.Stderr, "fab status --pass-overs: this fabd's status.read carried no pass-overs")
		return 1
	}
	rows, _ := doc["rows"].([]any)
	if job != "" {
		rows = slices.DeleteFunc(rows, func(v any) bool { r, _ := v.(map[string]any); return fabclient.Str(r["job"]) != job })
		doc = map[string]any{"rows": rows}
	}
	if asJSON {
		return printJSON(map[string]any{"v": 1, "now": reply["now"], "window_s": reply["window_s"], "scope": reply["scope"], "pass_overs": doc})
	}
	type line struct {
		rule, node string
		minutes    float64
		jobs       map[string]bool
	}
	by := map[[2]string]*line{}
	for _, rowAny := range rows {
		row, _ := rowAny.(map[string]any)
		at := [2]string{fabclient.Str(row["rule"]), dash(row["host"])}
		if by[at] == nil {
			by[at] = &line{rule: at[0], node: at[1], jobs: map[string]bool{}}
		}
		by[at].minutes += float64(fabclient.NumInt(row["last_ms"])-fabclient.NumInt(row["first_ms"])) / 60000
		by[at].jobs[fabclient.Str(row["job"])] = true
	}
	lines := slices.SortedFunc(maps.Values(by), func(a, b *line) int {
		return cmp.Or(cmp.Compare(b.minutes, a.minutes), strings.Compare(a.rule+a.node, b.rule+b.node))
	})
	fmt.Printf("fab status --pass-overs: %d stretches of waiting in the last %d s (scope %s); a job waits on several nodes at once\n",
		len(rows), fabclient.NumInt(reply["window_s"]), fabclient.Str(reply["scope"]))
	for _, l := range lines {
		fmt.Printf("  %7.1f min  %-28s %-10s %d jobs\n", l.minutes, l.rule, l.node, len(l.jobs))
	}
	return 0
}

func printExitRow(v any) {
	doc, _ := v.(map[string]any)
	if code, ok := fabclient.NumIntOK(doc["exit_code"]); ok {
		fmt.Printf("%s exit=%d\n", fabclient.PyStr(doc["job_id"]), code)
		return
	}
	if os.Getenv("FABD_DIALECT") == "runner" {
		fmt.Println(runnerStatusRow(doc))
		return
	}
	fmt.Printf("%s %s\n", fabclient.PyStr(doc["job_id"]), fabclient.PyStr(doc["state"]))
}

var runnerStatusLabel = map[string]string{
	"ACCEPTED":         "QUEUED-SLOT",
	"DISPATCHED":       "QUEUED-SLOT",
	"RUNNING":          "RUNNING",
	"CANCEL_REQUESTED": "RUNNING",
	"UNKNOWN":          "UNKNOWN",
}

func runnerStatusRow(doc map[string]any) string {
	state := fabclient.PyStr(doc["state"])
	label, ok := runnerStatusLabel[state]
	if !ok {
		label = state
	}
	reason := strings.ToLower(state)
	if r, ok := doc["reason"]; ok && fabclient.Truthy(r) {
		reason = fabclient.PyStr(r)
	}
	if state == "CANCEL_REQUESTED" {
		if r, ok := doc["reason"]; ok && fabclient.Truthy(r) {
			reason = "CANCELLING: " + fabclient.PyStr(r)
		} else {
			reason = "CANCELLING"
		}
	}
	if state == "ACCEPTED" {
		reason = fabclient.QueueSummary(doc)
	}
	prio := "-"
	if p := doc["priority"]; fabclient.Truthy(p) {
		prio = fabclient.PyStr(p)
	}
	return fmt.Sprintf("%s priority=%s %s (pgid 0) \u2014 %s", label, prio, fabclient.PyStr(doc["job_id"]), reason)
}

func exitSortKey(key string) string {
	if n, err := strconv.Atoi(key); err == nil {
		return fmt.Sprintf("%012d", n)
	}
	return "\x7f" + key
}

func statusExitWord(row map[string]any) string {
	if code, ok := fabclient.NumIntOK(row["exit_code"]); ok {
		return "exit=" + strconv.FormatInt(code, 10)
	}
	return strings.ToLower(fabclient.PyStr(row["state"]))
}

func printStatusText(reply map[string]any, singleHost bool) int {
	executors, hasExec := reply["executors"].([]any)
	if !hasExec {
		if reply["domain_id"] != nil || reply["live_jobs"] != nil {
			fmt.Printf("fab status: domain=%s nodes=%d/%d jobs=%d live=%d bookings=%d holds=%d\n",
				fabclient.Str(reply["domain_id"]), fabclient.NumInt(reply["online_nodes"]),
				fabclient.NumInt(reply["total_nodes"]), fabclient.NumInt(reply["total_jobs"]),
				fabclient.NumInt(reply["live_jobs"]), fabclient.NumInt(reply["active_bookings"]),
				fabclient.NumInt(reply["active_holds"]))
			return 0
		}
		fmt.Fprintln(os.Stderr, "fab: status.read reply carried no executors")
		return 1
	}
	for _, exAny := range executors {
		ex, _ := exAny.(map[string]any)
		nodes, _ := ex["nodes"].([]any)
		for _, nodeAny := range nodes {
			node, _ := nodeAny.(map[string]any)
			if !singleHost {
				fmt.Printf("== %s ==\n", fabclient.PyStr(node["node"]))
			}
			fin, _ := node["finished"].(map[string]any)
			total := fabclient.NumInt(fin["total"])
			byExit, _ := fin["by_exit"].(map[string]any)
			keys := slices.Collect(maps.Keys(byExit))
			slices.SortFunc(keys, func(a, b string) int { return strings.Compare(exitSortKey(a), exitSortKey(b)) })
			parts := make([]string, 0, len(keys))
			for _, key := range keys {
				parts = append(parts, fmt.Sprintf("exit=%s:%d", key, fabclient.NumInt(byExit[key])))
			}
			joined := strings.Join(parts, ", ")
			if joined == "" {
				joined = "none"
			}
			suffix := ""
			if total > 0 {
				suffix = ", --history for every row"
			}
			fmt.Printf("finished: %d runs (%s)%s\n", total, joined, suffix)
			rows, _ := node["rows"].([]any)
			for _, rowAny := range rows {
				row, _ := rowAny.(map[string]any)
				fmt.Printf("%s %s\n", fabclient.PyStr(row["job_id"]), statusExitWord(row))
			}
			if fabclient.Truthy(fin["truncated"]) {
				fmt.Printf("… %d more finished runs — --history for all, --limit N for the newest N\n",
					total-fabclient.NumInt(fin["limit"]))
			}
			inflight, _ := node["inflight"].([]any)
			fmt.Println()
			fmt.Println("IN FLIGHT (priority / phase / reason):")
			for _, rowAny := range inflight {
				row, _ := rowAny.(map[string]any)
				detail := ""
				if fabclient.Truthy(row["phase"]) {
					detail = " " + fabclient.PyStr(row["phase"])
				}
				if fabclient.Truthy(row["reason"]) {
					detail += " (" + fabclient.PyStr(row["reason"]) + ")"
				}
				cores := ""
				if fabclient.Truthy(row["grant"]) {
					cores = fmt.Sprintf(", %d/%d cores", fabclient.NumInt(row["grant"]), max(1, fabclient.NumInt(row["cpu_millicores"])/1000))
				}
				fmt.Printf("  %-16s %s%s — %s, %ds%s\n", fabclient.PyStr(row["state"]), fabclient.PyStr(row["job_id"]),
					detail, fabclient.ServedBy(row), fabclient.NumInt(row["age_s"]), cores)
			}
		}
	}
	for _, line := range append(statusShareLines(reply), statusSizeLines(reply)...) {
		fmt.Println(line)
	}
	queued, _ := reply["queued"].([]any)
	if len(queued) > 0 {
		fmt.Println("QUEUED")
		if line := statusCallerWaitsLine(reply); line != "" {
			fmt.Println(line)
		}
		for _, rowAny := range queued {
			row, _ := rowAny.(map[string]any)
			reason := fabclient.QueueSummary(row)
			fmt.Printf("  seq %-6s %s %s %d cores waited %ds %s %s\n", capNum(row["seq"]),
				fabclient.PyStr(row["job_id"]), fabclient.PyStr(row["kind"]), fabclient.NumInt(row["cpu_millicores"])/1000,
				fabclient.NumInt(row["waited_s"]), reason, fabclient.ServedBy(row))
		}
	}
	return 0
}

func statusCallerWaitsLine(reply map[string]any) string {
	waits, _ := reply["caller_waits"].(map[string]any)
	if fabclient.NumInt(waits["jobs"]) == 0 {
		return ""
	}
	return fmt.Sprintf("CALLER-HELD %d queued job(s) wait on a --host pin or FAB_EXCLUDE_HOSTS; oldest %ds",
		fabclient.NumInt(waits["jobs"]), fabclient.NumInt(waits["oldest_s"]))
}

func statusShareLines(reply map[string]any) []string {
	shares, _ := reply["shares"].(map[string]any)
	projects, _ := shares["projects"].([]any)
	if len(projects) == 0 && !fabclient.Truthy(shares["alarm"]) {
		return nil
	}
	out := []string{fmt.Sprintf("SHARES of a %s-core pool (fab.shares weights; a project past fab.share_alarm_min %d min"+
		" while another holds over twice its share raises SHARE-ALARM)", statusGNum(shares["pool_cores"]), fabclient.NumInt(shares["alarm_min"]))}
	for _, rowAny := range projects {
		row, _ := rowAny.(map[string]any)
		oldest := "-"
		if row["oldest_wait_s"] != nil {
			oldest = fmt.Sprintf("%ds", fabclient.NumInt(row["oldest_wait_s"]))
		}
		out = append(out, fmt.Sprintf("  %-20s weight %d in use %s cores, waiting %s cores (%d jobs), oldest wait %s, share %s",
			fabclient.PyStr(row["name"]), fabclient.NumInt(row["weight"]), statusGNum(row["cores_in_use"]), statusGNum(row["cores_waiting"]),
			fabclient.NumInt(row["jobs_waiting"]), oldest, statusGNum(row["share_cores"])))
	}
	if fabclient.Truthy(shares["alarm"]) {
		out = append(out, fabclient.PyStr(shares["alarm"]))
	}
	return out
}

func statusSizeLines(reply map[string]any) []string {
	rows, _ := reply["sizes"].([]any)
	left, _ := reply["sizes_unmetered"].(map[string]any)
	if len(rows) == 0 && fabclient.NumInt(left["kinds"]) == 0 {
		return nil
	}
	out := []string{"SIZES (job kinds asking past fab.learn_factor times their use; fab.learn_clamp sizes them by it)"}
	for _, rowAny := range rows {
		row, _ := rowAny.(map[string]any)
		out = append(out, fmt.Sprintf("  %s: asks %d, used %s over %d runs: useful max %d (kind %s)", fabclient.PyStr(row["label"]),
			fabclient.NumInt(row["asks"]), statusGNum(row["used"]), fabclient.NumInt(row["runs"]), fabclient.NumInt(row["useful"]), fabclient.PyStr(row["kind"])))
	}
	if fabclient.NumInt(left["kinds"]) > 0 {
		text := strings.Join(pyStrSlice(left["why"]), "; ")
		if text == "" {
			text = "unmetered"
		}
		out = append(out, fmt.Sprintf("  %d kinds (%d runs) left out: unmetered (%s); "+
			"sized by use again after fab.learn_samples covered runs in a row",
			fabclient.NumInt(left["kinds"]), fabclient.NumInt(left["runs"]), text))
	}
	return out
}

func statusGNum(v any) string {
	f, _ := number(v)
	return strconv.FormatFloat(f, 'g', 6, 64)
}

func printJSON(v any) int {
	out, err := json.Marshal(v)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab: %v\n", err)
		return 1
	}
	fmt.Println(string(out))
	return 0
}

func versionedReplyDoc(reply map[string]any, keys ...string) map[string]any {
	doc := map[string]any{"v": 1}
	for _, k := range keys {
		doc[k] = reply[k]
	}
	for k, v := range reply {
		if k != "ok" {
			if _, exists := doc[k]; !exists {
				doc[k] = v
			}
		}
	}
	return doc
}

func pyStrSlice(v any) []string {
	list, _ := v.([]any)
	out := make([]string, 0, len(list))
	for _, item := range list {
		out = append(out, fabclient.PyStr(item))
	}
	return out
}

// number reads a reply's numeric field, integer or not; ok=false when absent or non-finite.
func number(v any) (float64, bool) {
	var f float64
	switch n := v.(type) {
	case interface{ Float64() (float64, error) }:
		var err error
		if f, err = n.Float64(); err != nil {
			return 0, false
		}
	case float64:
		f = n
	case int:
		return float64(n), true
	case int64:
		return float64(n), true
	default:
		return 0, false
	}
	if math.IsNaN(f) || math.IsInf(f, 0) {
		return 0, false
	}
	return f, true
}

// clockZ prints an epoch as its UTC clock time, "-" when absent or out of range.
func clockZ(v any) string {
	at, ok := number(v)
	if !ok || at <= 0 || at >= 0x1p63 {
		return "-"
	}
	return time.Unix(int64(at), 0).UTC().Format("15:04:05Z")
}

// dayClockZ prints an epoch second with its day, for a moment that may lie on another one.
func dayClockZ(at int64) string { return time.Unix(at, 0).UTC().Format(time.RFC3339) }

// seconds prints a duration in whole seconds ("14s"), "-" when absent.
func seconds(v any) string {
	s, ok := number(v)
	if !ok {
		return "-"
	}
	return strconv.FormatFloat(math.Round(s), 'f', 0, 64) + "s"
}

// dash prints a string field, "-" when absent or empty.
func dash(v any) string {
	if s := fabclient.Str(v); s != "" {
		return s
	}
	return "-"
}

// printOutsideView names each path the window's jobs used outside their list (fabd's job_view by_path): what job.view
// enforce would hide from them. A fabd that watches none prints none.
func printOutsideView(view any) {
	doc, _ := view.(map[string]any)
	paths, _ := doc["paths"].(map[string]any)
	for _, path := range slices.Sorted(maps.Keys(paths)) {
		row, _ := paths[path].(map[string]any)
		fmt.Printf("  outside job.view %s jobs=%d of %d last=%s\n", path, fabclient.NumInt(row["jobs"]), fabclient.NumInt(doc["jobs"]), fabclient.Str(row["last_job"]))
	}
}

// printKindUse prints what each kind of work that ended in the window held, used and left idle, in core-hours, and the
// same of the steps inside those jobs (fabd's queue_waits by_kind). A fabd without the table answers none and prints none.
func printKindUse(byKind any) {
	doc, _ := byKind.(map[string]any)
	hours := func(v any) string {
		s, ok := v.(float64)
		if !ok {
			return "-"
		}
		return fmt.Sprintf("%.2f", s/3600)
	}
	for _, part := range []struct{ key, name, count string }{{"jobs", "kind", "jobs"}, {"steps", "step", "steps"}} {
		rows, _ := doc[part.key].(map[string]any)
		for _, kind := range slices.Sorted(maps.Keys(rows)) {
			row, _ := rows[kind].(map[string]any)
			fmt.Printf("  %s %-22s %s=%d held=%s used=%s idle=%s core-h\n", part.name, kind, part.count,
				fabclient.NumInt(row[part.count]), hours(row["held_core_s"]), hours(row["used_core_s"]), hours(row["idle_core_s"]))
		}
	}
}
