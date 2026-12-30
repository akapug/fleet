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
			" or name the commit it was made on with --ref", base, strings.Join(strings.Split(words, "\n"), "; "))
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
