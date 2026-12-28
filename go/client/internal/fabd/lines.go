package fabd

import (
	"fmt"
	"io"
	"os"
	"sort"
	"strconv"
	"strings"
)

// The lines two callers print from fabd's record: status and capacity's blocks, and the old runner's own words.

const DialectEnv = "FABD_DIALECT"

// runnerLabel is client.py's RUNNER_LABEL: CANCEL_REQUESTED stays RUNNING for the old readers (still live on its
// node), and RunnerRow's reason says CANCELLING.
var runnerLabel = map[string]string{"ACCEPTED": "QUEUED-SLOT", "DISPATCHED": "QUEUED-SLOT", "RUNNING": "RUNNING",
	"CANCEL_REQUESTED": "RUNNING", "UNKNOWN": "UNKNOWN"}

func CallerWaitsLine(reply map[string]any) string {
	waits, _ := reply["caller_waits"].(map[string]any)
	if NumInt(waits["jobs"]) == 0 {
		return ""
	}
	return fmt.Sprintf("CALLER-HELD %d queued job(s) wait on a --host pin or FAB_EXCLUDE_HOSTS; oldest %ds",
		NumInt(waits["jobs"]), NumInt(waits["oldest_s"]))
}

func GcClassLines(node map[string]any) []string {
	host := PyStr(node["host"])
	gc, hasGc := node["gc"].(map[string]any)
	if !hasGc && node["gc"] == nil && PyStr(node["executor"]) == "local" {
		// The local executor owns no hot store and so has no gc duty: no line, as a site's own gc read draws it.
		return nil
	}
	classes, _ := gc["last_gc_classes"].(map[string]any)
	if len(classes) == 0 {
		return []string{fmt.Sprintf("  %s gc classes: UNKNOWN (no per-class reading in its last pass)", host)}
	}
	names := make([]string, 0, len(classes))
	for name := range classes {
		names = append(names, name)
	}
	sort.Strings(names)
	parts := make([]string, 0, len(names))
	for _, name := range names {
		row, _ := classes[name].([]any)
		freed, trees := "-", "-"
		if len(row) > 0 && row[0] != nil {
			freed = fmt.Sprintf("%d bytes", NumInt(row[0]))
		}
		if len(row) > 1 && row[1] != nil {
			trees = fmt.Sprintf("%d", NumInt(row[1]))
		}
		parts = append(parts, fmt.Sprintf("%s %s in %s tree(s)", name, freed, trees))
	}
	return []string{fmt.Sprintf("  %s gc classes: %s", host, strings.Join(parts, "; "))}
}

func ShareLines(reply map[string]any) []string {
	shares, _ := reply["shares"].(map[string]any)
	projects, _ := shares["projects"].([]any)
	if len(projects) == 0 && !Truthy(shares["alarm"]) {
		return nil
	}
	out := []string{fmt.Sprintf("SHARES of a %s-core pool (fab.shares weights; a project past fab.share_alarm_min %d min"+
		" while another holds over twice its share raises SHARE-ALARM)", gNum(shares["pool_cores"]), NumInt(shares["alarm_min"]))}
	for _, rowAny := range projects {
		row, _ := rowAny.(map[string]any)
		oldest := "-"
		if row["oldest_wait_s"] != nil {
			oldest = fmt.Sprintf("%ds", NumInt(row["oldest_wait_s"]))
		}
		out = append(out, fmt.Sprintf("  %-20s weight %d in use %s cores, waiting %s cores (%d jobs), oldest wait %s, share %s",
			PyStr(row["name"]), NumInt(row["weight"]), gNum(row["cores_in_use"]), gNum(row["cores_waiting"]),
			NumInt(row["jobs_waiting"]), oldest, gNum(row["share_cores"])))
	}
	if Truthy(shares["alarm"]) {
		out = append(out, PyStr(shares["alarm"]))
	}
	return out
}

func SizeLines(reply map[string]any) []string {
	rows, _ := reply["sizes"].([]any)
	left, _ := reply["sizes_unmetered"].(map[string]any)
	if len(rows) == 0 && NumInt(left["kinds"]) == 0 {
		return nil
	}
	out := []string{"SIZES (job kinds asking past fab.learn_factor times their use; fab.learn_clamp sizes them by it)"}
	for _, rowAny := range rows {
		row, _ := rowAny.(map[string]any)
		out = append(out, fmt.Sprintf("  %s: asks %d, used %s over %d runs: useful max %d (kind %s)", PyStr(row["label"]),
			NumInt(row["asks"]), gNum(row["used"]), NumInt(row["runs"]), NumInt(row["useful"]), PyStr(row["kind"])))
	}
	if NumInt(left["kinds"]) > 0 {
		var why []string
		marks, _ := left["why"].([]any)
		for _, w := range marks {
			why = append(why, PyStr(w))
		}
		text := strings.Join(why, "; ")
		if text == "" {
			text = "unmetered"
		}
		out = append(out, fmt.Sprintf("  %d kinds (%d runs) left out: unmetered (%s); "+
			"sized by use again after fab.learn_samples covered runs in a row",
			NumInt(left["kinds"]), NumInt(left["runs"]), text))
	}
	return out
}

// gNum is Python's "%g" of a reply number: 58 for 58.0, 0 for none.
func gNum(v any) string {
	var f float64
	switch t := v.(type) {
	case float64:
		f = t
	case int:
		f = float64(t)
	case int64:
		f = float64(t)
	default:
		if n, ok := v.(interface{ Float64() (float64, error) }); ok {
			f, _ = n.Float64()
		}
	}
	return strconv.FormatFloat(f, 'g', 6, 64)
}

// RunnerDialect is client.py's runner_dialect.
func RunnerDialect() bool { return os.Getenv(DialectEnv) == "runner" }

// LostFooter is client.py's lost_footer: the old runner's last line for a
// job whose result it could not read, "fab: exit=90  LOG: ...  id=JOB"; the
// old readers withdraw that job by its id and ask again.
func LostFooter(jobID, node string) string {
	if node == "" {
		node = "fabd"
	}
	return fmt.Sprintf("fab: exit=%d  LOG: %s:fabd/%s  id=%s", UnknownExit(), node, jobID, jobID)
}

// RunnerRow is client.py's runner_row: `fab status --job` for a job with no
// exit record in the old runner's in-flight shape, "LABEL priority=P ID
// (pgid N) — REASON"; fabd has no pgid on a job.
func RunnerRow(doc map[string]any) string {
	state := PyStr(doc["state"])
	label, ok := runnerLabel[state]
	if !ok {
		label = state
	}
	reason := strings.ToLower(state)
	if r, ok := doc["reason"]; ok && Truthy(r) {
		reason = PyStr(r)
	}
	if state == "CANCEL_REQUESTED" {
		if r, ok := doc["reason"]; ok && Truthy(r) {
			reason = "CANCELLING: " + PyStr(r)
		} else {
			reason = "CANCELLING"
		}
	}
	if state == "ACCEPTED" {
		reason = QueueSummary(doc)
	}
	return fmt.Sprintf("%s priority=%s %s (pgid 0) \u2014 %s", label, runnerPriority(doc), PyStr(doc["job_id"]), reason)
}

func runnerPriority(doc map[string]any) string {
	if priority := doc["priority"]; Truthy(priority) {
		return PyStr(priority)
	}
	return "-"
}

// RunnerLines is client.py's RunnerLines: what the old runner printed on
// stdout while it followed a job, said from fabd's record — the banner once
// the job has a node, `fab-run: JOB sha=TIP`, a MOVED line if fabd places it
// again, and the admission line once it runs.
type RunnerLines struct {
	JobID, Tip, Node string
	Admitted         bool
	W                io.Writer
}

// See is RunnerLines.see.
func (r *RunnerLines) See(job map[string]any) {
	node := ""
	if Truthy(job["node"]) {
		node = PyStr(job["node"])
	}
	if node != "" && node != r.Node {
		if r.Node == "" {
			fmt.Fprintf(r.W, "fab: id=%s  LOG: fab job log %s  (it runs on %s; reattach: fab tail %s %s; stop: fab kill %s %s)\n",
				r.JobID, r.JobID, node, node, r.JobID, node, r.JobID)
			fmt.Fprintf(r.W, "fab-run: %s sha=%s\n", r.JobID, r.Tip)
		} else {
			fmt.Fprintf(r.W, "fab: id=%s  MOVED %s -> %s  LOG: fab job log %s  (reattach: fab tail %s %s)\n",
				r.JobID, r.Node, node, r.JobID, node, r.JobID)
		}
		r.Node = node
	}
	if r.Node != "" && !r.Admitted && Str(job["state"]) == "RUNNING" {
		cores := int64(1)
		if g, ok := NumIntOK(job["grant"]); ok && g > 0 {
			cores = g
		}
		fmt.Fprintf(r.W, "fab-run: node admission acquired (priority=%s policy=fabd slots=- cores=%d)\n", runnerPriority(job), cores)
		r.Admitted = true
	}
}
