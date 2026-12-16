package commandhelp

import (
	"strings"
	"testing"
)

func TestEveryDestinationSwitchesOnItsRouteNotAStaticFlag(t *testing.T) {
	for _, e := range entries {
		if e.Target == nil {
			continue
		}
		t.Run(e.Prompt, func(t *testing.T) {
			if Routed(*e.Target, map[string]string{}, nil) {
				t.Fatal("unrouted target presented as available")
			}
			if !Routed(*e.Target, map[string]string{*e.Target: "new"}, nil) {
				t.Fatal("actual registration did not switch on the hint")
			}
			if Routed(*e.Target, map[string]string{*e.Target: "unknown"}, nil) {
				t.Fatal("unknown route presented as available")
			}
			if strings.ContainsAny(Hint(&e), "\r\n") {
				t.Fatal("hint is not one line")
			}
		})
	}
}

func TestLeadingTokensNeverScanBodiesOrKeysBySubstring(t *testing.T) {
	if Find("fleet", []string{"postbox"}) != nil || Find("fab", []string{"unknown", "--", "fleet", "post"}) != nil {
		t.Fatal("substring/body became a command")
	}
	for _, e := range entries {
		words := strings.Fields(e.Prompt)
		found := Find(words[0], words[1:])
		if found == nil || found.Prompt != e.Prompt {
			t.Fatalf("did not select longest exact prompt: %q", e.Prompt)
		}
	}
}

func TestBareProductCannotInventAnUnregisteredSubcommand(t *testing.T) {
	if Routed("land dispatch", map[string]string{"land": "new"}, nil) {
		t.Fatal("root route invented a subcommand")
	}
	if Routed("land dispatch", map[string]string{"fab dispatch": "old"}, map[string][]string{"land": {"fab", "dispatch"}}) {
		t.Fatal("bare alias invented a subcommand")
	}
	if !Routed("land dispatch", map[string]string{"fab dispatch": "old"}, map[string][]string{"land dispatch": {"fab", "dispatch"}}) {
		t.Fatal("native explicit front alias did not establish its route")
	}
	if Routed("", map[string]string{"": "new"}, nil) {
		t.Fatal("empty evidence became a route")
	}
}
