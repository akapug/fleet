package main


import (
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const nodesUsage = "usage: fab nodes [--json] [--client-root DIR]: each node as a probe finds it now, and the Playwright browser builds in its" +
	" shared browsers dir (node.browsers_dir), the ones --require browser=<engine>-<build> asks for, and the data" +
	" volumes its inventory declares, the ones --volume NAME asks for.\n"

func cmdOldForm(verb string, argv []string) int {
	argv = expandEquals(argv, "--client-root", "--project", "--key", "--generation", "--reason")
	var head []string
	for _, name := range []string{"--client-root", "--project", "--key", "--generation", "--reason"} {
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
	if len(argv) == 2 && !strings.HasPrefix(argv[0], "-") && !strings.HasPrefix(argv[1], "-") {
		argv = argv[1:]
	}
	line := append(append([]string{verb}, argv...), head...)
	return cmdJobWaiting(line, verb == "cancel" && fabd.RunnerDialect())
}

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
func cmdNodes(argv []string) int { return listNodes(argv, renderNodes) }

// listNodes asks node.list and prints it as `render` writes it (or the rows as JSON with --json).
func listNodes(argv []string, render func([]any) string) int {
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
	fmt.Print(render(nodes))
	// fabd's own computer where it is no node: its drives are on the reply itself.
	for _, line := range driveLines(reply) {
		fmt.Println("this computer, drive " + line)
	}
	return 0
}

const nodesRow = "%-12s %-4s %-7s %-6s %-7s %-7s %-12s %-7s %-5s %-24s %-20s %s\n"

func renderNodes(nodes []any) string {
	var b strings.Builder
	fmt.Fprintf(&b, nodesRow, "NODE", "UP", "THREADS", "LOAD", "MEM-GB", "DISK-GB", "HOT-ON", "TMP-GB", "JOBS", "HOLD", "SERVES", "ROLES")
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
		fmt.Fprintf(&b, nodesRow, fabd.PyStr(row["node"]), upWord, fabd.OrDash(row, "threads"), fabd.OrDash(row, "load"),
			fabd.MemoryGBWord(row), fabd.GBWord(row, "disk_free_mb"), fabd.HotWord(row), fabd.GBWord(row, "scratch_free_mb"),
			fabd.PyStr(row["jobs"]), fabd.HoldWord(row), serveWords(row), last)
		if lent, _ := row["lent"].(map[string]any); lent != nil {
			fmt.Fprintf(&b, "  %s lent, for %s; %s\n", fabd.PyStr(row["node"]), strings.Join(strWords(lent["projects"]), ", "), fabd.Str(lent["end"]))
		}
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
		if said := fabd.NoLayerLine(row); up && said != "" {
			fmt.Fprintf(&b, "  %s %s\n", fabd.PyStr(row["node"]), said)
		}
		if volumes, ok := row["volumes"].([]any); up && ok && len(volumes) > 0 {
			words := make([]string, 0, len(volumes))
			for _, v := range volumes {
				volume, _ := v.(map[string]any)
				words = append(words, fabd.VolumeWord(volume))
			}
			fmt.Fprintf(&b, "  %s volumes: %s\n", fabd.PyStr(row["node"]), strings.Join(words, "; "))
		}
	}
	return b.String()
}

func serveWords(row map[string]any) string {
	list, ok := row["serves"].([]any)
	if !ok || len(list) == 0 {
		return "-"
	}
	names := make([]string, 0, len(list))
	for _, word := range list {
		names = append(names, fabd.PyStr(word))
	}
	return strings.Join(names, ", ")
}
