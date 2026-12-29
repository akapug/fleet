package byname

import (
	"slices"
	"strings"
)

func CargoFlag(flag string) bool {
	switch flag {
	case "-p", "-F", "-q", "-v", "-j", "--package", "--lib", "--bins", "--bin", "--example", "--examples",
		"--test", "--bench", "--benches", "--all-targets", "--all-features", "--no-default-features", "--features",
		"--no-run", "--release", "--offline", "--locked", "--frozen", "--manifest-path", "--target", "--target-dir",
		"--config", "--profile", "--jobs", "--quiet", "--workspace", "--exclude", "--force-update", "--documented":
		return true
	}
	return false
}

func libtestFlag(flag string) bool {
	switch flag {
	case "--nocapture", "--no-capture", "--exact", "--ignored", "--include-ignored", "--test-threads":
		return true
	}
	return false
}

func cargoTakesValue(flag string) bool {
	switch flag {
	case "-p", "-F", "-j", "--package", "--test", "--bin", "--example", "--bench", "--features", "--exclude",
		"--manifest-path", "--target", "--target-dir", "--config", "--profile", "--jobs":
		return true
	}
	return false
}

// otherProgram reports whether words start a command that is not cargo test: its words are its own.
func otherProgram(words []string) bool {
	if len(words) == 0 || strings.HasPrefix(words[0], "-") || words[0] == "test" {
		return false
	}
	if words[0] != "cargo" {
		return !Asked(words[:1], nil, "TEST")
	}
	verb := slices.Index(words, "test")
	return verb < 0 || slices.ContainsFunc(words[1:verb], func(w string) bool { return w == "build" || w == "nextest" || w == "clippy" })
}

func CargoCall(argv, command []string) (call, flag string) {
	if otherProgram(argv) || otherProgram(command) {
		return "", ""
	}
	words := slices.Concat(argv, command)
	var flags, names []string
	seen := map[string]bool{}
	meant, libtest, verb := len(argv) > 0 && (argv[0] == "cargo" || argv[0] == "test"), false, false
	for i := 0; i < len(words); i++ {
		word := words[i]
		name, _, joined := strings.Cut(word, "=")
		if i < len(argv) && (CargoFlag(name) || libtestFlag(name)) {
			meant = true
			if flag == "" {
				flag = name
			}
		}
		switch {
		case word == "--":
			libtest = true
		case !libtest && word == "cargo":
			verb = true
		case word == "test" && (verb || i == 0):
			verb = false
		case !libtest && CargoFlag(name):
			pair := []string{word}
			if !joined && cargoTakesValue(name) && i+1 < len(words) && !strings.HasPrefix(words[i+1], "-") {
				i++
				pair = append(pair, words[i])
			}
			if key := strings.Join(pair, " "); !seen[key] {
				seen[key] = true
				flags = append(flags, pair...)
			}
		default:
			names = append(names, word)
		}
	}
	if !meant {
		return "", ""
	}
	dashed := slices.ContainsFunc(names, func(w string) bool { return strings.HasPrefix(w, "-") })
	// A file is a test's name to fab itself, which finds its crate; as cargo's filter it would run nothing.
	if !dashed && slices.ContainsFunc(names, func(w string) bool { return strings.HasSuffix(w, ".rs") }) {
		return "fab test " + strings.Join(names, " "), flag
	}
	run := append([]string{"fab test -- cargo test"}, flags...)
	if dashed || len(flags) > 0 && len(names) > 0 {
		run = append(run, "--")
	}
	return strings.Join(append(run, names...), " "), flag
}
