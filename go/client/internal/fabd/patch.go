package fabd

import (
	"bytes"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
)

func ReadPatch(source string, stdin io.Reader) ([]byte, error) {
	var (
		data []byte
		err  error
	)
	if source == "-" {
		data, err = io.ReadAll(stdin)
	} else {
		data, err = os.ReadFile(source)
	}
	if err != nil {
		reason := err.Error()
		var pathErr *os.PathError
		if errors.As(err, &pathErr) {
			reason = pathErr.Err.Error()
		}
		return nil, fmt.Errorf("fab: --patch %s cannot be read (%s); name a readable patch file, or - to read it from"+
			" standard input", source, reason)
	}
	return data, nil
}

// Patched is client.py's patched(): (tip, tree, base) for commit ref (base, resolved in full) with patch (the bytes of a
// -p1 diff) applied, as one commit stamped from base, so the same patch on the same commit is the same commit.
//
// The patch is applied to a temporary index read from base, never to the working tree or the checkout's own index, so a
// dirty working tree stays out. It refuses, nothing made, when the patch is empty, does not apply (git's own words), or
// leaves base's tree as it was.
func Patched(repo, ref string, patch []byte) (tip, tree, base string, err error) {
	// git apply started below the checkout root ignores hunks outside that subdirectory.
	if repo, err = Git(repo, "rev-parse", "--show-toplevel"); err != nil {
		return "", "", "", err
	}
	if base, err = CommitOf(repo, ref); err != nil {
		return "", "", "", err
	}
	if len(bytes.TrimSpace(patch)) == 0 {
		return "", "", "", fmt.Errorf("fab: the --patch is empty; give a diff made against %s, or drop --patch to run"+
			" that commit", base)
	}
	if len(patch) > 0 && patch[len(patch)-1] != '\n' {
		if i := bytes.LastIndexByte(patch, '\n'); i >= 0 && (patch[i+1] == ' ' || patch[i+1] == '+' || patch[i+1] == '-') {
			patch = append(patch, '\n')
		}
	}
	scratch, err := os.MkdirTemp("", "fabc-")
	if err != nil {
		return "", "", "", err
	}
	defer os.RemoveAll(scratch)
	index, path := filepath.Join(scratch, "index"), filepath.Join(scratch, "patch")
	if err := os.WriteFile(path, patch, 0o600); err != nil {
		return "", "", "", err
	}
	env := map[string]string{"GIT_INDEX_FILE": index}
	if _, err := git(repo, true, env, "read-tree", base); err != nil {
		return "", "", "", err
	}
	_, err = git(repo, true, env, "apply", "--cached", "-p1", path)
	if err != nil && strings.Contains(err.Error(), "corrupt patch") {
		_, recount := git(repo, true, env, "apply", "--cached", "--recount", "-p1", path)
		if recount != nil {
			err = recount
		} else {
			fmt.Fprintln(os.Stderr, "fab: the --patch's hunk line counts were wrong; applied by its lines (git apply --recount)")
			err = nil
		}
	}
	if err != nil {
		words := err.Error()
		if _, after, found := strings.Cut(words, " failed: "); found {
			words = after
		}
		return "", "", "", fmt.Errorf("fab: the --patch does not apply to %s (git: %s); make the diff against that commit,"+
			" or name the commit it was made on with --ref%s", base, strings.Join(strings.Split(words, "\n"), "; "),
			patchNamesCureFor(repo, base, patch, err.Error()))
	}
	if tree, err = git(repo, true, env, "write-tree"); err != nil {
		return "", "", "", err
	}
	baseTree, err := Git(repo, "rev-parse", "--verify", base+"^{tree}")
	if err != nil {
		return "", "", "", err
	}
	if tree == baseTree {
		return "", "", "", fmt.Errorf("fab: the --patch changes nothing in %s's tree; drop --patch to run that commit as"+
			" it is", base)
	}
	stamp, err := stampOf(repo, base)
	if err != nil {
		return "", "", "", err
	}
	if tip, err = git(repo, true, stamp, "commit-tree", tree, "-p", base, "-m", "fab patch snapshot of "+base); err != nil {
		return "", "", "", err
	}
	return tip, tree, base, nil
}

const patchNamesCure = " a patch names its files from the top of the repository: diff --git a/PATH b/PATH, --- a/PATH," +
	" +++ b/PATH, with PATH from the top of this repository"

// patchNamesCureFor is the line above, said only when git's own failure is a PATH failure: the patch names a file this
// checkout does not hold ("does not exist in index", "unable to find filename", "git diff header lacks filename"). A
// content mismatch ("patch failed: PATH", git already naming the path) says nothing new here. It adds the one file of
// base's tree the patch's file could be, when exactly one ends with its name ("did you mean PATH?"). The tree is listed
// in one git call of the tree git apply already read, and only once both tries have failed.
func patchNamesCureFor(repo, base string, patch []byte, gitWords string) string {
	if !strings.Contains(gitWords, "does not exist in index") && !strings.Contains(gitWords, "unable to find filename") &&
		!strings.Contains(gitWords, "git diff header lacks filename") {
		return ""
	}
	names := patchNames(patch)
	if len(names) == 0 {
		return ""
	}
	out, err := git(repo, false, nil, "ls-tree", "-r", "--name-only", "-z", base, "--")
	if err != nil {
		return patchNamesCure
	}
	held := strings.Split(out, "\x00")
	for _, name := range names {
		var meant string
		ends, inTree := 0, false
		for _, file := range held {
			switch {
			case file == "": // the listing ends with a NUL
			case file == name:
				inTree = true // the patch's own path is there: nothing to suggest
			case strings.HasSuffix(file, "/"+name):
				ends++
				meant = file
			}
		}
		if inTree {
			continue // the paths are not what is wrong with this patch
		}
		if ends == 1 { // exactly one; two or more end with that name, and none is named
			return patchNamesCure + "; did you mean " + meant + "?"
		}
		return patchNamesCure
	}
	return ""
}

func patchNames(patch []byte) []string {
	var names []string
	add := func(name string) {
		name = strings.TrimPrefix(name, "/")
		if i := strings.IndexByte(name, '\t'); i >= 0 { // git names a timestamp or mode after it
			name = name[:i]
		}
		if name == "" || name == "/" || name == "/dev/null" {
			return
		}
		names = append(names, name)
	}
	for _, line := range bytes.Split(patch, []byte("\n")) {
		switch {
		case bytes.HasPrefix(line, []byte("--- ")):
			add(strings.TrimPrefix(strings.TrimPrefix(string(line[len("--- "):]), "a/"), "b/"))
		case bytes.HasPrefix(line, []byte("+++ ")):
			add(strings.TrimPrefix(strings.TrimPrefix(string(line[len("+++ "):]), "a/"), "b/"))
		case bytes.HasPrefix(line, []byte("rename from ")):
			add(string(line[len("rename from "):]))
		case bytes.HasPrefix(line, []byte("rename to ")):
			add(string(line[len("rename to "):]))
		case bytes.HasPrefix(line, []byte("copy from ")):
			add(string(line[len("copy from "):]))
		case bytes.HasPrefix(line, []byte("copy to ")):
			add(string(line[len("copy to "):]))
		case bytes.HasPrefix(line, []byte("diff --git a/")):
			// rest is X + " b/" + X only when the two paths are one file; the middle " b/" is then at the one spot
			// where the two halves match, so a name carrying " b/" or a space cannot be split wrong.
			rest := string(line[len("diff --git a/"):])
			if half := (len(rest) - 3) / 2; half >= 0 && 2*half+3 == len(rest) &&
				rest[half:half+3] == " b/" && rest[:half] == rest[half+3:] {
				add(rest[:half])
			}
		}
	}
	return names
}

func PatchConflict(words []string) string {
	patch, conflict := false, ""
	for _, word := range words {
		if word == "--" {
			break
		}
		name, _, _ := strings.Cut(word, "=")
		switch {
		case name == "--patch":
			patch = true
		case conflict == "" && name == "--push-qualification-json":
			conflict = name
		}
	}
	if !patch {
		return ""
	}
	return conflict
}

// CommitOf reads the commit a caller named. git's own words for a name it does not hold ("Needed a single revision") leave
// the name out.
func CommitOf(repo, name string) (string, error) {
	sha, err := Git(repo, "rev-parse", "--verify", "--end-of-options", name+"^{commit}")
	if err != nil {
		return "", fmt.Errorf("fab: %s holds no commit %q (git fetch first if it is newer than this checkout): %w", repo, name, err)
	}
	return sha, nil
}
