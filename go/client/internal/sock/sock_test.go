package sock

import (
	"bytes"
	"encoding/json"
	"errors"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

// opBudget is the client-side bound each authenticated op's round trip
// must stay inside on localhost — generous for shared CI (the PROTOCOL.md
// hook end-to-end target is ~50 ms p99; these ops ride the same transport
// and per-phase deadlines, and the test measures + logs actuals).
const opBudget = 500 * time.Millisecond

// repoRoot locates the checkout this test binary was built from — the
// fleetd package the end-to-end test spawns lives there.
func repoRoot(t *testing.T) string {
	t.Helper()
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	// client/internal/sock/sock_test.go -> repo root is three levels up.
	return filepath.Clean(filepath.Join(filepath.Dir(file), "..", "..", ".."))
}

func fleetdPython(t *testing.T) string {
	t.Helper()
	for _, name := range []string{"python3.14", "python3"} {
		if p, err := exec.LookPath(name); err == nil {
			return p
		}
	}
	t.Skip("no python3.14/python3 on PATH — fleetd end-to-end test skipped")
	return ""
}

// stagingFleetd is a real `python3 -m fleetd` compose() stack on a private
// temp state root — the same shape test_stagingcompose.py drives, spawned
// as a process so the Go client meets the actual daemon.
type stagingFleetd struct {
	state    string // <tmp>/state — compose's state_root; admin-key.json lives here
	sockPath string // <state>/run/fleetd.sock — the PROTOCOL.md layout
	stderr   *bytes.Buffer
}

func startFleetd(t *testing.T) *stagingFleetd {
	t.Helper()
	return startFleetdAt(t, filepath.Join(t.TempDir(), "state"))
}

func startFleetdAt(t *testing.T, state string) *stagingFleetd {
	t.Helper()
	if runtime.GOOS != "linux" {
		t.Skip("fleetd compose requires Linux SO_PEERCRED")
	}
	if err := os.Mkdir(state, 0o700); err != nil {
		t.Fatalf("state root: %v", err)
	}
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	var stderr bytes.Buffer
	cmd := exec.Command(fleetdPython(t), "-m", "fleetd",
		"--state-root", state, "--socket", sockPath)
	cmd.Env = append(os.Environ(), "PYTHONPATH="+repoRoot(t))
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		t.Fatalf("fleetd start: %v", err)
	}
	exited := make(chan struct{})
	go func() { cmd.Wait(); close(exited) }()
	t.Cleanup(func() {
		cmd.Process.Kill()
		select {
		case <-exited:
		case <-time.After(10 * time.Second):
			t.Error("fleetd did not exit after kill")
		}
	})
	deadline := time.Now().Add(30 * time.Second)
	for {
		select {
		case <-exited:
			t.Fatalf("fleetd exited during startup:\n%s", stderr.String())
		default:
		}
		if _, err := os.Stat(sockPath); err == nil {
			// The file exists from bind(), but fleetd listens a few ms later —
			// a dial in that window is ECONNREFUSED, not a missing socket.
			// Wait for the listener through the same dialUnix the client uses.
			listenDeadline := time.Now().Add(10 * time.Second)
			for {
				select {
				case <-exited:
					t.Fatalf("fleetd exited during startup:\n%s", stderr.String())
				default:
				}
				conn, err := dialUnix(net.Dialer{Timeout: 500 * time.Millisecond}, sockPath)
				if err == nil {
					conn.Close()
					return &stagingFleetd{state: state, sockPath: sockPath,
						stderr: &stderr}
				}
				if !errors.Is(err, syscall.ECONNREFUSED) {
					t.Fatalf("fleetd socket dial: %v\n%s", err, stderr.String())
				}
				if time.Now().After(listenDeadline) {
					t.Fatalf("fleetd socket never listened:\n%s", stderr.String())
				}
				time.Sleep(20 * time.Millisecond)
			}
		}
		if time.Now().After(deadline) {
			t.Fatalf("fleetd socket never appeared:\n%s", stderr.String())
		}
		time.Sleep(50 * time.Millisecond)
	}
}

func (f *stagingFleetd) admin(t *testing.T) *seatkey.Key {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for {
		key, err := seatkey.Load(filepath.Join(f.state, "admin-key.json"))
		if err == nil {
			return key
		}
		if time.Now().After(deadline) {
			t.Fatalf("admin key: %v\n%s", err, f.stderr.String())
		}
		time.Sleep(20 * time.Millisecond)
	}
}

// callOnce dials with the key, runs ONE request and closes — a
// connection carries the handshake and exactly one application request
// (PROTOCOL.md), so every op gets a fresh dial, exactly like the CLI.
// Returns the response plus the measured round-trip time (dial excluded).
func callOnce(t *testing.T, sockPath string, key *seatkey.Key, req proto.Request,
	timeout time.Duration) (proto.Response, time.Duration) {
	t.Helper()
	c, err := DialKey(sockPath, timeout, key)
	if err != nil {
		t.Fatalf("dial for %s: %v", req.Op, err)
	}
	defer c.Close()
	start := time.Now()
	resp, err := c.Call(req, timeout)
	if err != nil {
		t.Fatalf("call %s: %v", req.Op, err)
	}
	return resp, time.Since(start)
}

func dataObject(t *testing.T, resp proto.Response) map[string]any {
	t.Helper()
	if !resp.OK {
		t.Fatalf("op refused: %s", resp.Error)
	}
	var m map[string]any
	if err := json.Unmarshal(resp.Data, &m); err != nil {
		t.Fatalf("data not an object: %v (%s)", err, resp.Data)
	}
	return m
}

// The real path end to end: a composed fleetd on a private state root,
// the admin key compose() minted, and every new verb's op through DialKey.
// An unenrolled key and no key must answer authentication_required — the
// same refusal test_stagingcompose.py proves at the python layer.
func TestFleetdDomainOpsEndToEnd(t *testing.T) {
	f := startFleetd(t)
	token := f.admin(t)
	const timeout = 2 * time.Second
	var elapsed []time.Duration

	// -- session.whoami -------------------------------------------------
	resp, d := callOnce(t, f.sockPath, token,
		proto.Request{Op: "session.whoami"}, timeout)
	elapsed = append(elapsed, d)
	who := dataObject(t, resp)
	principal, _ := who["principal_id"].(string)
	session, _ := who["session_id"].(string)
	if principal == "" || session == "" {
		t.Fatalf("whoami missing identity: %v", who)
	}
	// env_seat is a claim, echoed only when sent.
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op:     "session.whoami",
		Fields: map[string]any{"env_seat": "claimed-seat"}}, timeout)
	elapsed = append(elapsed, d)
	if got := dataObject(t, resp)["env_seat"]; got != "claimed-seat" {
		t.Fatalf("env_seat not echoed: %v", resp.Data)
	}

	// -- settings.* -----------------------------------------------------
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op:     "settings.get",
		Fields: map[string]any{"key": "deploy.render_timeout_s"}}, timeout)
	elapsed = append(elapsed, d)
	got := dataObject(t, resp)
	if got["source"] != "default" {
		t.Fatalf("settings.get source: %v", got)
	}
	if _, ok := got["value"]; !ok {
		t.Fatalf("settings.get missing value: %v", got)
	}
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op: "settings.get_many",
		Fields: map[string]any{"keys": []string{
			"deploy.render_timeout_s", "hooks.unanswered.max_bytes"}}}, timeout)
	elapsed = append(elapsed, d)
	entries, ok := dataObject(t, resp)["entries"].(map[string]any)
	if !ok || len(entries) != 2 {
		t.Fatalf("get_many entries: %s", resp.Data)
	}
	resp, d = callOnce(t, f.sockPath, token,
		proto.Request{Op: "settings.version"}, timeout)
	elapsed = append(elapsed, d)
	if _, ok := dataObject(t, resp)["version"]; !ok {
		t.Fatalf("settings.version missing version: %s", resp.Data)
	}

	// -- events.* ---------------------------------------------------------
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op:     "events.append",
		Fields: map[string]any{"text": "fleetc e2e probe alpha"}}, timeout)
	elapsed = append(elapsed, d)
	if appended, _ := dataObject(t, resp)["appended"].(bool); !appended {
		t.Fatalf("events.append not appended: %s", resp.Data)
	}
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op:     "events.tail",
		Fields: map[string]any{"n": 10}}, timeout)
	elapsed = append(elapsed, d)
	tail := dataObject(t, resp)
	rows, _ := tail["rows"].([]any)
	found := false
	for _, r := range rows {
		if row, ok := r.(map[string]any); ok && row["summary"] == "fleetc e2e probe alpha" {
			found = true
			// The mutating path ran inside apply_operation: actor is the
			// attested session identity, exactly like the python test.
			if row["actor"] != session {
				t.Fatalf("event actor %v != session %q", row["actor"], session)
			}
		}
	}
	if !found {
		t.Fatalf("alpha row missing from tail: %s", resp.Data)
	}
	// since: byte-offset resume — a second append must appear in a tail
	// resumed from the first tail's cursor, and alpha must not.
	offset, _ := tail["offset"].(float64)
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op:     "events.append",
		Fields: map[string]any{"text": "fleetc e2e probe beta"}}, timeout)
	elapsed = append(elapsed, d)
	dataObject(t, resp)
	resp, d = callOnce(t, f.sockPath, token, proto.Request{
		Op: "events.tail",
		Fields: map[string]any{
			"n":     10,
			"since": int64(offset)}}, timeout)
	elapsed = append(elapsed, d)
	tail2 := dataObject(t, resp)
	rows2, _ := tail2["rows"].([]any)
	var sawAlpha, sawBeta bool
	for _, r := range rows2 {
		if row, ok := r.(map[string]any); ok {
			sawAlpha = sawAlpha || row["summary"] == "fleetc e2e probe alpha"
			sawBeta = sawBeta || row["summary"] == "fleetc e2e probe beta"
		}
	}
	if sawAlpha || !sawBeta {
		t.Fatalf("since-resume wrong: alpha=%v beta=%v rows=%v",
			sawAlpha, sawBeta, rows2)
	}

	// -- key law -----------------------------------------------------------
	stranger, err := seatkey.Load(writeKeyFile(t))
	if err != nil {
		t.Fatal(err)
	}
	for name, dial := range map[string]func() (*Client, error){
		"a key nobody enrolled": func() (*Client, error) {
			return DialKey(f.sockPath, timeout, stranger)
		},
		"no key": func() (*Client, error) {
			return Dial(f.sockPath, timeout)
		},
	} {
		bad, err := dial()
		if err != nil {
			t.Fatalf("%s: handshake should succeed, got %v", name, err)
		}
		resp, err := bad.Call(proto.Request{Op: "session.whoami"}, timeout)
		bad.Close()
		if err != nil {
			t.Fatalf("%s: call: %v", name, err)
		}
		if resp.OK || resp.Error != "authentication_required" {
			t.Fatalf("%s: got %+v, want authentication_required", name, resp)
		}
	}

	// -- a narrowly granted second seat is itself, and only itself ----------
	// The ordinary seat role may hold administration; this refusal tests the
	// explicitly narrow grant, not an obsolete assumption about role defaults.
	resp, _ = callOnce(t, f.sockPath, token, proto.Request{Op: "identity.add", Fields: map[string]any{
		"kind": "seat", "name": "second", "public_key": stranger.Public,
		"capabilities": []string{"session.open"}}}, timeout)
	dataObject(t, resp)
	resp, _ = callOnce(t, f.sockPath, stranger, proto.Request{Op: "session.whoami"}, timeout)
	if who := dataObject(t, resp); who["name"] != "second" {
		t.Fatalf("second seat whoami: %v", who)
	}
	resp, _ = callOnce(t, f.sockPath, stranger, proto.Request{Op: "identity.revoke",
		Fields: map[string]any{"name": "admin"}}, timeout)
	if resp.OK || resp.Error != "AUTH_DENIED" {
		t.Fatalf("a seat revoked the admin: %+v", resp)
	}

	// -- unauthenticated ops stay keyless ----------------------------------
	plain, err := Dial(f.sockPath, timeout)
	if err != nil {
		t.Fatalf("plain dial: %v", err)
	}
	resp, err = plain.Call(proto.Request{Op: "ping"}, timeout)
	plain.Close()
	if err != nil || !resp.OK {
		t.Fatalf("ping must stay keyless: resp=%+v err=%v", resp, err)
	}

	// -- budget: every op answered inside the localhost bound --------------
	for i, d := range elapsed {
		if d > opBudget {
			t.Fatalf("op %d round trip %v exceeds %v budget", i, d, opBudget)
		}
		t.Logf("domain op round trip %d: %v", i, d)
	}
	t.Logf("%d domain op round trips, max %v (bound %v)",
		len(elapsed), maxDuration(elapsed), opBudget)
}

// writeKeyFile is fleet/keysig.py's vector for seed bytes 0..63, in a file of its own.
func writeKeyFile(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "seat.json")
	doc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(path, []byte(doc), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}

func maxDuration(ds []time.Duration) time.Duration {
	var m time.Duration
	for _, d := range ds {
		if d > m {
			m = d
		}
	}
	return m
}

// The PROTOCOL.md rule this package exists to keep: an explicit selection is the
// only candidate, whether or not its socket exists, so a staging client can never
// reach production's fleetd.
// TestDialPastTheAddressLimit: a home deep enough to overflow sun_path still
// reaches the real daemon, and an absent socket there is still a dial error.
func TestDialPastTheAddressLimit(t *testing.T) {
	state := filepath.Join(t.TempDir(), strings.Repeat("deep-home-", 12))
	f := startFleetdAt(t, state)
	if len(f.sockPath) < sunPathBytes {
		t.Fatalf("control: %d bytes is not past the limit", len(f.sockPath))
	}
	c, err := DialKey(f.sockPath, 10*time.Second, f.admin(t))
	if err != nil {
		t.Fatalf("dial %d bytes: %v\n%s", len(f.sockPath), err, f.stderr.String())
	}
	c.Close()
	if _, err := Dial(f.sockPath+".absent", 2*time.Second); err == nil {
		t.Fatal("an absent long socket dialed")
	}
}

func TestResolveFailsClosed(t *testing.T) {
	home := t.TempDir()
	cases := []struct {
		name string
		env  map[string]string
		want string
	}{
		{"socket override wins", map[string]string{"FLEETD_SOCK": "/x/s.sock", "FLEET_HOME": "/y"}, "/x/s.sock"},
		{"fleet home is the only root", map[string]string{"FLEET_HOME": "/y"}, "/y/_global/run/fleetd.sock"},
		{"legacy rung", map[string]string{"MELD_HOME": "/old"}, "/old/_global/run/fleetd.sock"},
		{"new name over legacy", map[string]string{"FLEET_HOME": "/new", "MELD_HOME": "/old"}, "/new/_global/run/fleetd.sock"},
		{"the tilde expands as fleet_home does", map[string]string{"FLEET_HOME": "~/state"}, filepath.Join(home, "state/_global/run/fleetd.sock")},
		{"no selection is the install root", map[string]string{}, filepath.Join(home, ".fleet/_global/run/fleetd.sock")},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			for _, name := range []string{"FLEETD_SOCK", "FLEET_HOME", "MELD_HOME"} {
				t.Setenv(name, "") // restores it after the case
				os.Unsetenv(name)
			}
			t.Setenv("HOME", home)
			for name, value := range c.env {
				t.Setenv(name, value)
			}
			if got := Resolve(); got != c.want {
				t.Fatalf("Resolve() = %q, want %q", got, c.want)
			}
		})
	}
}
