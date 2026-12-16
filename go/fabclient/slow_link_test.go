package fabclient_test

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

func readFrame(r io.Reader) ([]byte, error) {
	var lenBuf [4]byte
	if _, err := io.ReadFull(r, lenBuf[:]); err != nil {
		return nil, err
	}
	n := binary.BigEndian.Uint32(lenBuf[:])
	body := make([]byte, n)
	if _, err := io.ReadFull(r, body); err != nil {
		return nil, err
	}
	return body, nil
}

func writeFrame(w io.Writer, body []byte) error {
	var lenBuf [4]byte
	binary.BigEndian.PutUint32(lenBuf[:], uint32(len(body)))
	if _, err := w.Write(lenBuf[:]); err != nil {
		return err
	}
	_, err := w.Write(body)
	return err
}

// TestRealFabdSlowLinkDataHostTimeoutResume (task/13608) proves against a real isolated fabd
// behind a slow-link proxy that DATA_HOST_TIMEOUT on an input chunk is treated as a resumable cut:
// the client asks input.have (or input.check for tar) for what the host already kept and continues
// from that offset without re-sending byte 0.
func TestRealFabdSlowLinkDataHostTimeoutResume(t *testing.T) {
	t.Parallel()
	tree := os.Getenv("FABD_REAL_TREE")
	if tree == "" {
		if in := os.Getenv("FAB_INPUT_DIR"); in != "" {
			if _, err := os.Stat(filepath.Join(in, "fabd", "service.py")); err == nil {
				tree = in
			}
		}
	}
	if tree == "" {
		t.Skip("FABD_REAL_TREE not set (pass --input carrying fabd/ to qualify against real isolated fabd)")
	}

	base, err := os.MkdirTemp("/tmp", "gen5-slowlink-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(base) })

	stateRoot := filepath.Join(base, "state")
	clientDir := filepath.Join(base, "client")
	inputDir := filepath.Join(base, "input")
	if err := os.MkdirAll(inputDir, 0o755); err != nil {
		t.Fatal(err)
	}
	// 40 KiB synthetic payload -> 3 ranged chunks at chunk_bytes=16384.
	payload := bytes.Repeat([]byte("slow-link-chunk-"), 2560)
	if err := os.WriteFile(filepath.Join(inputDir, "big.bin"), payload, 0o644); err != nil {
		t.Fatal(err)
	}

	bootstrap := filepath.Join(base, "bootstrap.py")
	script := `import json, os, socket, subprocess, sys, time
tree, state, client_dir = sys.argv[1], sys.argv[2], sys.argv[3]
sys.path.insert(0, tree)
from fabd import PROTO, client, wire
env = {k: v for k, v in os.environ.items() if not k.startswith(("FAB", "FLEET"))}
entry = (
    f"import sys; sys.path.insert(0, {tree!r}); "
    "from fabd.executors import LocalProcess; LocalProcess.stream_artifacts = None; "
    "from fabd.service import main; sys.exit(main())"
)
init = subprocess.run([sys.executable, "-I", "-c", entry, "--state-root", state, "init", "--name", "t"],
                      capture_output=True, text=True, env=env)
if init.returncode != 0:
    raise RuntimeError(f"fabd init rc={init.returncode}: stderr={init.stderr} stdout={init.stdout}")
info = json.loads(init.stdout)
conf_path = os.path.join(state, "fabd.json")
with open(conf_path) as f:
    conf = json.load(f)
conf["policy"].update({
    "monitor.poll_s": 1,
    "dispatch.retry_backoff_s": 1,
    "wait.max_ms": 2000,
    "storage.high_water_free_bytes": 1 << 20,
    "input.chunk_bytes": 16384,
})
with open(conf_path, "w") as f:
    json.dump(conf, f, indent=1)
log_path = os.path.join(os.path.dirname(state), "fabd.log")
logf = open(log_path, "ab")
proc = subprocess.Popen([sys.executable, "-I", "-c", entry, "--state-root", state, "serve"],
                        stdout=logf, stderr=subprocess.STDOUT, env=env, stdin=subprocess.DEVNULL)
deadline = time.monotonic() + 20
while time.monotonic() < deadline:
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(2)
            s.connect(info["socket"])
            wire.write_frame(s, {"op": "hello", "proto": PROTO, "client": "t"})
            if wire.read_frame(s).get("ok"):
                break
    except Exception:
        pass
    if proc.poll() is not None:
        raise RuntimeError("fabd exited: " + open(log_path).read()[-800:])
    time.sleep(0.05)
else:
    raise RuntimeError("fabd never became ready")
with open(info["admin_token_file"]) as f:
    admin = client.Binding(info["socket"], f.read().strip())
client.call(admin, {"op": "admin.project.add", "name": "p"})
client.call(admin, {"op": "admin.repo.add", "project": "p", "name": "r"})
os.makedirs(client_dir, exist_ok=True)
ident = os.path.join(client_dir, "id_ed25519")
subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "slowlink", "-f", ident],
               check=True, stdin=subprocess.DEVNULL, capture_output=True)
with open(ident + ".pub") as f:
    pub = f.read()
pr = client.call(admin, {"op": "admin.principal.add", "name": "slowlink", "public_key": pub, "fleet": "gen5"})
client.call(admin, {"op": "admin.grant.add", "principal": pr["principal"], "project": "p",
                    "capabilities": ["*"], "repos": ["r"]})
with open(os.path.join(client_dir, "fabd-client.json"), "w") as f:
    json.dump({"socket": info["socket"], "identity": "id_ed25519", "project": "p", "repo": "r"}, f)
print(json.dumps({"pid": proc.pid, "socket": info["socket"]}), flush=True)
`
	if err := os.WriteFile(bootstrap, []byte(script), 0o600); err != nil {
		t.Fatal(err)
	}
	bootOut, err := exec.Command("python3", "-I", bootstrap, tree, stateRoot, clientDir).CombinedOutput()
	if err != nil {
		t.Fatalf("start real fabd: %v\n%s", err, bootOut)
	}
	var boot struct {
		PID    int    `json:"pid"`
		Socket string `json:"socket"`
	}
	if err := json.Unmarshal(bytes.TrimSpace(bootOut), &boot); err != nil {
		t.Fatalf("parse bootstrap %q: %v", bootOut, err)
	}
	t.Cleanup(func() {
		if p, err := os.FindProcess(boot.PID); err == nil {
			_ = p.Kill()
		}
	})

	// Slow-link proxy in front of real fabd: injects one DATA_HOST_TIMEOUT on chunk 2 (offset=16384).
	proxySock := filepath.Join(base, "proxy.sock")
	ln, err := net.Listen("unix", proxySock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })

	var mu sync.Mutex
	var blobOffsets []int64
	var injected atomic.Int32
	go func() {
		for {
			cli, err := ln.Accept()
			if err != nil {
				return
			}
			go func(cli net.Conn) {
				defer cli.Close()
				srv, err := net.Dial("unix", boot.Socket)
				if err != nil {
					return
				}
				defer srv.Close()
				// Frame 1: hello
				helloReq, err := readFrame(cli)
				if err != nil {
					return
				}
				if err := writeFrame(srv, helloReq); err != nil {
					return
				}
				helloAck, err := readFrame(srv)
				if err != nil {
					return
				}
				if err := writeFrame(cli, helloAck); err != nil {
					return
				}
				// Frame 2: op request
				reqBytes, err := readFrame(cli)
				if err != nil {
					return
				}
				var req map[string]any
				_ = json.Unmarshal(reqBytes, &req)
				op, _ := req["op"].(string)
				if op == "input.blobs" {
					off := fabclient.NumInt(req["offset"])
					length := fabclient.NumInt(req["length"])
					mu.Lock()
					blobOffsets = append(blobOffsets, off)
					mu.Unlock()
					// Simulate slow link + DATA_HOST_TIMEOUT on first attempt at chunk 2 (offset 16384).
					if off == 16384 && injected.CompareAndSwap(0, 1) {
						time.Sleep(120 * time.Millisecond)
						if length > 0 {
							_, _ = io.CopyN(io.Discard, cli, length)
						}
						_ = writeFrame(cli, []byte(`{"ok":false,"error":"DATA_HOST_TIMEOUT","detail":"simulated slow link chunk timeout"}`))
						return
					}
					if err := writeFrame(srv, reqBytes); err != nil {
						return
					}
					if length > 0 {
						// Throttle copy slightly to simulate slow link.
						time.Sleep(30 * time.Millisecond)
						if _, err := io.CopyN(srv, cli, length); err != nil {
							return
						}
					} else {
						_, _ = io.Copy(srv, cli)
					}
					resp, err := readFrame(srv)
					if err != nil {
						return
					}
					_ = writeFrame(cli, resp)
					return
				}
				// Forward all other ops verbatim (including streaming body if any).
				if err := writeFrame(srv, reqBytes); err != nil {
					return
				}
				done := make(chan struct{})
				go func() {
					_, _ = io.Copy(srv, cli)
					if uc, ok := srv.(*net.UnixConn); ok {
						_ = uc.CloseWrite()
					}
					close(done)
				}()
				_, _ = io.Copy(cli, srv)
				<-done
			}(cli)
		}
	}()

	b, err := fabclient.Bind(clientDir)
	if err != nil {
		t.Fatalf("LoadBinding: %v", err)
	}
	b.Socket = proxySock

	dig, err := fabclient.ShipInput(b, "p", "r", inputDir, nil)
	if err != nil {
		t.Fatalf("ShipInput over slow link with DATA_HOST_TIMEOUT failed: %v", err)
	}
	if len(dig) != 64 {
		t.Fatalf("unexpected digest %q", dig)
	}
	if injected.Load() != 1 {
		t.Fatalf("expected exactly 1 injected DATA_HOST_TIMEOUT, got %d", injected.Load())
	}
	mu.Lock()
	gotOffsets := append([]int64(nil), blobOffsets...)
	mu.Unlock()
	// Must have sent 0 once, 16384 twice (failed + resumed), and 32768 once — NEVER re-sent 0!
	wantOffsets := []int64{0, 16384, 16384, 32768}
	if len(gotOffsets) != len(wantOffsets) {
		t.Fatalf("blob chunk offsets = %v, want %v", gotOffsets, wantOffsets)
	}
	for i := range wantOffsets {
		if gotOffsets[i] != wantOffsets[i] {
			t.Fatalf("blob chunk offsets = %v, want %v", gotOffsets, wantOffsets)
		}
	}
}
