package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
)

// pushedWord is one thing an outgoing commit or annotated tag says of itself. The field is also the path under which a row
// of an allow file admits a name in it.
type pushedWord struct{ object, field, text string }

func (p pushedWord) cure() string {
	switch {
	case strings.HasPrefix(p.field, "tag"):
		return "delete that tag and make it again"
	case strings.HasSuffix(p.field, "message"), p.field == "commit header":
		return "write that commit again with other words"
	}
	return "make that commit again under an identity the project declares (" + identitiesKey + ")"
}

// pushedWords is what the commits of an outgoing log, and the annotated tag that is pushed, say of themselves, read from the
// objects as they leave: git log prints neither a tag nor the header of a merged tag. Who made one is left out where the
// project declares that identity.
func pushedWords(root, log, tip string) ([]pushedWord, error) {
	var ids []string
	for _, line := range strings.Split(log, "\n") {
		if strings.HasPrefix(line, "\x01") {
			ids = append(ids, line[1:])
		}
	}
	var objects [][]byte
	kinds := []string{"commit", "tag"}
	// A tag can tag a tag: one more read for each.
	for tag := tip; tag != ""; {
		read, _, err := readGitBatchObjects(root, []string{tag}, false, kinds...)
		if err != nil {
			return nil, err
		}
		head, _, _ := strings.Cut(string(read[0]), "\n\n")
		next, isTag := strings.CutPrefix(head, "object ")
		if !isTag {
			break
		}
		objects = append(objects, read[0])
		ids = append([]string{tag}, ids...)
		next, kind, _ := strings.Cut(next, "\n")
		if tag = next; !strings.HasPrefix(kind, "type tag\n") {
			break
		}
	}
	commits, _, err := readGitBatchObjects(root, ids[len(objects):], false, kinds...)
	if err != nil {
		return nil, err
	}
	declared := declaredIdentities(root)
	var words []pushedWord
	for i, raw := range append(objects, commits...) {
		tag := i < len(objects)
		say := func(field, text string) { words = append(words, pushedWord{ids[i], field, text}) }
		head, message, _ := strings.Cut(string(raw), "\n\n")
		key := ""
		for _, line := range strings.Split(head, "\n") {
			text, more := strings.CutPrefix(line, " ")
			if !more {
				key, text, _ = strings.Cut(line, " ")
			}
			switch key {
			case "tree", "parent", "object", "type", "gpgsig", "gpgsig-sha256":
			case "author", "committer", "tagger":
				if name, address := splitIdent(text); !declared[identKey(name, address)] {
					who := key
					if tag {
						who = "tag maker"
					}
					say(who+" name", name)
					say(who+" address", address)
				}
			case "tag":
				say("tag name", text)
			default:
				say("commit header", line)
			}
		}
		if tag {
			say("tag message", message)
		} else {
			say("commit message", message)
		}
	}
	return words, nil
}

func splitIdent(ident string) (name, address string) {
	name, address, _ = strings.Cut(ident, "<")
	address, _, _ = strings.Cut(address, ">")
	return strings.TrimSpace(name), strings.TrimSpace(address)
}

func identKey(name, address string) string {
	return strings.ToLower(strings.Join(strings.Fields(name), " ") + " <" + address + ">")
}

func authorIdent(root string) string {
	cmd := newGitCmd(root, "var", "GIT_AUTHOR_IDENT")
	cmd.Env = nil // The author's address may stand in the user's own config, which newGitCmd leaves out.
	ident, _ := cmd.Output()
	return string(ident)
}

// identitiesKey is fab's setting of who may make a project's commits, as the guard's install reads it (commitguard install.rs
// baked): the project's own list, else the host's, else who git says the author is.
const identitiesKey = "identity_guard.allowed_identities"

func declaredIdentities(root string) map[string]bool {
	home := os.Getenv("HOME")
	fab, fleet := os.Getenv("FAB_HOME"), fleetHome()
	if fab == "" {
		if fab = fleet; fab == filepath.Join(home, ".fleet") {
			fab = filepath.Join(home, ".fab")
		}
	}
	var list []string
	for _, layer := range []string{registeredProject(fleet, root), "_global"} {
		var set map[string]json.RawMessage
		raw, err := os.ReadFile(filepath.Join(fab, layer, "settings.json"))
		if layer == "" || err != nil || json.Unmarshal(raw, &set) != nil || set[identitiesKey] == nil {
			continue
		}
		if json.Unmarshal(set[identitiesKey], &list) != nil {
			return nil
		}
		break
	}
	if len(list) == 0 {
		list = []string{authorIdent(root)}
	}
	declared := map[string]bool{}
	for _, who := range list {
		if name, address := splitIdent(who); address != "" {
			declared[identKey(name, address)] = true
		}
	}
	return declared
}

// registeredProject is the project whose folder holds root's git store; a worktree has its project's store.
func registeredProject(fleet, root string) string {
	store, err := git(root, "rev-parse", "--path-format=absolute", "--git-common-dir")
	if err != nil {
		return ""
	}
	store = strings.TrimSpace(store)
	var known struct {
		Projects map[string]struct {
			Path string `json:"path"`
		} `json:"projects"`
	}
	raw, err := os.ReadFile(filepath.Join(fleet, "_global", "registry.json"))
	if err != nil || json.Unmarshal(raw, &known) != nil {
		return ""
	}
	for name, project := range known.Projects {
		if project.Path != "" && (project.Path == store || filepath.Join(project.Path, ".git") == store) {
			return name
		}
	}
	return ""
}
