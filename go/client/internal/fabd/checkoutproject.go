package fabd

// Which registered project a checkout serves: the one answer for the front, the standalone client and init-local.
//
// Good Times' registered checkout calls its remote "github" and the lander's store of it calls the same address
// "origin", so their landing rounds (186 jobs in 24 h) ran as "scratch".

import (
	"crypto/sha256"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
)

// Remote is one of a checkout's remotes: its name and the first address its config holds.
type Remote struct{ Name, URL string }

// Remotes reads a checkout's remotes from <common>/config, origin first.
func Remotes(common string) []Remote {
	raw, err := os.ReadFile(filepath.Join(common, "config"))
	if common == "" || err != nil {
		return nil
	}
	var out []Remote
	section := ""
	for _, line := range strings.Split(string(raw), "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "[") {
			rest, remote := strings.CutPrefix(line, `[remote "`)
			name, closed := strings.CutSuffix(rest, `"]`)
			if section = ""; remote && closed {
				section = name
			}
			continue
		}
		key, value, _ := strings.Cut(line, "=")
		value = strings.TrimSpace(value)
		if section == "" || strings.TrimSpace(key) != "url" || value == "" || slices.ContainsFunc(out, func(r Remote) bool { return r.Name == section }) {
			continue
		}
		if section == "origin" {
			out = slices.Insert(out, 0, Remote{section, value})
		} else {
			out = append(out, Remote{section, value})
		}
	}
	return out
}

// addresses is what a registered checkout is known by: its origin; with none, every remote it has; with no remote, its
// git folder.
func addresses(real string, same SameAddress) []string {
	common := CommonGitDir(real)
	if common == "" {
		return []string{real}
	}
	remotes := Remotes(common)
	if len(remotes) > 0 && remotes[0].Name == "origin" {
		remotes = remotes[:1]
	}
	var out []string
	for _, r := range remotes {
		if norm := same.First(NormalizeRemote(r.URL)); norm != "" {
			out = append(out, norm)
		}
	}
	if len(out) == 0 {
		return []string{common}
	}
	return out
}

// NoProject is a git checkout that serves no one registered project: its remotes, and the projects they match when they
// match more than one.
type NoProject struct {
	Remotes []Remote
	Matched []string
}

// MatchProject is the registered project root serves: by its path or its linked worktree's, else by origin, else by the
// other remotes when they match exactly one; a clone of a local checkout is followed. "" when none does or two do (it does
// not guess), with why for a git checkout.
func MatchProject(records []RegistryRecord, root string) (string, *NoProject) {
	resolver := NewPathResolver()
	here := resolver.Real(root)
	common := CommonGitDir(here)
	byReal := make(map[string]string, len(records))
	var reals []string
	for _, rec := range records {
		if rec.Path == "" {
			continue
		}
		real := resolver.Real(rec.Path)
		if _, dup := byReal[real]; dup {
			continue
		}
		if real == here {
			return rec.Name, nil
		}
		byReal[real] = rec.Name
		reals = append(reals, real)
	}
	known := map[string][]string{} // address -> project names
	var same SameAddress
	read := false
	match := func(r Remote) []string {
		if !read {
			read, same = true, SameAddresses()
			for _, real := range reals {
				if info, err := os.Stat(real); err != nil || !info.IsDir() {
					continue
				}
				for _, at := range addresses(real, same) {
					known[at] = append(known[at], byReal[real])
				}
			}
		}
		return known[same.First(NormalizeRemote(r.URL))]
	}
	var why *NoProject
	for hop := 0; hop < projectHops; hop++ {
		if hop > 0 {
			common = CommonGitDir(here)
		}
		if name, ok := byReal[here]; ok {
			return name, nil
		}
		if common != "" && filepath.Base(common) == ".git" {
			if name, ok := byReal[filepath.Dir(common)]; ok {
				return name, nil
			}
		}
		remotes := Remotes(common)
		if hop == 0 && common != "" {
			why = &NoProject{Remotes: remotes}
		}
		if len(remotes) == 0 {
			break
		}
		origin := remotes[0].Name == "origin"
		var found []string
		if origin {
			found = append(found, match(remotes[0])...)
		}
		if len(found) == 0 {
			for _, r := range remotes {
				found = append(found, match(r)...)
			}
		}
		slices.Sort(found)
		if found = slices.Compact(found); len(found) == 1 {
			return found[0], nil
		}
		if len(found) > 1 {
			if name := landStoreOf(common); hop == 0 && slices.Contains(found, name) {
				return name, nil
			}
			why.Matched = found
			break
		}
		path := strings.TrimPrefix(remotes[0].URL, "file://")
		if !(origin || len(remotes) == 1) || !filepath.IsAbs(NormalizeRemote(path)) {
			break
		}
		// The path as it is spelled: a normalized one is lowercased, and a folder's name need not be.
		here = resolver.Real(strings.TrimSuffix(strings.TrimRight(envhome.ExpandUser(path), "/"), ".git"))
	}
	return "", why
}

// landStoreOf is the project whose landing engine keeps its store at this git folder, <fleet home>/_global/land/NAME: where one
// repository is registered under two names, its remotes match both, and the engine's tests ran as no project at all.
func landStoreOf(common string) string {
	at := strings.TrimSuffix(common, "/.git")
	dir := filepath.Dir(at)
	if filepath.Base(dir) != "land" || filepath.Base(filepath.Dir(dir)) != routeGlobalDir {
		return ""
	}
	return filepath.Base(at)
}

// shownAddress is a remote's host and path, never a user name, token or password.
func shownAddress(url string) string {
	if strings.ContainsAny(url, " \t") || strings.Contains(url, "::") {
		return "(a command, not shown)"
	}
	url, _, _ = strings.Cut(url, "?")
	url, _, _ = strings.Cut(url, "#")
	return NormalizeRemote(url)
}

// SayOnce tells the sender why this checkout's job counts as scratch and what settles it, once a folder and day.
func (n *NoProject) SayOnce(w io.Writer, fabHome, folder string) {
	mark := filepath.Join(fabHome, "_global", ".state", "no-project", fmt.Sprintf("%x", sha256.Sum256([]byte(folder))))
	today := time.Now().Format(time.DateOnly)
	if held, err := os.ReadFile(mark); err == nil && string(held) == today {
		return
	}
	// A mark that cannot be written only says the line again.
	if os.MkdirAll(filepath.Dir(mark), 0o700) == nil {
		_ = os.WriteFile(mark, []byte(today), 0o600)
	}
	var seen []string
	for _, r := range n.Remotes {
		seen = append(seen, r.Name+"="+shownAddress(r.URL))
	}
	if len(seen) == 0 {
		seen = []string{"none"}
	}
	at := "'" + strings.ReplaceAll(folder, "'", `'\''`) + "'"
	why, settle := "no registered project has an address of this folder", "register it: fleet projects add "+at+" --apply"
	if len(n.Matched) > 0 {
		why = "its remotes match more than one registered project (" + strings.Join(n.Matched, ", ") + ")"
		settle = "keep one: git -C " + at + " remote remove REMOTE, or for two entries of one repository: fleet projects forget NAME"
	}
	fmt.Fprintf(w, "fab: this job counts as project %q: %s; remotes: %s. To settle it, %s (said once a day for %s)\n",
		unregisteredProject, why, strings.Join(seen, ", "), settle, at)
}
