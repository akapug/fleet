package main

// Lane C of the submit parser: the replay, results, step-plan and state-home words of gen3's fab test (fabd/client.py
// cmd_test, d343085b0f08). Unserved asks fail closed. --control, --cache-results,
// --rerun-since, --state and --steps reach only a fabd naming fabclient.SubmitFieldsClosed (go/fabclient/unserved.go),
// which today refuses each by name: the daemon side of native observations, state homes and step plans is unported.

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// laneC holds what a fab test line asked of lane C's words.
type laneC struct {
	again        string // --again JOB: rerun JOB's commit and tree on the node that ran it
	againNamed   bool
	stepsFile    string // --steps FILE: the snapshot's plan FILE, run as a supervised step plan
	stepsNamed   bool
	only         []string // --only NAME...: steps of that plan
	jobID        string   // --job-id: the runner's name for a run, the key when --key is not named
	control      string   // --control main: observe the configured trunk, not the snapshot
	controlNamed bool
	cacheResults bool   // --cache-results: record native observations
	rerunSince   string // --rerun-since REF
	rerunNamed   bool
	state        string // --state NAME: a state home
}

// againConflictWords are the options --again refuses (client.py AGAIN_CONFLICTS), each changing what is rerun or where;
// any --gate-* counts too.
var againConflictWords = []string{"--patch", "--ref", "--tree", "--host", "--strict", "--fallback", "--control",
	"--push-qualification-json"}

// stepsConflictWords are the options a --steps plan refuses (client.py cmd_test): a step plan runs only its declared
// reads in its own sandbox.
var stepsConflictWords = []string{"--again", "--input", "--state", "--secret", "--volume", "--open-home",
	"--compiler-use", "--control", "--push-qualification-json", "--artifact"}

// take reads a lane C word at args[i] (flagName its name, needVal its value reader) into c; false when the word is not
// lane C's, and ok false when its value is missing.
func (c *laneC) take(flagName string, needVal func(string) (string, bool), needBool func() bool) (taken, ok bool) {
	val := func(set func(string)) (bool, bool) {
		v, ok := needVal(flagName)
		if ok {
			set(v)
		}
		return true, ok
	}
	switch flagName {
	case "--again":
		return val(func(v string) { c.again, c.againNamed = v, true })
	case "--steps":
		return val(func(v string) { c.stepsFile, c.stepsNamed = v, true })
	case "--only":
		return val(func(v string) { c.only = append(c.only, v) })
	case "--job-id":
		return val(func(v string) { c.jobID = v })
	case "--control":
		return val(func(v string) { c.control, c.controlNamed = v, true })
	case "--rerun-since":
		return val(func(v string) { c.rerunSince, c.rerunNamed = v, true })
	case "--state":
		return val(func(v string) { c.state = v })
	case "--cache-results":
		if !needBool() {
			return true, false
		}
		c.cacheResults = true
		return true, true
	}
	return false, true
}

// argRefusal is gen3's refusal of the words alone (named: the line's option names before `--`, in order), in gen3's
// order, or "": --only without --steps, a --steps plan with a command, a conflict or another kind, then --again's
// conflicts. kindNamed is the --kind the caller named ("" for none).
func (c *laneC) argRefusal(named, command []string, kindNamed string) string {
	if len(c.only) > 0 && !c.stepsNamed {
		return "fab: --only names steps of a --steps plan; name the plan with --steps FILE"
	}
	if c.stepsNamed {
		if len(command) > 0 {
			return "fab: --steps runs its plan's own commands; drop the command after `--`"
		}
		for _, word := range stepsConflictWords {
			if slices.Contains(named, word) {
				return fmt.Sprintf("fab: --steps conflicts with %s: a step plan runs only its declared reads in its own"+
					" sandbox; drop one", word)
			}
		}
		if kindNamed != "" && kindNamed != "TEST" {
			return "fab: --steps is a TEST job; drop --kind"
		}
	}
	if c.againNamed {
		for _, word := range named {
			if slices.Contains(againConflictWords, word) || strings.HasPrefix(word, "--gate-") {
				return fmt.Sprintf("fab: --again conflicts with %s: the rerun takes its commit, tree and node from %s; drop one",
					word, c.again)
			}
		}
	}
	if c.controlNamed && c.control != "main" {
		return "fab: control must be main (the configured land target, not a guessed branch)"
	}
	return ""
}

// observes is true when the line asks native observations of the snapshot (client.py: a clean committed checkout).
func (c *laneC) observes() bool {
	return (c.cacheResults || c.rerunNamed) && c.control == ""
}

// rerun is what --again JOB reruns (client.py again_source): JOB's node, commit, tree, argv, kind, suite, placement asks,
// asked cores and recorded memory/scratch/wall limits in wire units.
type rerun struct {
	node, tip, tree, kind, suite, role, executor string
	argv, requires                               []string
	resources                                    map[string]any
}

// refusal is a line client.py raised as SystemExit: said on stderr, exit 1, nothing submitted.
type refusal string

func (r refusal) Error() string { return string(r) }

func strs(v any) []string {
	var out []string
	if list, ok := v.([]any); ok {
		for _, item := range list {
			if s, ok := item.(string); ok {
				out = append(out, s)
			}
		}
	}
	return out
}

// againSource reads JOB as `fab job get` reads it: in this call's project, else through the client root this host's job
// index names for it (client.py job_held_elsewhere), saying which project that is. Refuses in gen3's words when no
// root here reads JOB, or it is unfinished, never placed, names no tip or tree, is a LAND, had an --input, or its tip
// is not in repoDir.
func againSource(b *fabclient.Binding, project, jobID, repoDir string) (*rerun, error) {
	job, err := fabclient.JobGet(b, project, jobID)
	var refused *fabclient.Refused
	var un *fabclient.Unreachable
	switch {
	case errors.As(err, &refused):
		rec, held := fabclient.LookupJobRoot(jobID)
		var other *fabclient.Binding
		if held {
			other, err = fabclient.BindRecordedJobRoot(rec)
		}
		if other == nil || err != nil {
			return nil, refusal(fmt.Sprintf("fab: --again %s: fabd has no such job in project %s (%s), and no client root on this"+
				" host reads it; `fab job list` names this project's jobs", jobID, project, refused))
		}
		where := other.Project
		if job, err = fabclient.JobGet(other, where, jobID); err != nil {
			return nil, refusal(fmt.Sprintf("fab: --again %s: the recorded root for project %s could not read it (%v)", jobID, where, err))
		}
		got := fabclient.Str(job["project_id"])
		if got == "" {
			got = "?"
		}
		if where != project {
			fmt.Fprintf(os.Stderr, "fab: again: %s is in project %s (%s), not %s; read through %s's client root, rerun in %s\n",
				jobID, where, got, project, where, project)
		}
	case errors.As(err, &un):
		return nil, refusal(fmt.Sprintf("fab: --again %s: no answer from fabd reading the job (%v); nothing was submitted", jobID, un))
	case err != nil:
		return nil, err
	}
	if !fabclient.Truthy(job["terminal"]) {
		return nil, refusal(fmt.Sprintf("fab: --again %s: the job is %s, not finished; rerun it after it ends, or follow this run"+
			" with `fab job wait %s`", jobID, fabclient.PyStr(job["state"]), jobID))
	}
	node := fabclient.Str(job["node"])
	if node == "" {
		attempts, _ := job["attempts"].([]any)
		for i := len(attempts) - 1; i >= 0 && node == ""; i-- {
			if a, ok := attempts[i].(map[string]any); ok {
				node = fabclient.Str(a["node"])
			}
		}
	}
	if node == "" {
		return nil, refusal(fmt.Sprintf("fab: --again %s: the job never ran on a node (%s), so there is no node to rerun it on",
			jobID, fabclient.PyStr(job["state"])))
	}
	tip, tree := fabclient.Str(job["tip"]), fabclient.Str(job["tree"])
	if tip == "" || tree == "" {
		missing := "tree"
		if tip == "" {
			missing = "tip"
		}
		return nil, refusal(fmt.Sprintf("fab: --again %s: the job's record names no %s, so there is no snapshot to rerun", jobID, missing))
	}
	if fabclient.Str(job["kind"]) == "LAND" {
		return nil, refusal(fmt.Sprintf("fab: --again %s: the job is a LAND; a rerun would land again, so --again reruns only"+
			" tests, builds and runs", jobID))
	}
	if input := fabclient.Str(job["input"]); input != "" {
		return nil, refusal(fmt.Sprintf("fab: --again %s: the job ran with an --input (%s), and this verb does not retain or"+
			" re-ship inputs; rerun it with `fab test --ref %s --host %s --strict WHY --input DIR`", jobID, input[:min(12, len(input))],
			tip, node))
	}
	if _, err := fabclient.Git(repoDir, "rev-parse", "-q", "--verify", tip+"^{commit}"); repoDir == "" || err != nil {
		where := repoDir
		if where == "" {
			where = "(none)"
		}
		return nil, refusal(fmt.Sprintf("fab: --again %s: the checkout %s does not hold its tip %s; fetch that commit there, or"+
			" name a checkout that holds it with --repo DIR", jobID, where, tip))
	}
	resources, _ := job["resources"].(map[string]any)
	placement, _ := job["placement"].(map[string]any)
	// gen5's job record keeps requires and executor beside the placement it was asked; gen3's inside it.
	pick := func(name string) any {
		if v, ok := placement[name]; ok && v != nil {
			return v
		}
		return job[name]
	}
	// A Gen5 destination can silently drop placement.volumes; no hello feature proves the mount is served.
	// Look at both record shapes: an empty nested alias must not hide a populated top-level one.
	for _, value := range []any{placement["volumes"], job["volumes"]} {
		volumes, list := value.([]any)
		if value != nil && (!list || len(volumes) > 0) {
			return nil, refusal(fmt.Sprintf("fab: --again %s: cannot guarantee the recorded placement.volumes; nothing was submitted", jobID))
		}
	}
	argv := strs(job["argv"])
	if words, _ := job["argv"].([]any); len(argv) != len(words) || len(argv) > 0 && argv[0] == "" {
		argv = nil // A malformed record must not make a different command by dropping words.
	}
	r := &rerun{node: node, tip: tip, tree: tree, argv: argv, kind: fabclient.Str(job["kind"]),
		suite: fabclient.Str(job["suite"]), role: fabclient.Str(pick("role")), executor: fabclient.Str(pick("executor")),
		requires: strs(pick("requires")), resources: map[string]any{}}
	asked := resources["cpu_millicores_asked"]
	if !fabclient.Truthy(asked) {
		asked = resources["cpu_millicores"]
	}
	if milli, ok := fabclient.NumIntOK(asked); ok && milli > 0 {
		r.resources["cpu_millicores"] = milli
		// Its least too, when under that most, so the rerun starts from the least its source did. Until 12-15 fabd read a
		// missing least as the most, so an elastic 1:64 came back a whole 64:64 its 32-thread node could never start
		// (job_082cc7b83998c66a3d31a791 waited 29 min); fabd now takes fab.cores_min_share of the most, as gen3 did.
		if least, ok := fabclient.NumIntOK(resources["cpu_min_millicores"]); ok && least > 0 && least < milli {
			r.resources["cpu_min_millicores"] = least
		}
	}
	for _, name := range []string{"memory_bytes", "scratch_bytes", "wall_ms"} {
		if v, ok := resources[name]; ok {
			r.resources[name] = v
		}
	}
	return r, nil
}

// stepsCommand is the admitted command for a step plan (client.py steps_command): reuse is the server's to decide.
func stepsCommand(path string, only []string) []string {
	command := []string{"fab-step-plan"}
	for _, name := range only {
		command = append(command, "--only", name)
	}
	return append(command, path)
}

// stepsPath is --steps NAME as the snapshot holds it: relative to the repository root (an absolute name inside it is
// accepted), never leaving it.
func stepsPath(repoDir, name string) (string, error) {
	path := name
	if filepath.IsAbs(name) {
		top, err := fabclient.Git(repoDir, "rev-parse", "--show-toplevel")
		if err != nil {
			return "", err
		}
		// The plan may not exist here (it is the snapshot's): try the name as given, then both sides resolved.
		path, _ = filepath.Rel(top, filepath.Clean(name))
		if path == "" || path == ".." || strings.HasPrefix(path, "../") {
			realTop, errTop := filepath.EvalSymlinks(top)
			realName, errName := filepath.EvalSymlinks(name)
			if errTop == nil && errName == nil {
				path, _ = filepath.Rel(realTop, realName)
			}
		}
	}
	path = filepath.ToSlash(filepath.Clean(path))
	if path == "." || path == ".." || strings.HasPrefix(path, "../") || strings.HasPrefix(path, "/") {
		return "", refusal(fmt.Sprintf("fab: --steps %s: the plan is a file of the snapshot, inside the repository; nothing was"+
			" submitted", name))
	}
	return path, nil
}
