package main

// The old runner's spellings this client serves (client.py's _old_form, cmd_nodes): `fab kill [HOST] JOB` and
// `fab artifacts [HOST] JOB` name a host the way gen 1's runner did, and fabd knows where its job is; `fab nodes` is each
// node as a probe finds it now. Until 12-02 these three ran the Python client (fabd/client.py through bin/fabc).

import (
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const nodesUsage = "usage: fab nodes [--json] [--client-root DIR]: each node as a probe finds it now, and the Playwright browser builds in its" +
	" shared browsers dir (node.browsers_dir), the ones --require browser=<engine>-<build> asks for, and the data" +
	" volumes its inventory declares, the ones --volume NAME asks for.\n"

// cmdOldForm is client.py's _old_form: `fab kill|artifacts [HOST] JOB` is `fab job cancel|artifacts JOB`. The binding words
// go after the job, --json is dropped (`fab job get` prints JSON anyway), and a leading HOST is dropped. A kill under the
// runner dialect holds its zero to the job's end, as gen 1's kill did (withdrawalStands).
func cmdOldForm(verb string, argv []string) int {
	var head []string
	for _, name := range []string{"--client-root", "--project", "--key", "--generation"} {
		value, found, rest, err := take(argv, name)
		if err != nil {
			return die(err.Error())
		}
		argv = rest
		if found {
			head = append(head, name, value)
		}
	}
	_, argv = flag(argv, "--json")
	if len(argv) == 2 {
		argv = argv[1:]
	}
	line := append(append([]string{verb}, argv...), head...)
	return cmdJobWaiting(line, verb == "cancel" && fabd.RunnerDialect())
}

// withdrawalStands is client.py's _withdrawal_stands: legacy kill's zero means the job is ended, not just
// CANCEL_REQUESTED (gen 1 landfast._withdrawn). It waits at most one wait.max_ms window on job.wait; an unread or
// unfinished cancellation, an UNKNOWN job, and a LAND candidate (its logical operation can move to another candidate, so
// this job's end proves nothing) are not established. No node or process is addressed: fabd's job record decides.
func withdrawalStands(b *fabd.Binding, project, job string) (bool, error) {
	deadline := time.Now().Add(time.Duration(fabd.ShippedWaitMaxMS()) * time.Millisecond)
	var seen any
	for {
		left := time.Until(deadline)
		if left <= 0 {
			return false, nil
		}
		timeoutMS := max(left.Milliseconds(), 1)
		reply, err := fabd.Call(b, proto.Request{Op: "job.wait", Fields: map[string]any{
			"project": project, "job": job, "seen_revision": seen, "timeout_ms": timeoutMS}}, "", left)
		if err != nil {
			return false, err
		}
		doc, ok := reply["job"].(map[string]any)
		if !ok {
			return false, fmt.Errorf("fabd job.wait reply carried no job object")
		}
		if fabd.Str(doc["state"]) == "UNKNOWN" || fabd.Str(doc["kind"]) == "LAND" {
			return false, nil
		}
		if fabd.Truthy(doc["terminal"]) {
			return true, nil
		}
		seen = doc["revision"]
	}
}

// cmdNodes is client.py's cmd_nodes: each node as a probe finds it now; --json for a machine reader.
func cmdNodes(argv []string) int {
	asJSON, argv := flag(argv, "--json")
	clientRoot, _, argv, err := take(argv, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	if len(argv) > 0 {
		return die("fab: unknown argument(s): " + strings.Join(argv, " "))
	}
	binding, err := fabd.Bind(clientRoot)
	if err != nil {
		return die(err.Error())
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "node.list"}, "")
	if err != nil {
		if code, said := fabd.SaidUnchanged(err); said {
			return code
		}
		errf("%s", err.Error())
		var refused *fabd.Refused
		if errors.As(err, &refused) {
			return fabd.ExitRefused
		}
		return fabd.ExitUnknown
	}
	nodes, _ := reply["nodes"].([]any)
	if asJSON {
		fmt.Println(pyJSON(reply["nodes"], 0))
		return 0
	}
	fmt.Print(renderNodes(nodes))
	return 0
}

const nodesRow = "%-12s %-4s %-7s %-6s %-7s %-7s %-12s %-7s %-5s %-24s %s\n"

// renderNodes is cmd_nodes's table: one row a node, then its pending probe, browser builds and data volumes.
func renderNodes(nodes []any) string {
	var b strings.Builder
	fmt.Fprintf(&b, nodesRow, "NODE", "UP", "THREADS", "LOAD", "MEM-GB", "DISK-GB", "HOT-ON", "TMP-GB", "JOBS", "HOLD", "ROLES")
	for _, raw := range nodes {
		row, _ := raw.(map[string]any)
		late := fabd.Str(row["probe_state"]) == "LATE"
		up := fabd.Truthy(row["up"])
		upWord := "NO"
		if late {
			upWord = "LATE"
		} else if up {
			upWord = "yes"
		}
		last := fabd.PyStr(row["reason"])
		switch {
		case late:
			last = fabd.PyStr(row["probe_pending_reason"])
			if stale, ok := row["stale_s"]; ok {
				last += fmt.Sprintf("; last observation age=%ds", fabd.NumInt(stale))
			}
		case up:
			var roles []string
			if list, ok := row["roles"].([]any); ok {
				for _, role := range list {
					roles = append(roles, fabd.PyStr(role))
				}
			}
			last = strings.Join(roles, ",")
		}
		fmt.Fprintf(&b, nodesRow, fabd.PyStr(row["node"]), upWord, orDash(row, "threads"), orDash(row, "load"),
			gbWord(row, "mem_free_mb"), gbWord(row, "disk_free_mb"), hotWord(row), gbWord(row, "scratch_free_mb"),
			fabd.PyStr(row["jobs"]), holdWord(row), last)
		if fabd.Truthy(row["probe_pending"]) && !late {
			fmt.Fprintf(&b, "  %s %s\n", fabd.PyStr(row["node"]), fabd.PyStr(row["probe_pending_reason"]))
		}
		if browsers, ok := row["browsers"]; up && ok && browsers != nil {
			var names []string
			if list, ok := browsers.([]any); ok {
				for _, name := range list {
					names = append(names, fabd.PyStr(name))
				}
			}
			said := strings.Join(names, " ")
			if said == "" {
				said = "none"
			}
			fmt.Fprintf(&b, "  %s browsers: %s\n", fabd.PyStr(row["node"]), said)
		}
		if volumes, ok := row["volumes"].([]any); up && ok && len(volumes) > 0 {
			words := make([]string, 0, len(volumes))
			for _, v := range volumes {
				volume, _ := v.(map[string]any)
				words = append(words, volumeWord(volume))
			}
			fmt.Fprintf(&b, "  %s volumes: %s\n", fabd.PyStr(row["node"]), strings.Join(words, "; "))
		}
	}
	return b.String()
}

// orDash is row.get(name, "-") printed: an absent key reads -, a present null reads None, as str() does.
func orDash(row map[string]any, name string) string {
	if value, ok := row[name]; ok {
		return fabd.PyStr(value)
	}
	return "-"
}

func numFloat(v any) (float64, bool) {
	switch t := v.(type) {
	case float64:
		return t, true
	case int:
		return float64(t), true
	case int64:
		return float64(t), true
	case interface{ Float64() (float64, error) }:
		f, err := t.Float64()
		return f, err == nil
	}
	return 0, false
}

// gbWord is client.py's _gb: the MB figure in whole GB, or - when the probe named none.
func gbWord(row map[string]any, name string) string {
	if mb, ok := numFloat(row[name]); ok {
		return strconv.FormatFloat(mb/1024, 'f', 0, 64)
	}
	return "-"
}

// hotWord is client.py's _hot_word: where the node's hot dir sits, flagged when it is not the declared disk.
func hotWord(row map[string]any) string {
	hot, ok := row["hot"].(map[string]any)
	if !ok || len(hot) == 0 {
		return "-"
	}
	word := fabd.PyStr(hot["mount"])
	if fabd.Str(hot["state"]) == "misplaced" {
		word += "!MISPLACED"
	}
	return word
}

// holdWord is client.py's _hold_word.
func holdWord(row map[string]any) string {
	hold, ok := row["hold"].(map[string]any)
	if !ok || len(hold) == 0 {
		return "-"
	}
	reason := fabd.PyStr(hold["reason"])
	if !fabd.Truthy(hold["reason"]) {
		reason = "no reason"
	}
	return "HELD(" + reason + ")"
}

// volumeWord is client.py's _volume_word: `models ro /mnt/x` or `out rw /mnt/y 812 GB free (floor 400)`, then the probe's
// state when it is not ok.
func volumeWord(volume map[string]any) string {
	word := fabd.PyStr(volume["name"]) + " " + fabd.PyStr(volume["mode"]) + " " + fabd.PyStr(volume["path"])
	if fabd.Str(volume["mode"]) == "rw" {
		free := "-"
		if mb, ok := numFloat(volume["free_mb"]); ok {
			free = strconv.FormatFloat(mb/1024, 'f', 0, 64)
		}
		word += " " + free + " GB free"
		if floor, ok := numFloat(volume["min_free_gb"]); ok && floor != 0 {
			word += " (floor " + pyG(floor) + ")"
		}
	}
	if fabd.Str(volume["state"]) != "ok" {
		word += " " + strings.ToUpper(fabd.PyStr(volume["state"]))
	}
	return word
}

// pyG is Python's "%g": six significant digits, trailing zeros dropped.
func pyG(f float64) string {
	return strconv.FormatFloat(f, 'g', 6, 64)
}
