package fabd

import (
	"bytes"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"io"
	"math"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestHardeningComputeRouteProjectTraversalAndDashSeparator(t *testing.T) {
	base := t.TempDir()
	fabHome := filepath.Join(base, "fab-home")
	evilRoot := filepath.Join(base, "evil-outside", "fabd-client")
	writeRouteFile(t, filepath.Join(evilRoot, routeClientFile), "{}")
	writeRouteFile(t, filepath.Join(fabHome, "_global", "fabd-client", routeClientFile), "{}")
	clearFabdEnv(t, fabHome)

	// 1. ResolveBind must refuse path-traversal --project values outside FAB_HOME.
	d := ResolveCall([]string{"whoami", "--project", "../evil-outside"}, RouteOptions{})
	if d.ExitCode != 2 || d.Root != "" {
		t.Fatalf("ResolveCall(--project ../evil-outside) = (exit=%d root=%q refusal=%q), want exit 2 and empty root",
			d.ExitCode, d.Root, d.Refusal)
	}

	// 2. ResolveBind must refuse reserved _global as a project name.
	d = ResolveCall([]string{"whoami", "--project", "_global"}, RouteOptions{})
	if d.ExitCode != 2 || d.Root != "" {
		t.Fatalf("ResolveCall(--project _global) = (exit=%d root=%q refusal=%q), want exit 2 and empty root",
			d.ExitCode, d.Root, d.Refusal)
	}

	// 3. FlagValue must stop at "--" and never read command flags after it.
	if got := FlagValue([]string{"land", "--", "--project", "after-dash"}, "project"); got != "" {
		t.Fatalf("FlagValue past -- returned %q, want empty", got)
	}

	// 4. RoleForm must ignore --host and --strict appearing after "--".
	var pinCalls atomic.Int32
	sock := fakeRouteFabd(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.pin" {
			pinCalls.Add(1)
			if fields["word"] == "build-primary" {
				return map[string]any{"ok": true, "kind": "role"}
			}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "unknown"}
	})
	root := t.TempDir()
	token := filepath.Join(t.TempDir(), "token")
	writeRouteFile(t, token, "tok\n")
	conf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "p", "repo": "r"})
	writeRouteFile(t, filepath.Join(root, routeClientFile), string(conf))

	afterDash := RoleForm([]string{"test", "--", "tool", "--host", "build-primary", "--strict", "why"}, root)
	if afterDash != nil || pinCalls.Load() != 0 {
		t.Fatalf("RoleForm rewrote --host after --: got=%v pinCalls=%d, want nil and 0 calls",
			afterDash, pinCalls.Load())
	}

	keepCmdStrict := RoleForm([]string{"test", "--host", "build-primary", "--", "tool", "--strict", "why"}, root)
	want := "test --role build-primary -- tool --strict why"
	if strings.Join(keepCmdStrict, " ") != want {
		t.Fatalf("RoleForm stripped --strict after --: got %q, want %q", strings.Join(keepCmdStrict, " "), want)
	}
}

func TestHardeningTestResourcesRejectsNonPositiveAndOverflow(t *testing.T) {
	t.Parallel()
	cases := []struct {
		name    string
		cores   string
		memory  string
		scratch string
		wall    string
	}{
		{"negative cores", "-4", "", "", ""},
		{"negative memory", "", "-2", "", ""},
		{"negative scratch", "", "", "-0.5", ""},
		{"negative wall", "", "", "", "-10"},
		{"zero cores", "0", "", "", ""},
		{"zero wall", "", "", "", "0"},
		{"sub-unit cores truncates to zero", "0.0001", "", "", ""},
		{"overflow memory", "", "1e20", "", ""},
		{"overflow cores to inf", "1e308", "", "", ""},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			res, err := TestResources(tc.cores, tc.memory, tc.scratch, tc.wall)
			if err == nil {
				t.Fatalf("TestResources(%q, %q, %q, %q) = %v, nil; want error",
					tc.cores, tc.memory, tc.scratch, tc.wall, res)
			}
		})
	}
	res, err := TestResources("4", "2", "1.5", "30")
	if err != nil || res["cpu_millicores"] != int64(4000) || res["wall_ms"] != int64(30*60000) {
		t.Fatalf("TestResources valid inputs = (%v, %v)", res, err)
	}
}

func TestHardeningFollowLogProgressExitRangeAndTail(t *testing.T) {
	t.Parallel()
	t.Run("stalled_log_next_refused", func(t *testing.T) {
		var calls atomic.Int32
		b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
			if calls.Add(1) >= 5 {
				return map[string]any{"ok": false, "error": "TEST_LOOP_CAP", "detail": "stalled"}, nil
			}
			return map[string]any{
				"ok":   true,
				"text": base64.StdEncoding.EncodeToString([]byte("hi\n")),
				"next": 0,
				"eof":  false,
			}, nil
		})
		var out bytes.Buffer
		err := PrintLog(b, "p", "job_1", "", &out, io.Discard)
		if err == nil || strings.Contains(err.Error(), "TEST_LOOP_CAP") || calls.Load() != 1 {
			t.Fatalf("PrintLog on stalled next=0: err=%v calls=%d, want immediate progress error after 1 call",
				err, calls.Load())
		}
	})

	t.Run("exit_for_failed_never_wraps_to_zero", func(t *testing.T) {
		for _, tc := range []struct {
			code string
			want int
		}{
			{"256", 1},
			{"-256", 1},
			{"-1", 1},
			{"255", 255},
		} {
			got := ExitFor(map[string]any{"state": "FAILED", "exit_code": json.Number(tc.code)})
			if got != tc.want {
				t.Fatalf("ExitFor(FAILED, %s) = %d, want %d", tc.code, got, tc.want)
			}
		}
	})

	t.Run("tail_rejects_negative_lines", func(t *testing.T) {
		var calls atomic.Int32
		b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
			calls.Add(1)
			return map[string]any{"ok": true, "job": map[string]any{"state": "SUCCEEDED", "terminal": true}}, nil
		})
		var out, errOut bytes.Buffer
		if _, err := Tail(b, "p", "job_1", -5, true, &out, &errOut); err == nil || calls.Load() != 0 {
			t.Fatalf("Tail(lines=-5): err=%v calls=%d, want local refusal with 0 calls", err, calls.Load())
		}
	})

	t.Run("tail_refuses_missing_wait_revision", func(t *testing.T) {
		var waitCalls atomic.Int32
		b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
			switch req["op"] {
			case "job.get":
				return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_1", "state": "RUNNING", "terminal": false}}, nil
			case "job.log":
				return map[string]any{"ok": true, "text": "", "next": 0, "eof": true}, nil
			case "job.wait":
				if waitCalls.Add(1) >= 5 {
					return map[string]any{"ok": false, "error": "TEST_LOOP_CAP", "detail": "missing revision"}, nil
				}
				return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_1", "state": "RUNNING", "terminal": false}}, nil
			}
			return map[string]any{"ok": false, "error": "INVALID", "detail": "unexpected op"}, nil
		})
		var out, errOut bytes.Buffer
		_, err := Tail(b, "p", "job_1", 0, false, &out, &errOut)
		if err == nil || strings.Contains(err.Error(), "TEST_LOOP_CAP") || waitCalls.Load() != 1 {
			t.Fatalf("Tail on missing revision: err=%v waitCalls=%d, want immediate error after 1 wait",
				err, waitCalls.Load())
		}
	})
}

func TestHardeningFramingAndStrictJSON(t *testing.T) {
	t.Run("write_frame_rejects_oversized", func(t *testing.T) {
		var buf bytes.Buffer
		err := proto.WriteFrame(&buf, map[string]any{"pad": strings.Repeat("x", proto.MaxFrameBytes)})
		if err == nil || buf.Len() != 0 {
			t.Fatalf("WriteFrame(>MaxFrameBytes): err=%v wrote=%d, want error and 0 bytes written", err, buf.Len())
		}
	})

	t.Run("read_doc_rejects_null_and_trailing_delimiters", func(t *testing.T) {
		frameRaw := func(payload string) *bytes.Reader {
			var hdr [4]byte
			binary.BigEndian.PutUint32(hdr[:], uint32(len(payload)))
			raw := append(hdr[:], []byte(payload)...)
			return bytes.NewReader(raw)
		}
		for _, bad := range []string{"null", `{"ok":true}}`, `{"ok":true}]`} {
			if doc, err := readDoc(frameRaw(bad)); err == nil {
				t.Fatalf("readDoc(%q) = %v, nil; want error", bad, doc)
			}
		}
		doc, err := readDoc(frameRaw("{\"ok\":true}  \n"))
		if err != nil || doc["ok"] != true {
			t.Fatalf("readDoc(valid) = (%v, %v), want ok=true", doc, err)
		}
	})

	t.Run("bind_rejects_null_and_trailing_delimiter", func(t *testing.T) {
		dir := t.TempDir()
		tokPath := filepath.Join(dir, "token")
		if err := os.WriteFile(tokPath, []byte("tok\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv("FABD_CLIENT_ROOT", "")
		t.Setenv("FABD_SOCKET", "")
		t.Setenv("FABD_TOKEN_FILE", "")
		badConf := []byte(`{"socket":"/tmp/s.sock","token_file":"token"}}`)
		if err := os.WriteFile(filepath.Join(dir, "fabd-client.json"), badConf, 0o600); err != nil {
			t.Fatal(err)
		}
		if b, err := Bind(dir); err == nil {
			t.Fatalf("Bind(trailing }) = %+v, nil; want error", b)
		}

		t.Setenv("FABD_SOCKET", "/tmp/s.sock")
		t.Setenv("FABD_TOKEN_FILE", tokPath)
		if err := os.WriteFile(filepath.Join(dir, "fabd-client.json"), []byte("null"), 0o600); err != nil {
			t.Fatal(err)
		}
		if b, err := Bind(dir); err == nil {
			t.Fatalf("Bind(null json) = %+v, nil; want error", b)
		}
	})
}

func TestHardeningDoorConfSettingAndArtifactEnvNumber(t *testing.T) {
	t.Run("conf_setting_falls_back_on_invalid_values", func(t *testing.T) {
		for _, bad := range []any{"bogus", nil, true, json.Number("1.5"), json.Number("-3")} {
			got := confSetting(map[string]any{"door_remember_s": bad}, "door_remember_s", 60)
			if got != 60 {
				t.Fatalf("confSetting(%#v) = %d, want shipped default 60", bad, got)
			}
		}
		if got := confSetting(map[string]any{"door_remember_s": json.Number("0")}, "door_remember_s", 60); got != 0 {
			t.Fatalf("confSetting(0) = %d, want 0", got)
		}
		if got := confSetting(map[string]any{"door_remember_s": json.Number("15")}, "door_remember_s", 60); got != 15 {
			t.Fatalf("confSetting(15) = %d, want 15", got)
		}
	})

	t.Run("env_number_rejects_nan_and_inf", func(t *testing.T) {
		for _, raw := range []string{"NaN", "Inf", "+Inf", "-Inf"} {
			t.Setenv("FAB_ARTIFACT_RETRY_S", raw)
			got := envNumber("FAB_ARTIFACT_RETRY_S", 2, false)
			if math.IsNaN(got) || math.IsInf(got, 0) || got != 2 {
				t.Fatalf("envNumber(%q) = %v, want default 2", raw, got)
			}
		}
		t.Setenv("FAB_ARTIFACT_RETRY_S", "0")
		if got := envNumber("FAB_ARTIFACT_RETRY_S", 2, false); got != 0 {
			t.Fatalf("envNumber(0) = %v, want 0", got)
		}
		t.Setenv("FAB_ARTIFACT_RETRY_S", "1.5")
		if got := envNumber("FAB_ARTIFACT_RETRY_S", 2, false); got != 1.5 {
			t.Fatalf("envNumber(1.5) = %v, want 1.5", got)
		}
	})
}
