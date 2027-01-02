package fabclient

import (
	"encoding/json"
	"fmt"
	"os"
	"sort"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
)

const inputUsage = "usage: fab input drop <sha256> [--project P] [--repo ID] [--host H] [--dry-run] [--json] [--client-root DIR]\n" +
	"fab input drop: end one kept input immediately on the hub and reachable nodes (refused while a live job holds it).\n" +
	"--dry-run: says what a drop would answer and what holds the input, changes nothing, needs only the right to read; exit 1 if it would be refused."

func cmdInput(args []string) int {
	if len(args) == 0 || wantsHelpArg(args) || args[0] == "help" {
		fmt.Println(inputUsage)
		return 0
	}
	if args[0] != "drop" {
		fmt.Fprintf(os.Stderr, "fab input: unknown subcommand %q\n%s\n", args[0], inputUsage)
		return 1
	}
	argv := append([]string(nil), args[1:]...)
	if wantsHelpArg(argv) {
		fmt.Println(inputUsage)
		return 0
	}
	b, err := nodeBinding(&argv)
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	vals, rest, err := takeFlagValues(argv, "--repo", "--host", "--node", "--key")
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	asJSON, rest := hasFlag(rest, "--json")
	dryRun, rest := hasFlag(rest, "--dry-run")
	for _, w := range rest {
		if strings.HasPrefix(w, "-") {
			fmt.Fprintf(os.Stderr, "fab input drop: unknown flag %q\n", w)
			return 1
		}
	}
	if len(rest) != 1 {
		fmt.Fprintln(os.Stderr, inputUsage)
		return 1
	}
	sha := strings.TrimSpace(rest[0])
	repo := vals["--repo"]
	if strings.Contains(repo, "/") || repo == "." || repo == ".." {
		fmt.Fprintf(os.Stderr, "fab input drop: --repo takes a repository's id, not the folder %s; leave it out and name the project (--project P), or run this in the project's folder; nothing was sent\n", repo)
		return 1
	}
	if repo == "" {
		repo = b.Repo
		// Outside a checkout a named project's binding carries the project id where the repo belongs: send none.
		if strings.HasPrefix(repo, "prj_") {
			repo = ""
		}
	}
	host := vals["--host"]
	if host == "" {
		host = vals["--node"]
	}
	reply, err := fabd.InputDrop(b, b.Project, repo, sha, host, vals["--key"], dryRun)
	if err != nil {
		code := maintAnswerErr(err)
		if repo == "" {
			fmt.Fprintln(os.Stderr, "fab input drop: this call named no repo (no checkout to read it from): add --repo ID, as `fab job get JOB` shows it for a job that used the input")
		}
		return code
	}
	if dryRun {
		if asJSON {
			out, err := json.MarshalIndent(reply, "", "  ")
			if err != nil {
				fmt.Fprintf(os.Stderr, "fab input drop: %v\n", err)
				return 1
			}
			fmt.Println(string(out))
		} else {
			fmt.Println(formatInputDropPreview(sha, b.Project, reply))
		}
		if !fabd.Truthy(reply["would_drop"]) {
			return 1
		}
		return 0
	}
	nodeNotes, nodeErrs := inputDropNodeFeedback(reply)
	incomplete := fabd.Truthy(reply["hub_kept_for_retry"])
	if c, ok := reply["complete"]; ok && !fabd.Truthy(c) {
		incomplete = true
	}
	if asJSON {
		out, err := json.MarshalIndent(reply, "", "  ")
		if err != nil {
			fmt.Fprintf(os.Stderr, "fab input drop: %v\n", err)
			return 1
		}
		fmt.Println(string(out))
		if len(nodeErrs) > 0 || incomplete {
			return 1
		}
		return 0
	}
	fmt.Println(formatInputDropLine(sha, b.Project, reply))
	for _, note := range nodeNotes {
		fmt.Fprintln(os.Stderr, note)
	}
	if len(nodeErrs) > 0 || incomplete {
		for _, line := range nodeErrs {
			fmt.Fprintln(os.Stderr, line)
		}
		if fabd.Truthy(reply["hub_kept_for_retry"]) {
			fmt.Fprintln(os.Stderr, "fab input drop: incomplete — hub copy kept so retrying drops remaining nodes")
		}
		return 1
	}
	return 0
}

func formatInputDropPreview(sha, project string, reply map[string]any) string {
	head := fmt.Sprintf("input %s (%s), dry run, nothing changed: ", sha[:12], project)
	if !fabd.Truthy(reply["would_drop"]) {
		return head + "a drop would be refused: " + fabd.Str(reply["why"])
	}
	if !fabd.Truthy(reply["found"]) {
		return head + "not on the hub; a drop would only ask the nodes"
	}
	line := head + fmt.Sprintf("would be dropped, %d blob(s) with it", fabd.NumInt(reply["blobs"]))
	if kept := fabd.NumInt(reply["shared_blobs_kept"]); kept > 0 {
		line += fmt.Sprintf(" (%d shared kept)", kept)
	}
	if asleep, _ := reply["asleep"].([]any); len(asleep) > 0 {
		names := make([]string, len(asleep))
		for i, n := range asleep {
			names[i] = fabd.Str(n)
		}
		line += "; asleep now, so the hub copy would stay for a retry: " + strings.Join(names, ", ")
	}
	return line
}

func formatInputDropLine(sha, project string, reply map[string]any) string {
	short := sha
	if len(short) > 12 {
		short = short[:12]
	}
	if !fabd.Truthy(reply["found"]) {
		return fmt.Sprintf("input %s (%s): not found on hub or nodes", short, project)
	}
	hub, _ := reply["hub"].(map[string]any)
	var hubParts []string
	if fabd.Truthy(hub["manifest_removed"]) {
		hubParts = append(hubParts, "manifest")
	}
	if nb := fabd.NumInt(hub["blobs_removed"]); nb > 0 {
		hubParts = append(hubParts, fmt.Sprintf("%d blob(s)", nb))
	}
	if fabd.Truthy(hub["tar_removed"]) {
		hubParts = append(hubParts, "tar")
	}
	hubSummary := "none"
	if fabd.Truthy(reply["hub_kept_for_retry"]) || fabd.Truthy(hub["kept_for_retry"]) {
		hubSummary = "kept for retry"
	} else if fabd.Truthy(reply["hub_kept_host_scoped"]) || fabd.Truthy(hub["kept_host_scoped"]) {
		hubSummary = "kept (--host scoped)"
	} else if len(hubParts) > 0 {
		hubSummary = strings.Join(hubParts, " + ")
	}
	if kept := fabd.NumInt(hub["shared_blobs_kept"]); kept > 0 {
		hubSummary += fmt.Sprintf(" (%d shared kept)", kept)
	}
	nb := fabd.NumInt(reply["node_blobs_removed"])
	nt := fabd.NumInt(reply["node_tars_removed"])
	return fmt.Sprintf("input %s (%s): hub removed %s; nodes removed %d blob(s), %d tar(s)", short, project, hubSummary, nb, nt)
}

func inputDropNodeFeedback(reply map[string]any) (notes, errs []string) {
	nodes, _ := reply["nodes"].(map[string]any)
	if len(nodes) == 0 {
		return nil, nil
	}
	hosts := make([]string, 0, len(nodes))
	for h := range nodes {
		hosts = append(hosts, h)
	}
	sort.Strings(hosts)
	for _, h := range hosts {
		row, _ := nodes[h].(map[string]any)
		status := fabd.Str(row["status"])
		if status == "asleep" {
			notes = append(notes, fmt.Sprintf("fab input drop: node %s skipped (asleep)", h))
		} else if status == "error" || status == "unreachable" {
			detail := fabd.Str(row["error"])
			if detail == "" {
				detail = status
			}
			errs = append(errs, fmt.Sprintf("fab input drop: node %s failed: %s", h, detail))
		}
	}
	return notes, errs
}
