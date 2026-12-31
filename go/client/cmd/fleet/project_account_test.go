package main

import (
	"strings"
	"testing"
)

// danger: secret: a key typed as a word of the command goes to the server, and into what keeps the words of a call.
func TestAKeyTypedAsAWordIsNotSent(t *testing.T) {
	for line, stray := range map[string]bool{
		"alpha --api-key --apply":       false,
		"alpha --api-key":               false,
		"alpha --sign-in --apply":       false,
		"alpha made-up-key --api-key":   true,
		"alpha --api-key made-up-key":   true,
		"alpha --api-key=made-up-key":   true,
		"sk-made-up-key --api-key":      true,
		"--api-key --made-up-key alpha": true,
	} {
		words := append([]string{"projects", "account"}, strings.Fields(line)...)
		if strayProjectKey(words) != stray {
			t.Errorf("%s: stray is not %v", line, stray)
		}
	}
}

// danger: reached-people: who only names a new caller of a room he joined is asked for a key he no longer has, and
// not told that Enter keeps it.
func TestASecondJoinIsToldThatEnterKeepsTheKey(t *testing.T) {
	const kept = "if the project is in this room already, press Enter and the key it has stays"
	for _, line := range []string{"https://home.example.org alpha", "https://home.example.org alpha callers=github:mia"} {
		ask := asksProjectKey(append([]string{"room", "join"}, strings.Fields(line)...))
		if !strings.Contains(ask, "it is not shown") || !strings.Contains(ask, kept) {
			t.Errorf("%s: asks %q", line, ask)
		}
	}
}

// danger: secret: the key of a room typed as a word goes to the server, and into what keeps the words of a call.
func TestARoomsKeyTypedAsAWordIsNotSent(t *testing.T) {
	token := strings.Repeat("0123456789abcdef", 4)
	for line, stray := range map[string]bool{
		"https://home.example.org alpha":                                 false,
		"alpha http://127.0.0.1:8961 key=second room=guests":             false,
		"https://home.example.org alpha callers=github:mia,agent/proj-1": false,
		"https://home.example.org alpha callers=github:mia," + token:     true,
		"https://home.example.org alpha agents=kim-mill,lee-mill":        false,
		"https://home.example.org alpha agents=kim-mill," + token:        true,
		"https://home.example.org alpha " + token:                        true,
		"https://home.example.org " + token:                              true,
		"https://home.example.org alpha key=" + token:                    true,
		"https://home.example.org alpha short-key":                       true,
		"https://home.example.org alpha --key short-key":                 true,
		"https://home.example.org alpha token=short-key":                 true,
	} {
		words := append([]string{"room", "join"}, strings.Fields(line)...)
		if strayRoomKey(words) != stray {
			t.Errorf("%s: stray is not %v", line, stray)
		}
		if asksProjectKey(words) == "" {
			t.Errorf("%s: its key is not asked for", line)
		}
	}
}
