package main

import (
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

const generationEvent = "PreToolUse"

type generationExchange struct {
	generation string          // raw hello extension members, independent of the client's decoder
	reply      *proto.Response // nil to drop the connection after reading the hook
}

func listenGenerationFront(t *testing.T, path string, exchanges []generationExchange) func() {
	t.Helper()
	ln, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ln.Close() })
	done := make(chan error, 1)
	go func() {
		for i, exchange := range exchanges {
			_ = ln.SetDeadline(time.Now().Add(10 * time.Second))
			conn, err := ln.AcceptUnix()
			if err != nil {
				done <- err
				return
			}
			if i == len(exchanges)-1 {
				_ = ln.Close() // no further dials can succeed, but this connection stays open
			}
			err = func() error {
				defer conn.Close()
				_ = conn.SetDeadline(time.Now().Add(10 * time.Second))
				var hello, req map[string]any
				if err := proto.ReadFrame(conn, &hello); err != nil {
					return err
				}
				ack := json.RawMessage(`{"ok":true,"proto":1,"server":"fixture","min_proto":1,"max_proto":1` + exchange.generation + `}`)
				if err := proto.WriteFrame(conn, ack); err != nil {
					return err
				}
				if err := proto.ReadFrame(conn, &req); err != nil {
					return err
				}
				if hello["op"] != "hello" || req["op"] != "hook" || req["event"] != generationEvent || req["auth"] != nil {
					return fmt.Errorf("expected hello and an unsigned %s hook, got ops %v and %v, event %v, auth present %t", generationEvent, hello["op"], req["op"], req["event"], req["auth"] != nil)
				}
				if exchange.reply != nil {
					return proto.WriteFrame(conn, exchange.reply)
				}
				return nil
			}()
			if err != nil {
				done <- err
				return
			}
		}
		done <- nil
	}()
	return func() {
		t.Helper()
		if err := <-done; err != nil {
			t.Fatalf("fixture %s: %v", path, err)
		}
	}
}

func TestCurrentHookMissUsesTerminalFrontGeneration(t *testing.T) {
	const old = `,"release":"r-old","instance_id":"i-old"`
	const next = `,"release":"r-new","instance_id":"i-new"`
	const legacy = `,"instance_id":"legacy-instance"`
	const malformed = `,"release":{},"instance_id":"legacy-instance"`
	deadline := &proto.Response{Error: "hook_deadline", Detail: "fixture deadline"}
	handback := &proto.Response{Error: "hook_unavailable", Detail: "not_moved:fixture"}
	unsupported := &proto.Response{Error: "unsupported_field"}
	unready := &proto.Response{Error: "hook_unavailable", Detail: "front_unready:fixture"}
	broken := &proto.Response{Error: "hook_failed", Detail: "fixture body crashed"}
	denyExit := 2
	deny := &proto.Response{OK: true, Exit: &denyExit, Stderr: "fixture denial\n"}
	for _, tc := range []struct {
		name             string
		native, primary  []generationExchange
		why, release, id string
		detailPrefix     string
	}{
		{name: "native-deadline", native: []generationExchange{{old, deadline}}, why: "hook_deadline", release: "r-old", id: "i-old"},
		{name: "native-lost-reply", native: []generationExchange{{old, nil}}, why: "transport_failed", release: "r-old", id: "i-old"},
		{name: "primary-loud-miss", primary: []generationExchange{{old, broken}}, why: "hook_failed", release: "r-old", id: "i-old"},
		{name: "primary-is-terminal", native: []generationExchange{{old, handback}}, primary: []generationExchange{{next, deadline}}, why: "hook_deadline", release: "r-new", id: "i-new"},
		{name: "legacy-primary-clears-native", native: []generationExchange{{old, handback}}, primary: []generationExchange{{legacy, deadline}}, why: "hook_deadline"},
		{name: "no-primary-clears-native", native: []generationExchange{{old, handback}}, why: "dial_failed"},
		{name: "unsupported-field-redial", primary: []generationExchange{{old, unsupported}, {next, deadline}}, why: "hook_deadline", release: "r-new", id: "i-new"},
		{name: "unsupported-field-redial-fails", primary: []generationExchange{{old, unsupported}}, why: "call_failed"},
		{name: "unready-retains-last-call-if-redial-fails", native: []generationExchange{{old, unready}}, why: "hook_unavailable", release: "r-old", id: "i-old"},
		{
			name: "unready-lost-retry-keeps-last-answer", native: []generationExchange{{old, unready}, {next, nil}},
			why: "hook_unavailable", release: "r-old", id: "i-old", detailPrefix: "front_unready:fixture; waited ",
		},
		{name: "unready-new-call-replaces-old", native: []generationExchange{{old, unready}, {next, deadline}}, why: "hook_deadline", release: "r-new", id: "i-new"},
		{name: "legacy", primary: []generationExchange{{legacy, deadline}}, why: "hook_deadline"},
		{name: "malformed-optional-metadata", primary: []generationExchange{{malformed, deadline}}, why: "hook_deadline"},
		{name: "no-connection", why: "dial_failed"},
		{name: "denial-is-an-answer", primary: []generationExchange{{old, deny}}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			state, err := os.MkdirTemp("", "fg-") // stay below Unix socket's path limit
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(state) })
			primary := filepath.Join(state, "run", "fleetd.sock")
			if err := os.MkdirAll(filepath.Dir(primary), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[]}`), 0o600); err != nil {
				t.Fatal(err)
			}
			native := filepath.Join(state, "run", "fleetd-native.sock")
			var fixtures []func()
			if len(tc.native) != 0 {
				setRouteWords(t, primary, "ops", "hook")
				setRouteWords(t, primary, "events", generationEvent)
				fixtures = append(fixtures, listenGenerationFront(t, native, tc.native))
			}
			if len(tc.primary) != 0 {
				fixtures = append(fixtures, listenGenerationFront(t, primary, tc.primary))
			}
			out, stderr, rc := runCLIEnv(t, []string{
				sock.EnvNativeSock + "=" + native, sock.EnvSeatName + "=fixture-seat",
				"FLEET_HOOK_RESTART_WAIT_MS=0", "FLEET_HOOK_UNREADY_STEP_MS=40",
			}, `{"hook_event_name":"PreToolUse","tool_name":"Bash"}`, "hook", "--sock", primary, "--timeout", "5000", "--hello", "3000")
			for _, check := range fixtures {
				check()
			}
			ledger := filepath.Join(state, "hooks-unanswered.jsonl")
			if tc.why == "" {
				if _, err := os.Stat(ledger); !os.IsNotExist(err) || rc != 2 || out != "" || stderr != deny.Stderr {
					t.Fatalf("answered denial: rc=%d stdout=%q stderr=%q ledger stat=%v", rc, out, stderr, err)
				}
				return
			}
			switch tc.why {
			case "dial_failed", "hook_failed":
				prefix := "fleetc: dial "
				if tc.why == "hook_failed" {
					prefix = "fleetc: hook_failed\n"
				}
				if rc != 1 || out != "" || !strings.HasPrefix(stderr, prefix) || strings.Count(stderr, "\n") != 1 {
					t.Fatalf("loud miss: rc=%d stdout=%q stderr=%q", rc, out, stderr)
				}
			default:
				if !isUnread(generationEvent, out, stderr, rc) {
					t.Fatalf("unread: rc=%d stdout=%q stderr=%q", rc, out, stderr)
				}
			}
			rows := counterRows(t, state)
			if len(rows) != 1 || rows[0]["why"] != tc.why || rows[0]["event"] != generationEvent {
				t.Fatalf("want one %s row, got %v", tc.why, rows)
			}
			row := rows[0]
			if tc.detailPrefix != "" {
				detail, _ := row["detail"].(string)
				if !strings.HasPrefix(detail, tc.detailPrefix) {
					t.Fatalf("detail %q does not start with %q", detail, tc.detailPrefix)
				}
			}
			if by, _ := row["answered_by"].(string); by != "native" && by != "python" && by != "none" {
				t.Fatalf("a row must name the front that held the call, got answered_by=%v: %v", row["answered_by"], row)
			}
			if hb, ok := row["handback_reason"]; ok && hb != "fixture" {
				t.Fatalf("recorded handback_reason %v is not the fixture's not_moved reason: %v", hb, row)
			}
			if tc.release != "" {
				want := map[string]any{"release": tc.release, "instance_id": tc.id}
				if !reflect.DeepEqual(row["front_generation"], want) {
					t.Fatalf("terminal front_generation: got %v, want %v (row %v)", row["front_generation"], want, row)
				}
			} else {
				// Compare the original wire bytes (including key order and newline),
				// filling only the dynamic times from the actual legacy-shaped row.
				detail := ""
				if tc.why == "hook_deadline" {
					detail = `,"detail":"fixture deadline"`
				} else if tc.why == "call_failed" {
					detail = fmt.Sprintf(",\"detail\":%q", "dial "+primary+": dial unix "+primary+": connect: no such file or directory")
				}
				by := "python"
				if tc.why == "dial_failed" && len(tc.primary) == 0 {
					by = "none"
				}
				handback := ""
				if len(tc.native) != 0 {
					handback = `,"handback_reason":"fixture"`
				}
				want := fmt.Sprintf(`{"event":"PreToolUse","ts":%.0f,"why":%q%s,"seat":"fixture-seat","tool":"Bash","waited_ms":%.0f,"answered_by":%q%s}`+"\n", row["ts"], tc.why, detail, row["waited_ms"], by, handback)
				raw, err := os.ReadFile(ledger)
				if err != nil || string(raw) != want {
					t.Fatalf("unbound row changed bytes: got %q (%v), want %q", raw, err, want)
				}
			}
		})
	}
}
