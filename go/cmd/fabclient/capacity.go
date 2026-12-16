package main

import (
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strconv"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

const capacityUsage = "usage: fab capacity [--json] [--meter] [--check] [--project P] [--client-root DIR] [HOST...]"

const capacityLegend = "(RUNNING jobs/cores: jobs and held cores; FREE-CORES: core headroom, not an admission promise; " +
	"CPU-SOURCE: CPU sample source @age, ? unknown; " +
	"QUEUED: jobs waiting for a node)"

// cmdCapacity calls fabd's `capacity.read` (gen3 client/cmd/fabc/read.go cmdCapacity) rather than
// aliasing `nodes`, so `fab capacity --json` emits the JSON census object expected by superfan and
// keeper while `fab nodes --json` preserves its JSON array contract.
func cmdCapacity(args []string) int {
	var clientRoot, project string
	var asJSON, compact, check bool
	var hosts []string
	if done, code := parseCLIFlags(args, cliFlagSpec{
		usage: capacityUsage,
		bools: map[string]*bool{
			"--json":  &asJSON,
			"--meter": &compact,
			"--check": &check,
		},
		strs: map[string]*string{
			"--client-root": &clientRoot,
			"--project":     &project,
		},
		onPos: func(a string) bool {
			hosts = append(hosts, a)
			return true
		},
	}); done {
		return code
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	if project == "" {
		project = b.Project
	}
	fields := map[string]any{}
	if project != "" {
		fields["project"] = project
	}
	if len(hosts) > 0 {
		fields["host"] = hosts
	}
	reply, err := fabclient.CallRetrying(b, fabclient.Request{Op: "capacity.read", Fields: fields}, "")
	if err != nil {
		return exitForErr(err)
	}
	nodes, ok := reply["nodes"]
	if !ok || nodes == nil {
		fmt.Fprintln(os.Stderr, "fab: capacity.read reply carried no nodes")
		return 1
	}
	meter, _ := reply["meter"].(map[string]any)
	checked := meterExit(meter, check)
	if asJSON {
		// versionedReplyDoc preserves land_placement and ended_failures when present in fabd's reply
		// and omits them when absent so older fabd replies remain backward-compatible.
		if printJSON(versionedReplyDoc(reply, "now", "scope", "fabd", "nodes", "queued", "shares", "sizes", "meter")) != 0 {
			return 1
		}
		return checked
	}
	printCapacityText(reply, nodes, compact)
	return checked
}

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

func capNum(v any) string {
	if v == nil {
		return "-"
	}
	switch t := v.(type) {
	case json.Number:
		if i, err := t.Int64(); err == nil {
			return strconv.FormatInt(i, 10)
		}
		if f, err := t.Float64(); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
			return strconv.FormatFloat(f, 'g', -1, 64)
		}
	case float64:
		if math.IsNaN(t) || math.IsInf(t, 0) {
			return "-"
		}
		if t == math.Trunc(t) && t >= -0x1p63 && t < 0x1p63 {
			return strconv.FormatInt(int64(t), 10)
		}
		return strconv.FormatFloat(t, 'g', -1, 64)
	}
	return fabclient.PyStr(v)
}

func printCapacityText(reply map[string]any, nodes any, compact bool) {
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
	meter, _ := reply["meter"].(map[string]any)
	meterLines := pyStrSlice(meter["lines"])
	if compact {
		if len(meterLines) == 0 {
			fmt.Println("RESOURCE METER UNKNOWN: server has no measurements")
		}
		for _, line := range meterLines {
			fmt.Println(line)
		}
		return
	}
	fmt.Printf("%-10s %-11s %-11s %-15s %-21s %s\n",
		"NODE", "STATE", "FREE-CORES", "CPU-SOURCE", "RUNNING", "QUEUED")
	fmt.Println(capacityLegend)
	nodeList, _ := nodes.([]any)
	for _, nodeAny := range nodeList {
		node, _ := nodeAny.(map[string]any)
		state := fabclient.PyStr(node["state"])
		freeCores := "-"
		if state != "MAINT" && state != "EXCLUDED" {
			if free, ok := node["free"].(map[string]any); ok {
				freeCores = capNum(free["cores"])
			} else if fc, ok := node["free_cores"]; ok {
				freeCores = capNum(fc)
			}
		}
		running, _ := node["running"].(map[string]any)
		runCores := running["cores"]
		if runCores == nil {
			runCores = node["used_cores"]
		}
		runCell := fmt.Sprintf("%d/%s", fabclient.NumInt(running["jobs"]), capNum(runCores))
		source, _ := node["load_source"].(string)
		if source == "" {
			source = "?"
		} else if age, ok := fabclient.NumIntOK(node["sample_age_s"]); ok {
			source += fmt.Sprintf("@%ds", age)
		}
		fmt.Printf("%-10s %-11s %-11s %-15s %-21s %s\n",
			fabclient.PyStr(node["host"]), state, freeCores, source, runCell, "-")
	}
	for _, line := range meterLines {
		fmt.Println(line)
	}
	queued, _ := reply["queued"].([]any)
	if len(queued) > 0 {
		fmt.Println("QUEUED")
		for _, rowAny := range queued {
			row, _ := rowAny.(map[string]any)
			fmt.Printf("  queued seq %-6s %s %s cores waited %ss %s\n",
				capNum(row["seq"]), fabclient.PyStr(row["job_id"]), capNum(row["cores"]),
				capNum(row["waited_s"]), fabclient.QueueSummary(row))
		}
	}
}
