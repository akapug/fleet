package fabclient

import "strings"

// CargoFolder is command as a job can run it. A `cargo test|check|clippy` that names no manifest, over a commit with no
// Cargo.toml at its root and one workspace manifest one folder down, runs in that folder, which is returned beside it; a
// job starts at the checkout's root, so there it could only fail. Any other command comes back as it was, with no folder.
// The kept client makes the same choice for the calls it serves itself (go/kept-client).
func CargoFolder(repo, tip string, command []string) ([]string, string) {
	if len(command) < 2 || command[0] != "cargo" || command[1] != "test" && command[1] != "check" && command[1] != "clippy" {
		return command, ""
	}
	for _, word := range command[2:] {
		if strings.HasPrefix(word, "-C") || strings.HasPrefix(word, "--manifest-path") || strings.HasSuffix(word, ".go") {
			return command, ""
		}
	}
	if root, err := Git(repo, "ls-tree", "--name-only", "--full-tree", tip, "--", "Cargo.toml"); err != nil || root != "" {
		return command, ""
	}
	list := func(args ...string) (folders []string) {
		out, _ := Git(repo, args...)
		for _, line := range strings.Split(out, "\n") {
			// git grep names a hit TIP:PATH.
			if folder, file, ok := strings.Cut(strings.TrimPrefix(line, tip+":"), "/"); ok && file == "Cargo.toml" {
				folders = append(folders, folder)
			}
		}
		return folders
	}
	// A folder that declares a workspace; when none does, a lone package is its own.
	folders := list("grep", "--full-name", "-l", "-E", `^\[workspace[].]`, tip, "--", ":(top,glob)*/Cargo.toml")
	if len(folders) == 0 {
		folders = list("ls-tree", "-r", "--name-only", "--full-tree", tip)
	}
	if len(folders) != 1 {
		return command, ""
	}
	words := make([]string, len(command))
	for i, word := range command {
		words[i] = shellQuote(word)
	}
	return []string{"sh", "-c", "cd " + shellQuote(folders[0]) + " && " + strings.Join(words, " ")}, folders[0]
}
