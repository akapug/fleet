package main

// Gate and CI spellings use native TEST/receipt/LAND owners. They do not fold
// old ledgers, manufacture review consent, or maintain another train queue.
import (
	"fmt"
	"os"
	"os/exec"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const gateUsage = "usage: fab gate [run] [--repo DIR] [--plan] [--json] | list [--limit N] [--json] | show RECEIPT [--json]\nlist and show read the shared receipt ledger here (gateread.go); a gate run is the release's fab front (fabd/gate.py), which writes that ledger. Native observed TEST runs/history are fab ci run and fab ci.\n"
const ciUsage = "usage: fab ci [--limit N] [--before ROW] [--json] | show JOB | run [native fab test options]\nReads native job history, not a keeper verdict; an empty or incomplete page never means green. Use fab ci trunk through the release front for the canonical trunk keeper (land/keeper.py). Old ledger imports are not implemented.\n"
const deriveUsage = "usage: fab derive [--limit N] [--before ROW] [--json] | status OP [--json]\nReads native LAND jobs/operations without upgrading job success, old receipts or absent review evidence into LANDED.\n"
const cellUsage = "usage: fab cell status | join|send --profile NAME [transport arguments]\nOptional explicit FAB_CELL_BIN (legacy MELD_CELL_BIN) transport; never discovers a signer or reads credentials. No transport means OFF, not an attestation.\n"
const modulesUsage = "usage: fab modules [view] [--repo DIR] [--tip REF] [--json]\nTracked Python module census, not the old ownership/debt registry.\n"
const testsetUsage = "usage: fab testset --changed BASE|--merge-base TARGET|--map [--repo DIR] [--tip REF] [--json]\nUses land's selector. A selection is not execution; --map reports runtime coverage UNKNOWN without a complete witness.\n"
const composeUsage = "usage: fab compose --base REF --car ROWID:REF [--car ROWID:REF ...] [--repo DIR] [--project P --fabd-repo R] [--json]\nStrict native patch composition preview in the bound project's configured scope; creates immutable objects only, never resets a room, moves refs, signs reviews, qualifies or publishes. Labels are not approval. Legacy --apply/--activate require the native LAND owner, not this preview.\n"

func cmdGate(args []string) int {
	if len(args) > 0 {
		switch args[0] {
		case "list":
			return cmdGateList(args[1:])
		case "show":
			return cmdGateShow(args[1:])
		}
	}
	// A clients-only try copy must not silently replace the canonical gate's
	// receipt semantics with TEST jobs when its release script is absent.
	return die("fab gate: use the release's fab front for the canonical declared gate and shared receipt ledger (fabd/gate.py); observed TEST runs/history are fab ci run and fab ci")
}

func cmdCI(args []string) int {
	if len(args) > 0 {
		switch args[0] {
		case "show":
			return gateShow(args[1:])
		case "run":
			// Observed TEST execution stays distinct from declared gate receipts.
			return cmdTestObserved(args[1:], "TEST", true)
		case "trunk":
			return die("fab ci trunk: use the release's fab front, which serves the canonical trunk keeper (land/keeper.py); bare fab ci reads TEST history")
		}
	}
	return gateJobs(args, "TEST")
}

func cmdDerive(args []string) int {
	if len(args) > 0 && args[0] == "status" {
		return cmdLandOperation("status", args[1:])
	}
	return gateJobs(args, "LAND")
}

// gateJobs is a bounded page of the real queue, not another verdict/receipt
// store. Unknown, missing, zero-run and stale results remain exactly as stored.
func gateJobs(args []string, kind string) int {
	root, _, args, err := take(args, "--client-root")
	if err != nil {
		return die(err.Error())
	}
	project, _, args, err := take(args, "--project")
	if err != nil {
		return die(err.Error())
	}
	repo, _, args, err := take(args, "--fabd-repo")
	if err != nil {
		return die(err.Error())
	}
	limit, found, args, err := take(args, "--limit")
	if err != nil {
		return die(err.Error())
	}
	before, beforeFound, args, err := take(args, "--before")
	if err != nil {
		return die(err.Error())
	}
	_, args = flag(args, "--json")
	if len(args) != 0 {
		return die("fab: unknown native history option " + args[0])
	}
	fields := map[string]any{"kind": kind}
	if beforeFound {
		n, err := strconv.ParseInt(before, 10, 64)
		if err != nil || n <= 0 {
			return die("fab: --before needs a positive row cursor")
		}
		fields["before"] = n
	}
	if found {
		n, err := strconv.Atoi(limit)
		if err != nil || n <= 0 {
			return die("fab: --limit needs a positive integer")
		}
		fields["limit"] = n
	}
	binding, err := fabd.Bind(root)
	if err != nil {
		return die(err.Error())
	}
	if project == "" {
		project = binding.Project
	}
	if repo == "" {
		repo = binding.Repo
	}
	if project == "" || repo == "" {
		return die("fab: history needs a bound project and repo")
	}
	fields["project"], fields["repo"] = project, repo
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.list", Fields: fields}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	if _, ok := reply["jobs"].([]any); !ok {
		return die("fab: invalid native job history; no verdict claimed")
	}
	// Keep pagination and scope. A page's absence is never all-clear.
	dumpIndent1(reply)
	return 0
}

func gateShow(args []string) int {
	_, args = flag(args, "--json")
	if len(args) == 0 || strings.HasPrefix(args[0], "-") {
		return die("fab: show needs a native job id")
	}
	rest := args[1:]
	for _, name := range []string{"--project", "--client-root"} {
		var err error
		_, _, rest, err = take(rest, name)
		if err != nil {
			return die(err.Error())
		}
	}
	if len(rest) > 0 {
		return die("fab: unknown show option " + rest[0])
	}
	return cmdJob(append([]string{"get"}, args...))
}

// Inspections call the authenticated native selector/patch owner. They never
// import candidate code or gen1, and cannot submit jobs, sign, or move refs.
func cmdInspect(verb string, args []string) int {
	if verb == "modules" && len(args) > 0 && args[0] == "view" {
		args = args[1:]
	}
	values := map[string]string{}
	for _, name := range []string{"--client-root", "--project", "--fabd-repo", "--repo", "--tip", "--base", "--changed", "--merge-base"} {
		value, found, rest, err := take(args, name)
		if err != nil {
			return die(err.Error())
		}
		if found {
			values[name] = value
		}
		args = rest
	}
	asJSON, args := flag(args, "--json")
	mapping, args := flag(args, "--map")
	cars := []string{}
	rest := []string{}
	for i := 0; i < len(args); i++ {
		if args[i] != "--car" {
			rest = append(rest, args[i])
			continue
		}
		if i+1 >= len(args) {
			return die("fab compose: --car needs ROWID:REF")
		}
		i++
		cars = append(cars, args[i])
	}
	if len(rest) > 0 {
		return die("fab " + verb + ": unknown option " + rest[0])
	}
	for name := range values {
		if name == "--base" && verb != "compose" || (name == "--changed" || name == "--merge-base") && verb != "testset" {
			return die("fab " + verb + ": unexpected " + name)
		}
	}
	if verb != "compose" && len(cars) > 0 || verb != "testset" && mapping {
		return die("fab " + verb + ": options belong to another inspection")
	}
	if verb == "compose" && (values["--base"] == "" || len(cars) == 0 || values["--tip"] != "") {
		return die(composeUsage)
	}
	if verb == "testset" {
		n := 0
		if values["--changed"] != "" {
			n++
		}
		if values["--merge-base"] != "" {
			n++
		}
		if mapping {
			n++
		}
		if n != 1 {
			return die(testsetUsage)
		}
	}
	binding, err := fabd.Bind(values["--client-root"])
	if err != nil {
		return die(err.Error())
	}
	project, repoID := values["--project"], values["--fabd-repo"]
	if project == "" {
		project = binding.Project
	}
	if repoID == "" {
		repoID = binding.Repo
	}
	if project == "" || repoID == "" {
		return die("fab: inspection needs a bound project and repo")
	}
	repo := values["--repo"]
	if repo == "" {
		repo = "."
	}
	if _, err := fabd.Git(repo, "rev-parse", "--show-toplevel"); err != nil {
		return die(notACheckout(values["--repo"]))
	}
	ship := func(ref string) (string, error) {
		sha, err := fabd.Git(repo, "rev-parse", "--verify", "--end-of-options", ref+"^{commit}")
		if err == nil {
			_, err = fabd.ShipSource(binding, repo, project, repoID, sha, func(string) {})
		}
		return sha, err
	}
	fields := map[string]any{"project": project, "repo": repoID}
	op := "modules.list"
	if verb == "compose" {
		op = "patch.preview"
		base, err := ship(values["--base"])
		if err != nil {
			return classifyJobErr(err)
		}
		fields["base"] = base
		members := []any{}
		for _, raw := range cars {
			row, ref, ok := strings.Cut(raw, ":")
			if !ok || row == "" || ref == "" {
				return die("fab compose: --car needs ROWID:REF")
			}
			sha, err := ship(ref)
			if err != nil {
				return classifyJobErr(err)
			}
			members = append(members, map[string]any{"row": row, "tip": sha})
		}
		fields["cars"] = members
	} else {
		ref := values["--tip"]
		if ref == "" {
			ref = "HEAD"
		}
		tip, err := ship(ref)
		if err != nil {
			return classifyJobErr(err)
		}
		fields["tip"] = tip
		if verb == "testset" {
			op = "select.inspect"
			if mapping {
				fields["map"] = true
			} else {
				field, ref := "base", values["--changed"]
				if ref == "" {
					field, ref = "merge", values["--merge-base"]
				}
				base, err := ship(ref)
				if err != nil {
					return classifyJobErr(err)
				}
				fields[field] = base
			}
		}
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: op, Fields: fields}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	if verb == "compose" || mapping || asJSON {
		dumpIndent1(reply)
	} else {
		modules, ok := reply["modules"].([]any)
		if !ok {
			return die("fab: invalid native selection")
		}
		for _, module := range modules {
			fmt.Println(fabd.Str(module))
		}
	}
	if verb == "testset" && !mapping {
		modules, ok := reply["modules"].([]any)
		if !ok {
			return die("fab: invalid native selection")
		}
		if len(modules) == 0 {
			return 3
		}
		fmt.Fprintln(os.Stderr, "selection only; tests not run; runtime coverage UNKNOWN")
	}
	return 0
}

func cmdCell(args []string) int {
	if len(args) == 0 {
		return die(cellUsage)
	}
	binary := os.Getenv("FAB_CELL_BIN")
	if binary == "" {
		binary = os.Getenv("MELD_CELL_BIN")
	}
	switch args[0] {
	case "status":
		if len(args) != 1 {
			return die("fab cell status takes no arguments")
		}
		if binary == "" {
			fmt.Println("optional a2a transport OFF (no FAB_CELL_BIN); no attestation or anchor checked")
			return 0
		}
		path, err := exec.LookPath(binary)
		if err != nil {
			return die("fab cell: configured transport unavailable: " + err.Error())
		}
		fmt.Println("optional a2a transport configured: " + path + "; no attestation or anchor checked")
		return 0
	case "join", "send":
		profile, found, _, err := take(args[1:], "--profile")
		if err != nil {
			return die(err.Error())
		}
		// Ambient owner profiles cannot authorize signing. Deliberate identity
		// is carried to the optional signer, as the old task/3049 fix required.
		if !found || strings.TrimSpace(profile) == "" {
			return die("fab cell: name --profile explicitly; ambient profiles are not signing authority")
		}
		if binary == "" {
			return die("fab cell: optional transport OFF (no FAB_CELL_BIN)")
		}
		cmd := exec.Command(binary, args...)
		cmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr
		if err := cmd.Run(); err != nil {
			if code, ok := err.(*exec.ExitError); ok {
				return code.ExitCode()
			}
			return die("fab cell: " + err.Error())
		}
		return 0
	}
	return die("fab cell: unknown verb; " + cellUsage)
}
