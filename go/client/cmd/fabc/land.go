package main

// `fab land` and `fab agreement publish`: a port of cmd_land and cmd_agreement.
// `fab land log` reads the ledger: rows, and a count per outcome that the row
// limit doesn't cut.

import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/landremedy"
	"github.com/akapug/fleet/client/internal/proto"
)

const landUsage = "usage: fab land (--tip SHA | --ref REF) [--repo DIR] [--lane-ref REF] [--env NAME] [--modules M,M] " +
	"[--agreement-ref JSON] [--key K] [--host H] [--role R] [--detach] [--json] [--dry-run] | fab land status OP [--wait] [--json] | fab land resume OP --key K [--detach] [--json] | fab land --branches [--repo DIR] | fab land log [--since EPOCH] [--limit N] [--json]"

const agreementFormat = "fab: agreement publish expects a JSON file {\"record\": \"<record text>\", \"signature\": \"<SSHSIG over the record text>\"} " +
	"where the record text is a JSON object with fields v,domain,agreement_id,version,state,project,repo,tip,tree,seats,authors,room,issued_at; " +
	"example: {\"record\": \"{\\\"v\\\":1,\\\"domain\\\":\\\"meld\\\",\\\"agreement_id\\\":\\\"ag-1\\\",\\\"version\\\":1,\\\"state\\\":\\\"AGREED\\\",\\\"project\\\":\\\"P\\\",\\\"repo\\\":\\\"R\\\",\\\"tip\\\":\\\"<40-hex>\\\",\\\"tree\\\":\\\"<40-hex>\\\",\\\"seats\\\":[\\\"seat-a\\\",\\\"seat-b\\\"],\\\"authors\\\":[\\\"seat-a\\\"],\\\"room\\\":\\\"meld-x\\\",\\\"issued_at\\\":\\\"2026-11-06T00:00:00Z\\\"}\", \"signature\": \"<SSHSIG>\"}"

// landSpelling is the land command's one spelling, whichever front ran this client: the guide, a sealed
// review's next step and fab --help all say `fab land` (naive r7 task 8 met two). The standalone `land`
// front serves the same verb and says so in its help; naming the front typed (fleet/naive5) gave each
// front its own spelling, and so two in one person's day.
func landSpelling() string { return "fab land" }

func landHelp() string { return landUsage }

func cmdLand(argv []string) int {
	if len(argv) > 0 && (argv[0] == "status" || argv[0] == "resume") {
		return cmdLandOperation(argv[0], argv[1:])
	}
	if len(argv) > 0 && argv[0] == "log" {
		return cmdLandLog(argv[1:])
	}
	values := map[string]string{}
	found := map[string]bool{}
	var err error
	for _, name := range []string{"--client-root", "--project", "--fabd-repo", "--repo", "--ref", "--tip", "--lane-ref",
		"--key", "--host", "--role", "--env", "--modules", "--agreement-ref"} {
		var value string
		var ok bool
		if value, ok, argv, err = take(argv, name); err != nil {
			return die(err.Error())
		}
		values[name], found[name] = value, ok
	}
	detach, argv := flag(argv, "--detach")
	dryRun, argv := flag(argv, "--dry-run")
	asJSON, argv := flag(argv, "--json")
	quiet, argv := flag(argv, "--quiet")
	branches, argv := flag(argv, "--branches")
	listBranches, argv := flag(argv, "--list-branches")
	branches = branches || listBranches
	ref, tip := values["--ref"], values["--tip"]
	if branches {
		if dryRun || detach || asJSON || quiet {
			return die("fab: land --branches lists local refs only; use --repo DIR without landing options")
		}
		for name, provided := range found {
			if provided && name != "--repo" {
				return die("fab: land --branches does not take " + name + "; use --repo DIR only")
			}
		}
		if len(argv) > 0 {
			return die(fmt.Sprintf("fab: land --branches: unexpected argument %q\n%s", argv[0], landHelp()))
		}
		repoDir := values["--repo"]
		if repoDir == "" {
			repoDir = "."
		}
		out, err := fabd.Git(repoDir, "for-each-ref", "--format=%(refname:short) %(objectname)", "refs/heads/")
		if err != nil {
			return die(err.Error())
		}
		if strings.TrimSpace(out) == "" {
			fmt.Println("no local branches")
			return 0
		}
		for _, line := range strings.Split(strings.TrimSpace(out), "\n") {
			name, sha, _ := strings.Cut(line, " ")
			// The whole sha: a review names its tip in full (meld invite --tip), and naive r6 task 12 had to ask git for it.
			fmt.Printf("branch %s %s\n", name, sha)
		}
		fmt.Println("land one with: " + landSpelling() + " --repo DIR --ref <branch>")
		return 0
	}
	if len(argv) > 0 {
		return die(fmt.Sprintf("fab: land: unexpected argument %q; name exactly one of --tip SHA or --ref REF\n%s", argv[0], landHelp()))
	}
	if ref != "" && tip != "" {
		return die("fab: land needs exactly one of --tip SHA or --ref REF, not both; drop one\n" + landHelp())
	}
	if ref == "" && tip == "" {
		return die("fab: land needs exactly one of --tip SHA or --ref REF; name one\n" + landHelp())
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
		return die("fab: no project and repo bound (--project and --fabd-repo, or the client root)")
	}
	repoDir := values["--repo"]
	if ref != "" {
		if strings.HasPrefix(ref, "-") {
			return die(fmt.Sprintf("fab: --ref %q cannot begin with '-'", ref))
		}
		if repoDir == "" {
			repoDir = "."
		}
		if tip, err = fabd.Git(repoDir, "rev-parse", "--verify", "--end-of-options", ref+"^{commit}"); err != nil {
			return die(err.Error())
		}
	}
	var agreementRef map[string]any
	if found["--agreement-ref"] {
		if err := json.Unmarshal([]byte(values["--agreement-ref"]), &agreementRef); err != nil || agreementRef == nil {
			return die("fab: --agreement-ref needs the published JSON object {domain,id,version,hash}")
		}
	}
	if dryRun {
		if detach || found["--key"] || found["--lane-ref"] || found["--modules"] || found["--host"] || found["--role"] || found["--agreement-ref"] {
			return die("land: --dry-run previews target/range only; job, selection and placement options are not evaluated")
		}
		if project != binding.Project || repoID != binding.Repo {
			errf("land: REFUSED CLIENT_BINDING_MISMATCH: %s", landremedy.Attach("CLIENT_BINDING_MISMATCH",
				"dry-run project/repo must match the client binding", tip, ""))
			return 2
		}
		fields := map[string]any{"project": project, "repo": repoID, "tip": tip, "kind": "LAND", "dry_run": true}
		if env := values["--env"]; env != "" {
			fields["env"] = env
		}
		if repoDir != "" {
			remotes, err := fabd.Git(repoDir, "remote", "-v")
			if err != nil {
				return die(err.Error())
			}
			urls := []string{}
			for _, line := range strings.Split(remotes, "\n") {
				_, url, ok := strings.Cut(line, "\t")
				if ok && strings.HasSuffix(url, " (push)") {
					urls = append(urls, strings.TrimSuffix(url, " (push)"))
				}
			}
			fields["expected_remotes"] = urls
		}
		reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.submit", Fields: fields}, "")
		if err != nil {
			return classifyJobErr(err)
		}
		// No remote is a plan only when the project names no remote forge: the land then advances fabd's held copy.
		heldCopy := fabd.Str(reply["remote"]) == "" && fabd.Str(reply["forge"]) != "" && fabd.Str(reply["forge"]) != "git" &&
			fabd.Str(reply["forge"]) != "github"
		// A target the land makes (land.create_target on, no such ref yet) has no base: its range is the tip alone.
		creates := reply["creates_target"] == true && fabd.Str(reply["base"]) == "" && fabd.Str(reply["range"]) == tip
		if reply["dry_run"] != true || (fabd.Str(reply["remote"]) == "" && !heldCopy) || fabd.Str(reply["target_ref"]) == "" ||
			fabd.Str(reply["tip"]) != tip || (!creates && (fabd.Str(reply["base"]) == "" ||
			fabd.Str(reply["range"]) != fabd.Str(reply["base"])+".."+tip)) {
			return die("land: invalid backend dry-run plan; no submission was made")
		}
		if asJSON {
			dumpCompact(reply)
		} else {
			remote := fabd.Str(reply["remote"])
			if heldCopy {
				remote = "none (forge " + fabd.Str(reply["forge"]) + ": the land advances fabd's held copy)"
			}
			branch := fabd.Str(reply["target_ref"])
			switch fabd.Str(reply["target_source"]) {
			case "default":
				branch += " (the default land.target_ref; this project sets none)"
			case "env":
				branch += " (--env " + values["--env"] + ")"
			}
			// What the land does to that branch where it lands, never in this checkout: `--branches` lists the checkout's own
			// branches, and a main there says nothing of the target's (naive r11 #3: "not there yet" beside a listed main).
			where := "on the forge"
			if heldCopy {
				where = "in fabd's held copy"
			}
			short := func(sha string) string { return sha[:min(12, len(sha))] }
			if creates {
				branch += fmt.Sprintf(": creates it at %s %s, which has no such branch yet (land.create_target is on); a branch of that name "+
					"in your checkout is not the target", short(tip), where)
			} else {
				branch += fmt.Sprintf(": fast-forwards it %s from %s to %s", where, short(fabd.Str(reply["base"])), short(tip))
			}
			fmt.Printf("DRY RUN (target, range and agreement; no mutation)\nremote %s\nbranch %s\nrange %s\n%s\n",
				remote, branch, fabd.Str(reply["range"]), fabd.Str(reply["eligibility"]))
			fmt.Printf("dry run: would push %s to %s %s (preview only)\n", tip,
				remote, fabd.Str(reply["target_ref"]))
			fmt.Println("stopped: no source shipped, no job submitted, nothing pushed")
		}
		return 0
	}
	key := values["--key"]
	minted := key == ""
	if minted {
		key = fabd.NewKey()
	}
	say := func(string) {}
	if !quiet {
		note := ""
		if minted {
			note = " (minted; a rerun without --key is a new job)"
		}
		errf("key %s%s", key, note)
		say = func(m string) { errf("%s", m) }
	}
	if repoDir != "" {
		if _, err := fabd.ShipSource(binding, repoDir, project, repoID, tip, say); err != nil {
			return classifyTestErr(err, key)
		}
	}
	fields := map[string]any{"project": project, "repo": repoID, "key": key, "tip": tip, "kind": "LAND"}
	if agreementRef != nil {
		fields["agreement_ref"] = agreementRef
	}
	if lane := values["--lane-ref"]; lane != "" {
		fields["ref"] = lane
	}
	if env := values["--env"]; env != "" {
		fields["env"] = env
	}
	if modules := values["--modules"]; modules != "" {
		named := []string{}
		for _, word := range strings.Split(modules, ",") {
			if word != "" {
				named = append(named, word)
			}
		}
		fields["modules"] = named
	}
	placement := map[string]any{}
	for _, name := range []string{"host", "role"} {
		if value := values["--"+name]; value != "" {
			placement[name] = value
		}
	}
	if len(placement) > 0 {
		fields["placement"] = placement
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.submit", Fields: fields}, key)
	if err != nil {
		return classifyTestErr(err, key)
	}
	if operation := fabd.Str(reply["land_operation"]); operation != "" {
		if !quiet {
			suffix := ""
			if fabd.Truthy(reply["replayed"]) {
				suffix = " REPLAYED"
			}
			errf("land operation %s%s", operation, suffix)
		}
		if detach {
			dumpCompact(map[string]any{"land_operation": operation, "current_candidate_job": reply["current_candidate_job"],
				"job": reply["job"], "project": reply["project_id"], "key": key, "state": reply["state"]})
			return 0
		}
		return finishLandOperation(binding, project, repoID, operation, asJSON, quiet, key)
	}
	jobID, projectID := fabd.Str(reply["job"]), fabd.Str(reply["project_id"])
	if !quiet {
		suffix := ""
		if fabd.Truthy(reply["replayed"]) {
			suffix = " REPLAYED"
		}
		errf("job %s %s%s", jobID, fabd.PyStr(reply["state"]), suffix)
	}
	if detach {
		fmt.Println(pyJSON(pyOrdered{{"job", reply["job"]}, {"project", reply["project_id"]}, {"key", key}, {"state", reply["state"]}}, 0))
		return 0
	}
	job, err := fabd.Follow(binding, projectID, jobID, quiet)
	if err != nil {
		return classifyTestErr(err, key)
	}
	switch {
	case asJSON:
		dumpCompact(job)
		if land, _ := job["land"].(map[string]any); fabd.Str(job["state"]) == "SUCCEEDED" {
			if answer, _ := land["red"].(map[string]any); answer != nil {
				postFlakes(job, answer) // the notice rides every answer shape it can; its delivery id folds a repeat
			}
		}
	case fabd.Str(job["state"]) == "SUCCEEDED":
		land, _ := job["land"].(map[string]any)
		if kind := fabd.Str(land["qualification_kind"]); kind != "" {
			fmt.Printf("qualification %s (tests not observed)\n", kind)
		}
		fmt.Printf("LANDED %s on %s\n", fabd.Str(job["tip"]), fabd.Str(land["target_ref"]))
		// A red the land answered (land/red.py): already red on main, or passed alone. Said, never hidden in the LANDED line.
		if answer, _ := land["red"].(map[string]any); fabd.Str(answer["said"]) != "" {
			fmt.Printf("red answered: %s\n", fabd.Str(answer["said"]))
			postFlakes(job, answer)
		}
	default:
		fmt.Printf("NOT LANDED %s: %s\n", fabd.Str(job["tip"]), fabd.PyStr(job["reason"]))
	}
	return fabd.ExitFor(job)
}

func cmdLandLog(argv []string) int {
	values := map[string]string{}
	var err error
	for _, name := range []string{"--client-root", "--project", "--fabd-repo", "--since", "--limit"} {
		var value string
		if value, _, argv, err = take(argv, name); err != nil {
			return die(err.Error())
		}
		values[name] = value
	}
	asJSON, argv := flag(argv, "--json")
	if len(argv) > 0 {
		return die(fmt.Sprintf("fab: land log: unexpected argument %q; name only --since EPOCH or --limit N\n%s", argv[0], landHelp()))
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
	fields := map[string]any{"project": project}
	if repoID != "" {
		fields["repo"] = repoID
	}
	for flagName, field := range map[string]string{"--since": "since", "--limit": "limit"} {
		if text := values[flagName]; text != "" {
			number, err := strconv.ParseInt(text, 10, 64)
			if err != nil {
				return die("fab: " + flagName + " needs a whole number, not " + text)
			}
			fields[field] = number
		}
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "land.log", Fields: fields}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	rows, _ := reply["rows"].([]any)
	counts, _ := reply["counts"].(map[string]any)
	if asJSON {
		if rows == nil {
			rows = []any{}
		}
		if counts == nil {
			counts = map[string]any{}
		}
		dumpCompact(map[string]any{"rows": rows, "counts": counts})
		return 0
	}
	if len(rows) == 0 && len(counts) == 0 {
		fmt.Println("no lands recorded")
		return 0
	}
	for _, raw := range rows {
		row, _ := raw.(map[string]any)
		tip := fabd.Str(row["tip"])
		if len(tip) > 12 {
			tip = tip[:12]
		}
		outcome, detail := fabd.Str(row["outcome"]), fabd.Str(row["detail"])
		if detail == outcome {
			detail = ""
		}
		fmt.Println(strings.TrimRight(fmt.Sprintf("%s %s %s %s", landLogTime(row["at"]), outcome, tip, detail), " "))
	}
	words := make([]string, 0, len(counts))
	for word := range counts {
		words = append(words, word)
	}
	sort.Strings(words)
	for _, word := range words {
		fmt.Printf("%s %s\n", fabd.PyStr(counts[word]), word)
	}
	return 0
}

// landLogTime is a ledger row's time in this machine's local zone (naive r9 task 8 read a raw epoch); a value that is not a
// number prints as fabd sent it. --since still takes the epoch the --json rows carry.
func landLogTime(at any) string {
	if secs, ok := fabd.NumIntOK(at); ok {
		return time.Unix(secs, 0).Local().Format("2006-01-02 15:04:05 MST")
	}
	return fabd.PyStr(at)
}

// cmdAgreement is `fab agreement publish --file F`: the signed record fleetd's
// meld returned, as {"record":..,"signature":..}.
func cmdAgreement(argv []string) int {
	if len(argv) == 0 || argv[0] != "publish" {
		return die("usage: fab agreement publish --file FILE [--project P --fabd-repo R]")
	}
	argv = argv[1:]
	values := map[string]string{}
	var err error
	for _, name := range []string{"--client-root", "--file", "--project", "--fabd-repo"} {
		var value string
		if value, _, argv, err = take(argv, name); err != nil {
			return die(err.Error())
		}
		values[name] = value
	}
	if values["--file"] == "" || len(argv) > 0 {
		return die("usage: fab agreement publish --file FILE [--project P --fabd-repo R]")
	}
	binding, err := fabd.Bind(values["--client-root"])
	if err != nil {
		return die(err.Error())
	}
	body, err := os.ReadFile(values["--file"])
	if err != nil {
		return die(err.Error() + "\n" + agreementFormat)
	}
	var doc struct {
		Record    string `json:"record"`
		Signature string `json:"signature"`
	}
	if err := json.Unmarshal(body, &doc); err != nil {
		return die("fab: " + values["--file"] + " is not a signed record: " + err.Error() + "\n" + agreementFormat)
	}
	if strings.TrimSpace(doc.Record) == "" || strings.TrimSpace(doc.Signature) == "" {
		return die("fab: " + values["--file"] + " lacks a non-empty \"record\" or \"signature\"\n" + agreementFormat)
	}
	project, repoID := values["--project"], values["--fabd-repo"]
	if project == "" {
		project = binding.Project
	}
	if repoID == "" {
		repoID = binding.Repo
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "agreement.publish", Fields: map[string]any{
		"project": project, "repo": repoID, "record": doc.Record, "signature": doc.Signature,
	}}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	dumpCompact(map[string]any{"state": reply["state"], "tip": reply["tip"], "agreement_ref": reply["agreement_ref"], "replayed": reply["replayed"]})
	return 0
}

var roomName = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`)

// flakePoster is the command a flake's first sighting is posted through: the seat's own `fleet`, as itself.
var flakePoster = func(room, text string) ([]byte, error) {
	return exec.Command("fleet", "chat", "post", "--room", room, "--", text).CombinedOutput()
}

// postFlakes posts a flaky test's FIRST sighting (fabd's land_flakes, land/red.py) to the project's land.red.flake_room, so
// it gets cured. Once: a test fabd has seen flake before is not in first_flakes. A post that fails is said, never fatal.
func postFlakes(job map[string]any, answer map[string]any) {
	room := fabd.Str(answer["flake_room"])
	first, _ := answer["first_flakes"].([]any)
	if room == "" || len(first) == 0 {
		return
	}
	if !roomName.MatchString(room) {
		errf("land: land.red.flake_room %q is no room name; the flake was not posted", room)
		return
	}
	// At-least-once (integrator ruling 11-06): a lost or replayed answer may post again, so each flake carries a delivery
	// id, the land job and the test, by which a reader or a later dedupe folds the duplicates. No exactly-once at the chat door.
	names, ids := []string{}, []string{}
	for _, test := range first {
		names = append(names, fabd.Str(test))
		ids = append(ids, "land-flake:"+fabd.Str(job["job_id"])+":"+fabd.Str(test))
	}
	text := fmt.Sprintf("[ACT] flaky test, first seen landing %s: %s. It failed beside the land's other tests and passed alone; "+
		"the land went on. %s delivery: %s", fabd.Str(job["tip"]), strings.Join(names, ", "), fabd.Str(answer["said"]), strings.Join(ids, " "))
	if out, err := flakePoster(room, text); err != nil {
		errf("land: the flake was not posted to %s: %v %s", room, err, strings.TrimSpace(string(out)))
		return
	}
	errf("land: flake posted to %s", room)
}
