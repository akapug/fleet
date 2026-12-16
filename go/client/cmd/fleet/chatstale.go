// The stale-tip check, measured where it is free: in the caller's own checkout, by the process already running there, so fleetd
// starts no git for it (the task/12265 follow-on's law, tests/fleetd/test_shaguard_free.py). A `meld invite --tip A` or a
// `meld agree ROOM A` says, in client.stale, whether this checkout holds later work on A's lane or task: commits that descend
// from an unlanded A on any branch (the lane moved on past what the reviewer was handed), and commits newer than A, outside its
// history, whose message cites a task A cites (`task/N`, or a conventional `kind(N):` scope), on the trunk or any branch. Merges
// are not counted: a merge carries work in (a batch that lands the tip cites its task too), it is not newer work. Whether the
// trunk already holds A is said too. fleetd turns it into a warning line on the invite row and the agree's output, never a
// refusal (fleetd/chatread/parts/meld.py `_stale_lines`). One project, 11-26 (row f22a3d740f1a): codex reviewed d8a95594 while its
// child 0719dcaf, the same task's cure, was already on main, and the two competing fixes cost about three rounds.
package main

import (
	"context"
	"os"
	"os/exec"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"
)

const (
	// chatStaleCap is how many later commits one read lists: enough to count a lane, never a whole trunk.
	chatStaleCap = 50
	// chatStaleSent is how many of them the facts carry; the count says the rest.
	chatStaleSent = 3
	// chatStaleBudget bounds every read of one check together: a slow checkout answers UNKNOWN, never a slow call.
	chatStaleBudget = 5 * time.Second
)

var (
	chatStaleTask  = regexp.MustCompile(`\btask/(\d+)\b`)
	chatStaleScope = regexp.MustCompile(`^[a-z][a-z0-9-]*\((\d{3,})\)!?:`)
)

// chatStaleTaskIDs is the task numbers a commit message cites: `task/N` anywhere, or the conventional scope of its subject.
func chatStaleTaskIDs(message string) []string {
	seen := map[string]bool{}
	for _, m := range chatStaleTask.FindAllStringSubmatch(message, -1) {
		seen[m[1]] = true
	}
	subject, _, _ := strings.Cut(message, "\n")
	if m := chatStaleScope.FindStringSubmatch(subject); m != nil {
		seen[m[1]] = true
	}
	out := []string{}
	for id := range seen {
		out = append(out, id)
	}
	sort.Strings(out)
	return out
}

// chatStaleTip is the review tip a meld call names: invite's --tip, or agree's second word after the verb. "" for any other call.
func chatStaleTip(words []string) string {
	if len(words) == 0 {
		return ""
	}
	switch words[0] {
	case "invite":
		for i, w := range words {
			if w == "--tip" && i+1 < len(words) && chatSha40Whole.MatchString(words[i+1]) {
				return words[i+1]
			}
		}
	case "agree":
		valued := map[string]bool{"--bar": true, "--falsifiers": true, "--findings": true, "--next": true, "--seat": true, "--room": true}
		var plain []string
		for i := 1; i < len(words); i++ {
			if valued[words[i]] {
				i++
			} else if !strings.HasPrefix(words[i], "--") {
				plain = append(plain, words[i])
			}
		}
		if len(plain) >= 2 && chatSha40Whole.MatchString(plain[1]) {
			return plain[1]
		}
	}
	return ""
}

// chatMeasureStale puts what this checkout says of the call's review tip into its client facts (client.stale).
func chatMeasureStale(fields map[string]any, words []string) {
	facts, ok := fields["client"].(map[string]any)
	if tip := chatStaleTip(words); ok && tip != "" {
		facts["stale"] = chatStaleIn("", tip)
	}
}

// chatStaleIn is client.stale for tip, measured in dir ("" is this folder).
func chatStaleIn(dir, tip string) map[string]any {
	ctx, cancel := context.WithTimeout(context.Background(), chatStaleBudget)
	defer cancel()
	git := func(args ...string) (string, bool) {
		cmd := exec.CommandContext(ctx, "git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(), "GIT_OPTIONAL_LOCKS=0")
		out, err := cmd.Output()
		return string(out), err == nil
	}
	unknown := func(why string) map[string]any { return map[string]any{"tip": tip, "state": "UNKNOWN", "why": why} }
	if _, ok := git("rev-parse", "--git-dir"); !ok {
		return unknown("this folder is no git checkout")
	}
	head, ok := git("log", "-1", "--format=%ct%x1f%B", tip+"^{commit}", "--")
	stamp, message, cut := strings.Cut(head, "\x1f")
	if !ok || !cut {
		return unknown("this checkout does not hold " + tip[:12])
	}
	tasks, trunk := chatStaleTaskIDs(message), chatStaleTrunk(git)
	landed := false
	if trunk != "" {
		_, landed = git("merge-base", "--is-ancestor", tip, trunk)
	}
	format, count := "--format=%H%x1f%ct%x1f%S%x1f%s%x1e", "--max-count="+strconv.Itoa(chatStaleCap)
	var reads [][]string
	if !landed { // an unlanded tip: anything built on it is its lane moving on (a stacked lane included)
		reads = append(reads, []string{"log", "--no-merges", "--ancestry-path", "--source", format, count, "--branches", "--remotes", "^" + tip, "--"})
	}
	if len(tasks) > 0 { // the same task's later work, wherever it sits and whether or not it descends from the tip
		var alts []string
		for _, id := range tasks {
			alts = append(alts, `task/`+id+`\b`, `^[a-z][a-z0-9-]*\(`+id+`\)`)
		}
		args := []string{"log", "--no-merges", "--source", format, count, "--since=" + strings.TrimSpace(stamp), "-E", "--grep=" + strings.Join(alts, "|")}
		if trunk != "" {
			args = append(args, trunk)
		}
		reads = append(reads, append(args, "--branches", "--remotes", "^"+tip, "--"))
	}
	type commit struct {
		sha, ref, subject string
		at                int64
	}
	var newer []commit
	seen := map[string]bool{}
	for _, args := range reads {
		out, ok := git(args...)
		if !ok {
			return unknown("git log in this checkout did not answer within " + chatStaleBudget.String())
		}
		for _, chunk := range strings.Split(out, "\x1e") {
			parts := strings.Split(strings.Trim(chunk, "\n"), "\x1f")
			if len(parts) != 4 || !chatSha40Whole.MatchString(parts[0]) || seen[parts[0]] {
				continue
			}
			at, err := strconv.ParseInt(parts[1], 10, 64)
			if err != nil {
				continue
			}
			seen[parts[0]] = true
			newer = append(newer, commit{sha: parts[0], at: at, ref: chatStaleShort(parts[2]), subject: parts[3]})
		}
	}
	sort.SliceStable(newer, func(i, j int) bool { return newer[i].at > newer[j].at })
	sent := []map[string]any{}
	for i, c := range newer {
		if i == chatStaleSent {
			break
		}
		sent = append(sent, map[string]any{"sha": c.sha, "ref": c.ref, "subject": c.subject})
	}
	state := "current"
	if len(newer) > 0 {
		state = "stale"
	}
	return map[string]any{"tip": tip, "state": state, "landed": landed, "trunk": chatStaleShort(trunk), "tasks": tasks,
		"count": len(newer), "capped": len(newer) >= chatStaleCap, "newer": sent}
}

// chatStaleTrunk is the ref this checkout's trunk is read at, after the land door's own reading (land/pushhook/landmerge.py
// trunk_remote and trunk_destination): fab.trunkRemote or the declared tracking ref's remote, else origin; the declared
// fab.trunkRef's branch, else main when the remote tracks it, else the base branch (main, else the shared checkout's HEAD).
// The remote's tracking ref when this checkout has one, else the local branch; "" when neither reads.
func chatStaleTrunk(git func(...string) (string, bool)) string {
	trim := func(s string, _ bool) string { return strings.TrimSpace(s) }
	declared, remote := trim(git("config", "--local", "--get", "fab.trunkRef")), trim(git("config", "--get", "fab.trunkRemote"))
	if remote == "" && strings.HasPrefix(declared, "refs/remotes/") {
		remote, _, _ = strings.Cut(strings.TrimPrefix(declared, "refs/remotes/"), "/")
	}
	if remote == "" {
		remote = "origin"
	}
	verify := func(ref string) bool { _, ok := git("rev-parse", "--verify", "-q", ref+"^{commit}"); return ok }
	branch := ""
	switch {
	case strings.HasPrefix(declared, "refs/heads/"):
		branch = strings.TrimPrefix(declared, "refs/heads/")
	case strings.HasPrefix(declared, "refs/remotes/"):
		_, branch, _ = strings.Cut(strings.TrimPrefix(declared, "refs/remotes/"), "/")
	case declared != "" && !strings.Contains(declared, "/"):
		branch = declared
	case verify("refs/remotes/" + remote + "/main"), verify("refs/heads/main"):
		branch = "main"
	default:
		common := trim(git("rev-parse", "--git-common-dir"))
		if common != "" {
			branch = trim(git("--git-dir="+common, "symbolic-ref", "--short", "HEAD"))
		}
	}
	if branch == "" {
		return ""
	}
	for _, ref := range []string{"refs/remotes/" + remote + "/" + branch, "refs/heads/" + branch} {
		if verify(ref) {
			return ref
		}
	}
	return ""
}

func chatStaleShort(ref string) string {
	for _, prefix := range []string{"refs/heads/", "refs/remotes/"} {
		if strings.HasPrefix(ref, prefix) {
			return strings.TrimPrefix(ref, prefix)
		}
	}
	return ref
}
