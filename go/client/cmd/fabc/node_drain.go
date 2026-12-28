// fab node drain|maintain|return NODE: a node's maintenance hold bound to a drain generation (fabd op node.drain).
// drain and maintain set the hold (maintain: no expiry), which fences every new placement and launch there, the
// holder's own strict pins included; running jobs finish, and the verb waits for them. return runs the node's health
// probe, places one return canary there, and clears the hold only for its own generation once the canary succeeded:
// any failure leaves the node held and says why. fabd keeps every rule and every setting (node.drain_*,
// node.return_*); this file asks, waits and says.
package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const nodeUsage = `usage: fab node drain NODE [--reason R] [--within S] [--no-wait]
       fab node drain NODE --red-hold --reason 'node-red: ...'  (land and gate work only, no wait)
       fab node maintain NODE [--reason R] [--within S] [--no-wait]
       fab node return NODE [--gen G]
       fab node status [NODE]
       fab node add NAME --ssh USER@ADDRESS[:PORT] --project P [--hours N] [--idle MINUTES]
       fab node remove NODE [--now] [--no-wait]
       fab node list [--json]
fab node: take a node out of fab for hardware work and put it back.
  drain     hold NODE for maintenance: no new job places or launches there (the holder's own strict pins wait too);
            running jobs finish, and this waits for them up to --within S (node.drain_wait_s), or returns at once
            with --no-wait. The hold ends by itself after node.drain_ttl_s unless returned first.
  maintain  the same hold with no end: for hardware work that takes as long as it takes.
  return    run NODE's health probe (node.return_probe, FAB_FORCE=1; the jobs it submits carry FAB_DRAIN_CANARY,
            so they pass the drain as this generation's), place one canary job there
            (node.return_canary_command on node.return_canary_cores), then clear the hold, only for the drain
            generation that set it (--gen G, else the one holding now). Any failure leaves NODE held and says why.
  status    the hold, its generation, and the jobs still running on NODE; without NODE, every computer and its state,
            a line each.
  add       make any Linux machine ssh reaches a build machine for a time (fab node add --help).
  remove    a machine that came by add: its jobs finish or, after a while or with --now, move; then everything of fab's
            goes from it and this lists what went. One of the node inventory:
            drop NODE's record: fab no longer has it. Take its row out of the node inventory first. Refused while a job
            runs there or waits pinned to it, or it is booked; a hold on it goes with the record.
`

// drainCanaryEnv names the drain generation whose canaries a submit from this process is: a probe's own jobs place on
// the node it drained (fabd admits only that generation's canary there, and only from a node operator).
const drainCanaryEnv = "FAB_DRAIN_CANARY"

// withDrainCanary marks a submit as the drain canary FAB_DRAIN_CANARY names, when the environment names one.
func withDrainCanary(fields map[string]any) map[string]any {
	if gen := os.Getenv(drainCanaryEnv); gen != "" {
		if _, set := fields["drain_canary"]; !set {
			fields["drain_canary"] = gen
		}
	}
	return fields
}

// probeEnv is the probe child's environment: the caller's own minus every fabd binding and hop name left on fabc
// (FABD_CLIENT_ROOT, FABD_SOCKET, FABD_TOKEN_FILE, FABD_PROJECT, FABD_REPO, FABD_DIALECT, FABD_EXIT_UNKNOWN:
// route.go's fabBound, computeroute.go's computeBind/routePartialEnv/routeEnv, computeclient.go's bound). Keeping
// FABD_CLIENT_ROOT or FABD_SOCKET makes `fab HOST ...` read itself as bound and skip the hop (REFUSED "missing or
// empty 'host'"); dropping only the root while keeping FABD_PROJECT/FABD_REPO (set by computeBind for box-root
// projects) or FABD_TOKEN_FILE trips refuseUnbound. Dropping FAB_FORCE and FAB_DRAIN_CANARY too prevents stale
// duplicates before laying on the probe's marks.
func probeEnv(gen string) []string {
	env := make([]string, 0, len(os.Environ())+2)
	for _, kv := range os.Environ() {
		name, _, _ := strings.Cut(kv, "=")
		switch name {
		case "FABD_CLIENT_ROOT", "FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO",
			"FABD_DIALECT", "FABD_EXIT_UNKNOWN", "FAB_FORCE", drainCanaryEnv:
			continue
		}
		env = append(env, kv)
	}
	return append(env, "FAB_FORCE=1", drainCanaryEnv+"="+gen)
}

// Seams the tests replace: the clock, the wait between reads, and the probe's run.
var (
	nodeNow   = time.Now
	nodeSleep = time.Sleep
	nodeProbe = func(argv []string, gen string) (int, error) {
		name := argv[0]
		if rest, ok := strings.CutPrefix(name, "~/"); ok {
			if home, err := os.UserHomeDir(); err == nil {
				name = filepath.Join(home, rest)
			}
		}
		cmd := exec.Command(name, argv[1:]...)
		cmd.Stdout, cmd.Stderr, cmd.Env = os.Stdout, os.Stderr, probeEnv(gen)
		err := cmd.Run()
		if exit, ok := err.(*exec.ExitError); ok {
			return exit.ExitCode(), nil
		}
		if err != nil {
			return -1, err
		}
		return 0, nil
	}
)

// nodeStates is each computer of node.list on one line: up, NO or LATE (its probe), and the hold on it.
func nodeStates(nodes []any) string {
	var b strings.Builder
	for _, raw := range nodes {
		row, _ := raw.(map[string]any)
		up := "NO"
		switch {
		case fabd.Str(row["probe_state"]) == "LATE":
			up = "LATE"
		case fabd.Truthy(row["up"]):
			up = "yes"
		}
		fmt.Fprintf(&b, "%-12s up %-4s hold %s\n", fabd.PyStr(row["node"]), up, fabd.HoldWord(row))
	}
	return b.String()
}

func cmdNode(argv []string) int {
	if len(argv) == 0 {
		return die(nodeUsage)
	}
	if argv[0] == "list" {
		return cmdNodes(argv[1:])
	}
	if argv[0] == "add" {
		return cmdNodeAdd(argv[1:])
	}
	// `fab node status` naming no node: every computer and its state, a line each.
	if len(argv) == 1 && argv[0] == "status" {
		return listNodes(nil, nodeStates)
	}
	reason, _, argv, err := take(argv, "--reason")
	if err != nil {
		return die(err.Error())
	}
	within, withinFound, argv, err := take(argv, "--within")
	if err != nil {
		return die(err.Error())
	}
	gen, _, argv, err := take(argv, "--gen")
	if err != nil {
		return die(err.Error())
	}
	noWait, argv := flag(argv, "--no-wait")
	redHold, argv := flag(argv, "--red-hold")
	atOnce, argv := flag(argv, "--now")
	binding, err := nodeBinding(&argv)
	if err != nil {
		return die(err.Error())
	}
	if len(argv) != 2 || strings.HasPrefix(argv[1], "-") {
		if len(argv) > 2 {
			errf("fab node %s: unknown argument(s): %s", argv[0], strings.Join(argv[2:], " "))
		}
		return die(nodeUsage)
	}
	action, node := argv[0], argv[1]
	if atOnce && action != "remove" {
		return die(nodeUsage)
	}
	if redHold {
		if action != "drain" || !strings.HasPrefix(reason, "node-red:") || withinFound {
			return die(nodeUsage)
		}
		// Old servers reject the action. Never fall back to a maintenance drain.
		return nodeDrain(binding, "red-hold", node, reason, 0, true)
	}
	waitS := int64(-1)
	if withinFound {
		n, err := strconv.ParseInt(within, 10, 64)
		if err != nil || n < 0 {
			return die("fab node: --within takes whole seconds")
		}
		waitS = n
	}
	switch action {
	case "drain", "maintain":
		return nodeDrain(binding, action, node, reason, waitS, noWait)
	case "return":
		return nodeReturn(binding, node, gen)
	case "remove":
		if reason != "" || withinFound || gen != "" {
			return die(nodeUsage)
		}
		binding = ownFabd(binding)
		fields := map[string]any{"node": node}
		if atOnce {
			fields["now"] = true
		}
		reply, err := fabd.Call(binding, proto.Request{Op: "node.remove", Fields: fields}, "", 0)
		if err != nil {
			return answerErr(err)
		}
		if fabd.Truthy(reply["leaving"]) {
			return nodeLeaves(binding, node, reply, noWait)
		}
		fmt.Printf("REMOVED %s: fab has no record of it any more\n", node)
		return 0
	case "status":
		last, _ := lentStatus(binding, node) // a refusal: no lent machine, or a fabd that knows none
		if fabd.Str(last["state"]) == "gone" {
			return sayGone(node, last) // it has no record any more, only its last word
		}
		reply, err := nodeDrainCall(binding, map[string]any{"action": "status", "node": node})
		if err != nil {
			return answerErr(err)
		}
		fmt.Println(holdLine(node, reply))
		if lent, _ := last["lent"].(map[string]any); lent != nil {
			fmt.Printf("  lent, for %s; %s\n", strings.Join(strWords(lent["projects"]), ", "), fabd.Str(lent["end"]))
		}
		running := runningRows(reply)
		for _, line := range running {
			fmt.Println("  running " + line)
		}
		return 0
	}
	return die(nodeUsage)
}

func nodeDrainCall(binding *fabd.Binding, fields map[string]any) (map[string]any, error) {
	if fields["action"] == "status" {
		return fabd.CallRetrying(binding, proto.Request{Op: "node.drain", Fields: fields}, "")
	}
	if by := fabd.Caller(); len(by) > 0 {
		fields["from"] = by
	}
	return fabd.Call(binding, proto.Request{Op: "node.drain", Fields: fields}, "", 0)
}

// holdLine is one line for a node's hold as node.drain answers it.
func holdLine(node string, reply map[string]any) string {
	hold, _ := reply["hold"].(map[string]any)
	if hold == nil {
		return fmt.Sprintf("NODE %s not held", node)
	}
	until := "no end"
	if u, ok := fabd.NumIntOK(hold["until"]); ok && u > 0 {
		until = "until " + time.Unix(u, 0).UTC().Format("Mon 15:04Z")
	}
	gen := fabd.Str(hold["gen"])
	if gen == "" {
		gen = "none (a fab maint hold)"
	}
	return fmt.Sprintf("NODE %s held by %s (%s), %s, generation %s, reason: %s", node, fabd.Str(hold["holder"]), fabd.Str(hold["kind"]), until, gen, fabd.Str(hold["reason"]))
}

func holdGens(status map[string]any) map[string]bool {
	gens := map[string]bool{}
	holds, _ := status["holds"].([]any)
	for _, one := range holds {
		if hold, ok := one.(map[string]any); ok {
			if g := fabd.Str(hold["gen"]); g != "" {
				gens[g] = true
			}
		}
	}
	if g := fabd.Str(status["gen"]); g != "" {
		gens[g] = true
	}
	return gens
}

func runningRows(reply map[string]any) []string { return runningRowsWhere(reply, nil) }

// returnWaitsOn is what a return waits out: every running job, save under a RED hold. A RED hold fences land and gate work
// only, so ordinary work places and runs under it by design, and a return that waited on it kept the hold its whole
// node.red_hold_ttl_s; it waits on the rows fabd marks land (node_drain::running_on, the fence's own test). A row with no
// land field, from a fabd that names none, counts, so that fabd's return refuses as before.
func returnWaitsOn(status map[string]any) (rows []string, what string) {
	hold, _ := status["hold"].(map[string]any)
	if fabd.Str(hold["kind"]) != "red" {
		return runningRows(status), "job(s)"
	}
	return runningRowsWhere(status, func(row map[string]any) bool {
		land, named := row["land"].(bool)
		return land || !named
	}), "land or gate job(s)"
}

// runningRowsWhere is runningRows of the rows keep takes (nil: every row).
func runningRowsWhere(reply map[string]any, keep func(map[string]any) bool) []string {
	rows, _ := reply["running"].([]any)
	lines := make([]string, 0, len(rows))
	for _, one := range rows {
		row, _ := one.(map[string]any)
		if keep != nil && !keep(row) {
			continue
		}
		lines = append(lines, fmt.Sprintf("%s %s %s/%s %s cores", fabd.Str(row["job"]), fabd.Str(row["state"]), fabd.Str(row["project"]), fabd.Str(row["by"]), fabd.PyStr(row["cores"])))
	}
	return lines
}

func settingInt(reply map[string]any, key string, fallback int64) int64 {
	settings, _ := reply["settings"].(map[string]any)
	if n, ok := fabd.NumIntOK(settings[key]); ok && n >= 0 {
		return n
	}
	return fallback
}

func settingWords(reply map[string]any, key, node string) []string {
	settings, _ := reply["settings"].(map[string]any)
	raw, _ := settings[key].([]any)
	words := make([]string, 0, len(raw))
	for _, w := range raw {
		words = append(words, strings.ReplaceAll(fabd.Str(w), "{node}", node))
	}
	return words
}

func nodeDrain(binding *fabd.Binding, action, node, reason string, waitS int64, noWait bool) int {
	fields := map[string]any{"action": action, "node": node}
	if reason != "" {
		fields["reason"] = reason
	}
	reply, err := nodeDrainCall(binding, fields)
	if err != nil {
		return answerErr(err)
	}
	gen := fabd.Str(reply["gen"])
	fmt.Println(holdLine(node, reply))
	if action == "red-hold" {
		return 0 // Ordinary work may still run, so do not wait or report DRAINED.
	}
	if old := fabd.Str(reply["replaced_gen"]); old != "" {
		fmt.Printf("  replaced generation %s: its return is refused from now on\n", old)
	}
	running := runningRows(reply)
	for _, line := range running {
		fmt.Println("  running " + line)
	}
	done := func() int {
		fmt.Printf("DRAINED %s: no job runs there and none will start; when the work is done: fab node return %s --gen %s\n", node, node, gen)
		return 0
	}
	if len(running) == 0 {
		return done()
	}
	if noWait {
		fmt.Printf("held; %d job(s) still running there finish on their own (fab node status %s)\n", len(running), node)
		return 0
	}
	if waitS < 0 {
		waitS = settingInt(reply, "node.drain_wait_s", 1800)
	}
	poll := time.Duration(max(settingInt(reply, "node.drain_poll_s", 30), 1)) * time.Second
	deadline := nodeNow().Add(time.Duration(waitS) * time.Second)
	fmt.Printf("waiting up to %ds for %d job(s) to finish (node.drain_wait_s; --within S)\n", waitS, len(running))
	for nodeNow().Before(deadline) {
		nodeSleep(min(poll, time.Until(deadline)+time.Millisecond))
		status, err := nodeDrainCall(binding, map[string]any{"action": "status", "node": node})
		if err != nil {
			return answerErr(err)
		}
		if now := fabd.Str(status["gen"]); now != gen {
			if now == "" {
				errf("node %s: the drain hold of %s ended before its jobs did (cleared or expired); nothing holds it now", node, gen)
			} else {
				errf("node %s: generation %s holds it now, not %s; that drain's owner returns it", node, now, gen)
			}
			return 1
		}
		if len(runningRows(status)) == 0 {
			return done()
		}
	}
	errf("node %s: still running after %ds; it stays held and they finish on their own:", node, waitS)
	status, err := nodeDrainCall(binding, map[string]any{"action": "status", "node": node})
	if err == nil {
		for _, line := range runningRows(status) {
			errf("  running %s", line)
		}
	}
	return 2
}

func nodeReturn(binding *fabd.Binding, node, gen string) int {
	status, err := nodeDrainCall(binding, map[string]any{"action": "status", "node": node})
	if err != nil {
		return answerErr(err)
	}
	current := fabd.Str(status["gen"])
	if current == "" {
		return die(fmt.Sprintf("fab node return: %s is under no drain hold (%s); nothing to return", node, holdLine(node, status)))
	}
	if gen == "" {
		gen = current
	}
	if gen != current {
		if !holdGens(status)[gen] {
			errf("node return: generation %s no longer holds %s; %s does: its own return clears it", gen, node, current)
			return fabd.ExitRefused
		}
		if _, err := nodeDrainCall(binding, map[string]any{"action": "return", "node": node, "gen": gen, "canary_job": "none"}); err != nil {
			answerErr(err)
			errf("node return: fabd refused the return; %s stays held (generation %s)", node, gen)
			return 1
		}
		fmt.Printf("RETURNED %s: generation %s cleared; it stood under the hold on top, so no probe or canary ran\n", node, gen)
		return 0
	}
	held := func(why string) int {
		errf("node return: %s; %s stays held (generation %s)", why, node, gen)
		return 1
	}
	if running, what := returnWaitsOn(status); len(running) > 0 {
		code := held(fmt.Sprintf("%d %s still run there (fab node status %s)", len(running), what, node))
		for _, line := range running {
			errf("  running %s", line)
		}
		return code
	}
	probe := settingWords(status, "node.return_probe", node)
	if len(probe) == 0 {
		return held("node.return_probe names no probe")
	}
	fmt.Printf("probe: %s (FAB_FORCE=1)\n", strings.Join(probe, " "))
	code, err := nodeProbe(probe, gen)
	if err != nil {
		return held(fmt.Sprintf("the probe did not run: %v", err))
	}
	if code != 0 {
		return held(fmt.Sprintf("the probe failed (exit %d)", code))
	}
	command := settingWords(status, "node.return_canary_command", node)
	if len(command) == 0 {
		return held("node.return_canary_command names no command")
	}
	if binding.Project == "" || binding.Repo == "" {
		return held("no project is bound for the canary job: run from a project checkout, or --client-root")
	}
	cores := max(settingInt(status, "node.return_canary_cores", 1), 1)
	submitted, err := fabd.Call(binding, proto.Request{Op: "job.submit", Fields: map[string]any{
		"project": binding.Project, "repo": binding.Repo, "argv": command, "min_cores": cores, "max_cores": cores,
		"placement":    map[string]any{"host": node, "strict": "fab node return canary " + gen},
		"drain_canary": gen,
	}}, "", 0)
	if err != nil {
		answerErr(err)
		return held("the canary job was not accepted")
	}
	jobID := fabd.Str(submitted["job"])
	fmt.Printf("canary: %s on %s: %s\n", jobID, node, strings.Join(command, " "))
	waitS := settingInt(status, "node.return_canary_wait_s", 900)
	poll := time.Duration(max(min(settingInt(status, "node.drain_poll_s", 30), 5), 1)) * time.Second
	deadline := nodeNow().Add(time.Duration(waitS) * time.Second)
	var job map[string]any
	for {
		got, err := fabd.CallRetrying(binding, proto.Request{Op: "job.get", Fields: map[string]any{"project": binding.Project, "job": jobID}}, "")
		if err != nil {
			answerErr(err)
			return held("the canary could not be read")
		}
		job, _ = got["job"].(map[string]any)
		if fabd.Truthy(job["terminal"]) {
			break
		}
		if !nodeNow().Before(deadline) {
			return held(fmt.Sprintf("canary %s did not finish within %ds (node.return_canary_wait_s); fab job cancel %s if it never will", jobID, waitS, jobID))
		}
		nodeSleep(poll)
	}
	if fabd.Str(job["state"]) != "SUCCEEDED" {
		return held(fmt.Sprintf("canary %s ended %s (exit %s)", jobID, fabd.Str(job["state"]), fabd.PyStr(job["exit_code"])))
	}
	if _, err := nodeDrainCall(binding, map[string]any{"action": "return", "node": node, "gen": gen, "canary_job": jobID,
		"probe": map[string]any{"argv": probe, "exit": 0}}); err != nil {
		answerErr(err)
		return held("fabd refused the return")
	}
	fmt.Printf("RETURNED %s: probe ok, canary %s ok, generation %s cleared; fab places work there again\n", node, jobID, gen)
	return 0
}
