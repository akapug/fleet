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

func TestFabSettingsGetAndConfigGetShareOneResolver(t *testing.T) {
	const policyFile = "/state/fabd.json"
	const siteFile = "/home/op/.fab/_global/settings.json"
	mode := "policy"
	setupEnv(t, func(op string, f map[string]any) map[string]any {
		if op != "config.get" {
			return map[string]any{"ok": false, "error": "BAD_REQUEST", "detail": "unexpected " + op}
		}
		if f["project"] != nil {
			return map[string]any{"ok": true, "in_force": map[string]any{}}
		}
		key, _ := f["key"].(string)
		switch mode {
		case "unreadable":
			return map[string]any{
				"ok":     false,
				"error":  "INTERNAL",
				"detail": "unreadable policy file " + policyFile + ": invalid JSON",
			}
		case "unset":
			def := any(json.Number("5.0"))
			if key == "node.pin_patience_s" {
				def = json.Number("60")
			}
			return map[string]any{"ok": true, "key": key, "value": nil, "source": nil, "counts": "now", "in_force": def}
		case "site":
			return map[string]any{"ok": true, "key": key, "value": json.Number("90"), "source": "fab settings", "file": siteFile, "counts": "now"}
		default:
			val := any(json.Number("20"))
			if key == "node.pin_patience_s" {
				val = json.Number("180")
			}
			return map[string]any{"ok": true, "key": key, "value": val, "source": "policy file", "file": policyFile, "counts": "now"}
		}
	})
	say := func(answer string) (int, string, string) {
		return captureStdoutStderr(t, func() int { return saySettings(json.RawMessage(answer)) })
	}
	cfgGet := func(key string) (int, string, string) {
		return captureStdoutStderr(t, func() int { return cmdConfig([]string{"get", key}) })
	}

	// 1. Both verbs print the exact same value and policy file path for both criterion keys.
	for _, tc := range []struct {
		key, def, want string
	}{
		{"placement.admit_io_pressure_max_pct", "5.0", "20"},
		{"node.pin_patience_s", "60", "180"},
	} {
		ask := `{"rc":1,"out":[],"err":["old"],"fabd":{"op":"config.get","key":"` + tc.key + `","reads":"live","default":` + tc.def + `}}`
		rcS, outS, errS := say(ask)
		rcC, outC, errC := cfgGet(tc.key)
		if rcS != 0 || errS != "" {
			t.Fatalf("settings get %s: rc=%d out=%q err=%q", tc.key, rcS, outS, errS)
		}
		if rcC != 0 || errC != "" {
			t.Fatalf("config get %s: rc=%d out=%q err=%q", tc.key, rcC, outC, errC)
		}
		if !strings.Contains(outS, tc.key+" = "+tc.want) || !strings.Contains(outS, policyFile) {
			t.Fatalf("settings get %s must name value %s and file %s: %q", tc.key, tc.want, policyFile, outS)
		}
		if !strings.Contains(outC, `"value": `+tc.want) || !strings.Contains(outC, policyFile) {
			t.Fatalf("config get %s must name value %s and file %s: %q", tc.key, tc.want, policyFile, outC)
		}
	}

	// 2. --json carries value and exact file path.
	askJSON := `{"rc":1,"out":[],"err":["old"],"fabd":{"op":"config.get","key":"placement.admit_io_pressure_max_pct","reads":"live","default":5.0,"json":true}}`
	if rc, out, stderr := say(askJSON); rc != 0 || stderr != "" || !strings.Contains(out, `"value":20`) && !strings.Contains(out, `"value": 20`) || !strings.Contains(out, policyFile) {
		t.Fatalf("settings get --json: rc=%d out=%q err=%q", rc, out, stderr)
	}

	// 3. fab settings (_global/settings.json) names that file.
	mode = "site"
	askPin := `{"rc":1,"out":[],"err":["old"],"fabd":{"op":"config.get","key":"node.pin_patience_s","reads":"live","default":60}}`
	if rc, out, stderr := say(askPin); rc != 0 || stderr != "" || !strings.Contains(out, "node.pin_patience_s = 90") || !strings.Contains(out, siteFile) {
		t.Fatalf("settings get from fab settings: rc=%d out=%q err=%q", rc, out, stderr)
	}

	// 4. Clean fallback when no override is set.
	mode = "unset"
	askPSI := `{"rc":1,"out":[],"err":["old"],"fabd":{"op":"config.get","key":"placement.admit_io_pressure_max_pct","reads":"live","default":5.0}}`
	if rc, out, stderr := say(askPSI); rc != 0 || stderr != "" || !strings.Contains(out, "placement.admit_io_pressure_max_pct = 5.0 (fabd holds none: the default)") {
		t.Fatalf("unset fallback: rc=%d out=%q err=%q", rc, out, stderr)
	}

	// 5. Unreadable policy file fails loudly on BOTH verbs and NEVER prints shipped default.
	mode = "unreadable"
	rcS, outS, errS := say(askPSI)
	rcC, outC, errC := cfgGet("placement.admit_io_pressure_max_pct")
	if rcS == 0 || strings.Contains(outS, "5.0") || !strings.Contains(errS, policyFile) {
		t.Fatalf("unreadable settings get must fail and never print default: rc=%d out=%q err=%q", rcS, outS, errS)
	}
	if rcC == 0 || strings.Contains(outC, "5.0") || !strings.Contains(errC, policyFile) {
		t.Fatalf("unreadable config get must fail and never print default: rc=%d out=%q err=%q", rcC, outC, errC)
	}
}
