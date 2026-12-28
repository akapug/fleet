package main

import (
	"encoding/json"
	"strings"
	"testing"
)

// The front now names the call (fleetd-store settings_prior_parity.rs holds its half); fabd's answer is what is
// said. danger: reached-people: a dead setting reads as live
func TestAFabdKeyIsWrittenAndReadInFabd(t *testing.T) {
	held, admin := any(json.Number("20")), true
	s := setupEnv(t, func(op string, f map[string]any) map[string]any {
		if op == "config.get" {
			return map[string]any{"ok": true, "key": f["key"], "value": held, "source": "live"}
		}
		if !admin {
			return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "takes a domain admin"}
		}
		was := held
		held = f["value"]
		return map[string]any{"ok": true, "key": f["key"], "value": held, "was": was, "file": "/x/fabd.json"}
	})
	say := func(answer string) (int, string) {
		code, out, stderr := captureStdoutStderr(t, func() int { return saySettings(json.RawMessage(answer)) })
		return code, out + stderr
	}
	const set = `{"rc":1,"out":[],"err":["old client"],"fabd":{"op":"config.set","key":"placement.k","reads":"live","value":30,"because":"why"}}`
	const get = `{"rc":1,"out":[],"err":["old client"],"fabd":{"op":"config.get","key":"placement.k","reads":"live","default":20}}`
	if code, said := say(set); code != 0 || !strings.Contains(said, "placement.k = 30 (was 20) in fabd's own settings") || strings.Contains(said, "old client") {
		t.Fatalf("set: %d %q", code, said)
	}
	if last := s.Seen()[len(s.Seen())-1]; last.Op != "config.set" || last.Fields["because"] != "why" {
		t.Fatalf("sent %+v", last)
	}
	if code, said := say(get); code != 0 || said != "placement.k = 30 (fabd: set live)\n" {
		t.Fatalf("get: %d %q", code, said)
	}
	admin = false
	if code, said := say(strings.Replace(set, "30", "40", 1)); code != 2 || !strings.Contains(said, "takes a domain admin; nothing written") {
		t.Fatalf("a refused set: %d %q", code, said)
	}
}
