package main

// A v2 LAND belongs to a durable logical operation, not to one immutable
// candidate job. Only land.status can report logical completion. Never derive
// LANDED from job.wait (even when that child says SUCCEEDED).
import (
	"fmt"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func cmdLandOperation(verb string, argv []string) int {
	values := map[string]string{}
	var err error
	for _, name := range []string{"--client-root", "--project", "--fabd-repo", "--key"} {
		var value string
		value, _, argv, err = take(argv, name)
		if err != nil {
			return die(err.Error())
		}
		values[name] = value
	}
	asJSON, argv := flag(argv, "--json")
	quiet, argv := flag(argv, "--quiet")
	detach, argv := flag(argv, "--detach")
	wait, argv := flag(argv, "--wait")
	if len(argv) != 1 || argv[0] == "" || (verb == "resume" && (values["--key"] == "" || wait)) ||
		(verb == "status" && (values["--key"] != "" || detach)) {
		return die(landUsage)
	}
	binding, err := fabd.Bind(values["--client-root"])
	if err != nil {
		return die(err.Error())
	}
	project, repo := values["--project"], values["--fabd-repo"]
	if project == "" {
		project = binding.Project
	}
	if repo == "" {
		repo = binding.Repo
	}
	if project == "" || repo == "" {
		return die("fab: land " + verb + " needs a bound project and repo")
	}
	operation, key := argv[0], values["--key"]
	if verb == "resume" {
		if !quiet {
			errf("key %s (resume of land operation %s)", key, operation)
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "land.resume", Fields: map[string]any{
			"project": project, "repo": repo, "land_operation": operation, "key": key,
		}}, key)
		if err != nil {
			return classifyTestErr(err, key)
		}
		if fabd.Str(reply["land_operation"]) != operation {
			return die("fab: land.resume did not return the requested logical operation")
		}
		if detach {
			dumpCompact(reply)
			return 0
		}
		wait = true
	}
	if wait {
		return finishLandOperation(binding, project, repo, operation, asJSON, quiet, key)
	}
	reply, err := landStatus(binding, project, repo, operation, nil, false)
	if err != nil {
		return classifyJobErr(err)
	}
	return printLandOperation(reply, asJSON)
}

func landStatus(binding *fabd.Binding, project, repo, operation string, seen any, wait bool) (map[string]any, error) {
	fields := map[string]any{"project": project, "repo": repo, "land_operation": operation}
	if wait {
		// Same event wait and policy clamp as job.wait; no client sleep/poll.
		fields["seen_revision"], fields["timeout_ms"] = seen, 30000
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "land.status", Fields: fields}, "")
	if err == nil && (fabd.Str(reply["land_operation"]) != operation || fabd.Str(reply["state"]) == "") {
		return nil, fmt.Errorf("fabd land.status returned no matching logical operation/state")
	}
	if err == nil && fabd.Str(reply["state"]) == "LANDED" &&
		(fabd.Str(reply["candidate_tip"]) == "" || fabd.Str(reply["candidate_tree"]) == "" ||
			fabd.Str(reply["reviewed_tip"]) == "" || fabd.Str(reply["reviewed_tree"]) == "") {
		return nil, fmt.Errorf("fabd land.status LANDED omitted reviewed lane or composed candidate identity")
	}
	return reply, err
}

func landStopped(state string) bool {
	switch state {
	case "LANDED", "FAILED", "CANCELLED", "REFUSED", "UNKNOWN", "DEFERRED_UPSTREAM", "SUCCEEDED":
		return true
	}
	return false
}

func finishLandOperation(binding *fabd.Binding, project, repo, operation string, asJSON, quiet bool, key string) int {
	var seen any
	last := ""
	for {
		reply, err := landStatus(binding, project, repo, operation, seen, true)
		if err != nil {
			return classifyTestErr(err, key)
		}
		if landStopped(fabd.Str(reply["state"])) || fabd.Truthy(reply["terminal"]) {
			return printLandOperation(reply, asJSON)
		}
		revision, ok := reply["revision"]
		if !ok || revision == nil {
			return die("fabd land.status omitted revision; cannot wait safely")
		}
		seen = revision
		line := fabd.Str(reply["state"]) + " " + fabd.Str(reply["phase"]) + " candidate job " + fabd.Str(reply["current_candidate_job"])
		if !quiet && line != last {
			errf("land operation %s: %s", operation, line)
			last = line
		}
	}
}

func printLandOperation(reply map[string]any, asJSON bool) int {
	state := fabd.Str(reply["state"])
	if asJSON {
		// Preserve the ordered immutable candidates, reason and next action.
		dumpCompact(reply)
	} else {
		fmt.Printf("land operation %s %s %s\n", fabd.Str(reply["land_operation"]), state, fabd.Str(reply["phase"]))
		fmt.Printf("reviewed L %s tree %s\n", fabd.Str(reply["reviewed_tip"]), fabd.Str(reply["reviewed_tree"]))
		fmt.Printf("candidate C %s tree %s job %s\n", fabd.Str(reply["candidate_tip"]), fabd.Str(reply["candidate_tree"]), fabd.Str(reply["current_candidate_job"]))
		history, _ := reply["candidates"].([]any)
		for _, raw := range history {
			candidate, _ := raw.(map[string]any)
			fmt.Printf("history job %s %s tip %s tree %s\n", fabd.Str(candidate["job"]), fabd.Str(candidate["state"]),
				fabd.Str(candidate["tip"]), fabd.Str(candidate["tree"]))
		}
		if state == "LANDED" {
			if kind := fabd.Str(reply["qualification_kind"]); kind != "" {
				fmt.Printf("qualification %s (tests not observed)\n", kind)
			}
			fmt.Printf("LANDED candidate C %s on %s\n", fabd.Str(reply["candidate_tip"]), fabd.Str(reply["target_ref"]))
		} else {
			fmt.Printf("NOT LANDED: %s\n", fabd.PyStr(reply["reason"]))
		}
		if fabd.Truthy(reply["next_action"]) || fabd.Truthy(reply["not_before"]) {
			fmt.Printf("next %s not_before %s\n", fabd.PyStr(reply["next_action"]), fabd.PyStr(reply["not_before"]))
		}
	}
	switch state {
	case "LANDED":
		return 0
	case "FAILED":
		return fabd.ExitFor(reply)
	case "CANCELLED":
		return 130
	case "REFUSED":
		return fabd.ExitRefused
	default:
		return fabd.ExitUnknown
	}
}
