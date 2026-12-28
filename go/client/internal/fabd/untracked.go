package fabd

import (
	"cmp"
	_ "embed"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"unicode"

	"github.com/akapug/fleet/client/internal/envhome"
)


//go:embed secret-names.json
var secretNamesRaw []byte

var secretNames = func() (n struct {
	Is, Starts, Ends, Holds, Source []string
	NotHeld                         []string `json:"not_held"`
}) {
	if err := json.Unmarshal(secretNamesRaw, &n); err != nil {
		panic("fabd: secret-names.json does not parse: " + err.Error())
	}
	return n
}()

// SecretName says whether path's file name is a secret's (secret-names.json). A source file is none for holding a word.
func SecretName(path string) bool {
	name := strings.TrimSpace(strings.ToLower(filepath.Base(path)))
	any := func(words []string, in func(string, string) bool) bool {
		return slices.ContainsFunc(words, func(word string) bool { return in(name, word) })
	}
	if slices.Contains(secretNames.Is, name) || any(secretNames.Starts, strings.HasPrefix) || any(secretNames.Ends, strings.HasSuffix) {
		return true
	}
	if any(secretNames.Source, strings.HasSuffix) {
		return false
	}
	for _, word := range secretNames.NotHeld {
		name = strings.ReplaceAll(name, word, "")
	}
	return any(secretNames.Holds, strings.Contains)
}

// SizeWords is client.py's _size.
func SizeWords(n int64) string {
	if n >= 1<<30 || n <= -(1<<30) {
		return fmt.Sprintf("%.2f GiB", float64(n)/float64(1<<30))
	}
	return fmt.Sprintf("%.1f MiB", float64(n)/float64(1<<20))
}

// Ran is what a snapshot ran over its commit alone: how many tracked files differed, and HEAD short as fab prints it.
// Counted at the snapshot, never later: a commit during the job changes neither.
type Ran struct {
	Files int
	Head  string
}

// The bounds every fab client puts on a folder's untracked files, in MiB: from 50 a line names the largest, over
// 1024 nothing is sent without --send-loose.
const (
	LooseWarnMB = 50
	LooseMostMB = 1024
)

// Sending is the caller's word on the files git does not track.
type Sending struct {
	// Dirty, when not nil, receives what this snapshot ran over HEAD alone. nil (the usual caller) asks for nothing.
	Dirty *Ran
	Named []string     // --send: each goes whatever its name, spelled as fab prints it
	Quiet bool         // no line about the files that go; one about a file left out is always said
	Say   func(string) // nil: stderr
	Loose bool         // --send-loose: untracked files past the second bound go all the same
	Warn  int64        // MiB of untracked files that get a line naming the largest; 0 judges nothing (LooseWarnMB)
	Most  int64        // MiB of them that are refused; 0 refuses none (LooseMostMB)
}

func (s Sending) say(line string) {
	if s.Say != nil {
		s.Say(line)
		return
	}
	fmt.Fprintln(os.Stderr, "fab: "+line)
}

// RefuseFleetHome refuses to send a repository whose top is the fleet home: it holds keys, sign-ins and every
// seat's record. A checkout nested inside the fleet home (the landing engine's _global/land/<project>, the release
// follower's checkout) has its own top and is allowed.
func RefuseFleetHome(top string) error {
	home, err := envhome.FleetHome()
	if err != nil {
		return nil // no fleet home here
	}
	at, err := os.Stat(top)
	if err != nil {
		return nil // git names a top that is gone: the next git call says so
	}
	if is, err := os.Stat(home); err != nil || !os.SameFile(at, is) {
		return nil
	}
	return fmt.Errorf("fab: REFUSED: %s is the fleet home, which holds keys and private records, so it is never sent. Nothing"+
		" was submitted. Run this from your project's folder, or name it: --repo DIR", top)
}

func namedOutside(top, name string) bool {
	if filepath.IsAbs(name) {
		return true
	}
	rel, err := filepath.Rel(top, name)
	return err == nil && (rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)))
}

// neverTracked is the machine's own never-track list, the file the commit guard reads: paths from the repository's top.
func neverTracked(home string) []string {
	path := os.Getenv("FAB_NEVER_TRACK_LOCAL")
	if path == "" {
		path = filepath.Join(home, "_global", "never-track.txt")
	}
	raw, _ := os.ReadFile(path) // most machines have none
	var out []string
	for _, line := range strings.Split(string(raw), "\n") {
		if line = strings.Trim(strings.TrimSpace(line), "/"); line != "" && line[0] != '#' {
			out = append(out, line)
		}
	}
	return out
}

// leaveOut names what a snapshot of the working tree takes along untracked, and returns the pathspecs that keep out what
// looks like a secret, is on the never-track list, or lies in a fleet home inside the repository. A tracked file is not
// its subject. env names the snapshot's index.
func leaveOut(repo, top string, env map[string]string, how Sending) ([]string, error) {
	cmd := exec.Command("git", "-C", repo, "-c", "core.fsmonitor=false", "ls-files", "-z", "--others", "--exclude-standard",
		"--full-name", "--", ":/", SnapshotExclude)
	cmd.Env = gitEnv(env)
	var stderr strings.Builder
	cmd.Stderr = &stderr
	raw, err := cmd.Output()
	if err != nil {
		return nil, fmt.Errorf("fab: git ls-files failed, so which untracked files would go is not known; nothing was submitted: %s",
			strings.TrimSpace(stderr.String()))
	}
	files := strings.FieldsFunc(string(raw), func(r rune) bool { return r == 0 })
	for _, name := range how.Named {
		if namedOutside(top, name) {
			return nil, fmt.Errorf("fab: --send %s: that path lies outside the repository %s, so git lists no untracked"+
				" file of that name here. Nothing was submitted. The way on: `fab test --input DIR` sends files from"+
				" elsewhere, or copy the file into the repository and name it from its top", name, top)
		}
		if !slices.Contains(files, name) {
			return nil, fmt.Errorf("fab: --send %s: git lists no untracked file of that name (write it from the repository's top;"+
				" an ignored file never goes, a tracked one always does). Nothing was submitted", name)
		}
	}
	if len(files) == 0 {
		return nil, nil
	}
	var kept []string
	if home, err := envhome.FleetHome(); err == nil {
		kept = neverTracked(home)
		at, homeErr := filepath.EvalSymlinks(home)
		root, topErr := filepath.EvalSymlinks(top)
		if homeErr == nil && topErr == nil {
			if in, err := filepath.Rel(root, at); err == nil && in != ".." && !strings.HasPrefix(in, ".."+string(filepath.Separator)) {
				kept = append(kept, in)
			}
		}
	}
	var goes, stays, specs []string
	for _, name := range files {
		bare := strings.TrimSuffix(name, "/") // a repository inside this one is listed as DIR/
		if slices.Contains(how.Named, name) || !SecretName(bare) &&
			!slices.ContainsFunc(kept, func(dir string) bool { return bare == dir || strings.HasPrefix(name, dir+"/") }) {
			goes = append(goes, name)
			continue
		}
		stays = append(stays, name)
		specs = append(specs, ":(top,exclude,literal)"+bare)
	}
	size, err := how.weigh(top, goes)
	if err != nil {
		return nil, err
	}
	if len(goes) > 0 && !how.Quiet {
		how.say(fmt.Sprintf("not tracked by git, goes along: %s", firstNames(goes)))
		if size != "" {
			how.say(size)
		}
	}
	if len(stays) > 0 {
		how.say(fmt.Sprintf("not tracked by git, STAYS HERE (a secret by its name, or on the never-track list): %s (to send one: --send FILE)", firstNames(stays)))
	}
	return specs, nil
}

func (s Sending) weigh(top string, goes []string) (string, error) {
	if s.Warn == 0 && s.Most == 0 {
		return "", nil
	}
	type file struct {
		name string
		size int64
	}
	var files []file
	var sum int64
	for _, name := range goes {
		at, err := os.Lstat(filepath.Join(top, name))
		if err != nil || at.IsDir() || slices.Contains(s.Named, name) {
			continue // gone: the add says so; a repository inside this one goes as its commit's name, never its files
		}
		files = append(files, file{name, at.Size()})
		sum += at.Size()
	}
	over := func(mb int64) bool { return mb > 0 && sum > mb<<20 }
	refused := over(s.Most) && !s.Loose
	if !refused && !over(s.Warn) {
		return "", nil
	}
	slices.SortStableFunc(files, func(a, b file) int { return cmp.Compare(b.size, a.size) })
	const shown = 5
	var largest []string
	for _, f := range files[:min(len(files), shown)] {
		largest = append(largest, fmt.Sprintf("%s (%s)", printable(f.name), SizeWords(f.size)))
	}
	if refused {
		return "", fmt.Errorf("fab: REFUSED: the files git does not track here are %s, over %d MiB, and all"+
			" of them would go with this job. The largest: %s. Nothing was submitted. Move them out of %s or name them in its"+
			" .gitignore; or send a commit alone: --ref HEAD; or send them all the same: --send-loose",
			SizeWords(sum), s.Most, strings.Join(largest, ", "), top)
	}
	return fmt.Sprintf("those untracked files are %s, packed and sent with the job. The largest: %s. If the job does not"+
		" need them, move them out of the folder or name them in .gitignore",
		SizeWords(sum), strings.Join(largest, ", ")), nil
}

// printable is name as it stands, or quoted when it holds a character that would not print.
func printable(name string) string {
	if strings.ContainsFunc(name, func(r rune) bool { return !unicode.IsPrint(r) }) {
		return strconv.Quote(name)
	}
	return name
}

// firstNames is a count and the first few names, never a file's content.
func firstNames(files []string) string {
	const most = 5
	shown := make([]string, 0, most)
	for _, name := range files[:min(len(files), most)] {
		shown = append(shown, printable(name))
	}
	noun := "files"
	if len(files) == 1 {
		noun = "file"
	}
	line := fmt.Sprintf("%d %s: %s", len(files), noun, strings.Join(shown, ", "))
	if more := len(files) - most; more > 0 {
		line += fmt.Sprintf(" and %d more", more)
	}
	return line
}
