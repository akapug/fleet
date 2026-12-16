package main

// task/11946, the door half. `fleet secrets put|rotate|remove|bind|unbind|log|list` and the identity grants are served by
// fleetd through cli.run. Their caller's key was resolved from $FLEETD_KEY_FILE alone and a `--key-file` was forwarded to
// fleetd as a verb word, so the operator's own key answered "not in fleet 0.1 yet" while the environment alone answered
// authentication_required. These tests pin the door both ways, and pin that the no-key refusal did not move.
//
// No test here reads, prints or asserts a key's contents: the fixture key is the package's synthetic vector (writeSeatKey),
// and the assertions are on exit code, which public key the client proved, and the words it forwarded.

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// seatKeyPublic is writeSeatKey's public half (fleet/keysig.py's vector for seed bytes 0..63): the key a call proved when
// it read that file, and nothing else.
const seatKeyPublic = "335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"

// fakeCliRun starts a fleetc-shaped socket that answers the handshake and ONE cli.run, recording the request. It answers
// `lines` and `rc`, as fleetd's cli.run does.
func fakeCliRun(t *testing.T, dir string) (socket string, request chan map[string]any, stop func()) {
	t.Helper()
	socket = filepath.Join(dir, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(socket), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	request = make(chan map[string]any, 1)
	done := make(chan struct{})
	go func() {
		defer close(done)
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		var hello, req map[string]any
		if proto.ReadFrame(conn, &hello) != nil {
			return
		}
		if proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "server": "fake/0.1",
			"min_proto": proto.Version, "max_proto": proto.Version,
			"domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil {
			return
		}
		if proto.ReadFrame(conn, &req) != nil {
			return
		}
		request <- req
		_ = proto.WriteFrame(conn, map[string]any{"ok": true,
			"data": map[string]any{"lines": []string{"synthetic"}, "notes": []string{}, "rc": 0}})
	}()
	return socket, request, func() {
		ln.Close()
		<-done
	}
}

// provedKey is the public key the recorded request was proved with, and its forwarded words. proto.Request marshals its
// Fields FLAT into the request object, so `words` and `auth` sit at the top level.
func provedKey(t *testing.T, request chan map[string]any) (key string, words []string) {
	t.Helper()
	select {
	case req := <-request:
		if auth, ok := req["auth"].(map[string]any); ok {
			key, _ = auth["key"].(string)
		}
		raw, _ := req["words"].([]any)
		for _, w := range raw {
			if s, ok := w.(string); ok {
				words = append(words, s)
			}
		}
		return key, words
	default:
		return "", nil
	}
}

// TestSecretsVerbHonoursTheCallerKeyFile is the door: a `--key-file` the caller typed is the key the client proves, and it
// is never forwarded to fleetd as a verb word. Pre-change the call forwarded it, and fleetd refused it as an unknown flag.
func TestSecretsVerbHonoursTheCallerKeyFile(t *testing.T) {
	dir := t.TempDir()
	socket, request, stop := fakeCliRun(t, dir)
	defer stop()
	t.Setenv("FLEETD_KEY_FILE", "")
	key := writeSeatKey(t)

	answer := serveCLI("secrets")([]string{"log", "--key-file", key}, routeCall{socket: socket})
	if !answer.served || answer.exit != 0 || answer.miss != nil {
		t.Fatalf("secrets log --key-file: %+v", answer)
	}
	proved, words := provedKey(t, request)
	if proved != seatKeyPublic {
		t.Fatalf("proved key %q, want the --key-file key %q", proved, seatKeyPublic)
	}
	if strings.Join(words, " ") != "secrets log" {
		t.Fatalf("forwarded words %v, want [secrets log] with no --key-file", words)
	}
}

// TestSecretsVerbHonoursTheEnvironmentKey is the other half: with no --key-file the environment's key is proved, as before.
func TestSecretsVerbHonoursTheEnvironmentKey(t *testing.T) {
	dir := t.TempDir()
	socket, request, stop := fakeCliRun(t, dir)
	defer stop()
	key := writeSeatKey(t)
	t.Setenv("FLEETD_KEY_FILE", key)

	answer := serveCLI("secrets")([]string{"list"}, routeCall{socket: socket})
	if !answer.served || answer.exit != 0 || answer.miss != nil {
		t.Fatalf("secrets list with FLEETD_KEY_FILE: %+v", answer)
	}
	proved, words := provedKey(t, request)
	if proved != seatKeyPublic {
		t.Fatalf("proved key %q, want the environment key %q", proved, seatKeyPublic)
	}
	if strings.Join(words, " ") != "secrets list" {
		t.Fatalf("forwarded words %v, want [secrets list]", words)
	}
}

// TestKeyFileWinsOverTheEnvironment pins the order every other authenticated verb uses (callOp): --key-file, then the env.
func TestKeyFileWinsOverTheEnvironment(t *testing.T) {
	dir := t.TempDir()
	socket, request, stop := fakeCliRun(t, dir)
	defer stop()
	// The environment names a file that does not read; the flag names the real one. A client that read the env first would
	// fail to load it and never dial.
	t.Setenv("FLEETD_KEY_FILE", filepath.Join(dir, "absent.json"))
	key := writeSeatKey(t)

	answer := serveCLI("secrets")([]string{"log", "--key-file", key}, routeCall{socket: socket})
	if !answer.served || answer.exit != 0 || answer.miss != nil {
		t.Fatalf("--key-file did not win over a bad FLEETD_KEY_FILE: %+v", answer)
	}
	if proved, _ := provedKey(t, request); proved != seatKeyPublic {
		t.Fatalf("proved key %q, want the --key-file key", proved)
	}
}

// TestIdentityGrantVerbHonoursTheCallerKeyFile: the identity grant path (`fleet seat identity-status`, the served verb that
// reports the caller's own proof and grants) resolves the same door. `fleet identity reconcile` is the client-parsed grant
// verb and already reads --key-file through domainFlags; this pins the cli.run one.
func TestIdentityGrantVerbHonoursTheCallerKeyFile(t *testing.T) {
	dir := t.TempDir()
	socket, request, stop := fakeCliRun(t, dir)
	defer stop()
	t.Setenv("FLEETD_KEY_FILE", "")
	key := writeSeatKey(t)

	answer := serveCLI("seat", "identity-status")([]string{"--key-file", key}, routeCall{socket: socket})
	if !answer.served || answer.exit != 0 || answer.miss != nil {
		t.Fatalf("seat identity-status --key-file: %+v", answer)
	}
	proved, words := provedKey(t, request)
	if proved != seatKeyPublic {
		t.Fatalf("proved key %q, want the --key-file key", proved)
	}
	if strings.Join(words, " ") != "seat identity-status" {
		t.Fatalf("forwarded words %v, want [seat identity-status]", words)
	}
}

// TestServeCliTextSplitsTransportFlagsBeforeTheVerb pins the split directly, so it fails on the pre-change source where
// there was no split at all: --key-file and --sock and --timeout are the client's, a bare `--` hands the rest to the verb,
// and a flag with no value is left for the verb to refuse rather than silently eaten.
func TestServeCliTextSplitsTransportFlagsBeforeTheVerb(t *testing.T) {
	cases := []struct {
		name     string
		args     []string
		keyFile  string
		timeout  int
		socket   string
		forwards []string
	}{
		{"key-file value", []string{"log", "--key-file", "/k"}, "/k", 0, "", []string{"log"}},
		{"key-file equals", []string{"--key-file=/k", "log"}, "/k", 0, "", []string{"log"}},
		{"sock and timeout", []string{"list", "--sock", "/s.sock", "--timeout=4000"}, "", 4000, "/s.sock", []string{"list"}},
		{"after a bare -- stays the verb's", []string{"run", "REF", "--", "/bin/tool", "--key-file", "/not-mine"},
			"", 0, "", []string{"run", "REF", "--", "/bin/tool", "--key-file", "/not-mine"}},
		{"a value-less flag is left to the verb", []string{"list", "--key-file"}, "", 0, "", []string{"list", "--key-file"}},
		{"a bad timeout is not this client's", []string{"list", "--timeout", "soon"}, "", 0, "", []string{"list"}},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			key, timeout, socket, forwarded := splitTransport(c.args)
			if key != c.keyFile || timeout != c.timeout || socket != c.socket {
				t.Fatalf("split %v = key %q timeout %d socket %q", c.args, key, timeout, socket)
			}
			if strings.Join(forwarded, "\x00") != strings.Join(c.forwards, "\x00") {
				t.Fatalf("split %v forwarded %v, want %v", c.args, forwarded, c.forwards)
			}
		})
	}
}

// TestNoSeatKeyRefusalIsUnchanged pins that with neither a --key-file nor FLEETD_KEY_FILE the verb still refuses at the
// front, exit 2, and reaches no service. The door must not have made the anonymous form work.
func TestNoSeatKeyRefusalIsUnchanged(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", "")
	os.Unsetenv("FLEETD_KEY_FILE")
	for _, words := range [][]string{{"secrets", "log"}, {"secrets", "list"}, {"seat", "identity-status"}} {
		answer := serveCLI(words...)(nil, routeCall{socket: filepath.Join(t.TempDir(), "absent.sock")})
		if !answer.served || answer.exit != 2 || answer.miss != nil {
			t.Fatalf("%v with no key: %+v", words, answer)
		}
	}
}

// TestErrorsMentionBothKeySources: a caller who reads the refusal should be told both spellings, never only the variable.
func TestErrorsMentionBothKeySources(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", "")
	_, err := cliCallKey(filepath.Join(t.TempDir(), "absent.sock"), []string{"secrets", "log"}, false, nil, "", cliCallTimeout)
	if err == nil || !strings.Contains(err.Error(), "--key-file") || !strings.Contains(err.Error(), "FLEETD_KEY_FILE") {
		t.Fatalf("no-key error names one source: %v", err)
	}
}
