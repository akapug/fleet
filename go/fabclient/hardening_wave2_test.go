package fabclient

import (
	"bytes"
	"encoding/json"
	"errors"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type wave2CustomSig string

func (s wave2CustomSig) String() string { return string(s) }
func (wave2CustomSig) Signal()          {}

func wave2RunGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func wave2InitRepo(t *testing.T, commits int) (string, string) {
	t.Helper()
	repo := t.TempDir()
	wave2RunGit(t, repo, "init", "-q", "-b", "feat/wave2")
	for i := 0; i < commits; i++ {
		body := strings.Repeat("x", i+1) + "\n"
		if err := os.WriteFile(filepath.Join(repo, "f.txt"), []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
		wave2RunGit(t, repo, "add", "f.txt")
		wave2RunGit(t, repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "c")
	}
	return repo, wave2RunGit(t, repo, "rev-parse", "HEAD")
}

func TestHardeningWave2GitFsmonitorEnvZeroArgsAncestorsAndShipSource(t *testing.T) {
	repo, head := wave2InitRepo(t, 3)

	t.Run("fsmonitor_blocked_and_env_scrubbed", func(t *testing.T) {
		marker := filepath.Join(t.TempDir(), "fsmonitor-ran")
		wave2RunGit(t, repo, "config", "core.fsmonitor", "sh -c 'echo x > "+marker+"'")
		t.Cleanup(func() {
			cmd := exec.Command("git", "-C", repo, "config", "--unset", "core.fsmonitor")
			cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
			_ = cmd.Run()
		})
		if _, err := Git(repo, "status", "--porcelain"); err != nil {
			t.Fatalf("Git(status): %v", err)
		}
		if _, _, err := Snapshot(repo); err != nil {
			t.Fatalf("Snapshot: %v", err)
		}
		if got := HeldCommits(repo, []any{head}); len(got) != 1 || got[0] != head {
			t.Fatalf("HeldCommits = %v, want [%s]", got, head)
		}
		if _, err := os.Stat(marker); err == nil {
			t.Fatalf("repo-local core.fsmonitor executed and created %s", marker)
		}

		t.Setenv("GIT_CONFIG_PARAMETERS", "'core.fsmonitor=echo bad'")
		t.Setenv("GIT_CONFIG_COUNT", "1")
		t.Setenv("GIT_CONFIG_KEY_0", "core.fsmonitor")
		t.Setenv("GIT_CONFIG_VALUE_0", "echo bad")
		t.Setenv("GIT_EXTERNAL_DIFF", "/bin/true")
		t.Setenv("GIT_SSH_COMMAND", "echo bad")
		t.Setenv("GIT_CONFIG_GLOBAL", "/dev/null")
		env := gitEnv(nil)
		var sawGlobal bool
		for _, kv := range env {
			k, _, _ := strings.Cut(kv, "=")
			switch k {
			case "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0",
				"GIT_EXTERNAL_DIFF", "GIT_SSH_COMMAND":
				t.Fatalf("gitEnv leaked dangerous var %q", kv)
			case "GIT_CONFIG_GLOBAL":
				sawGlobal = true
			}
		}
		if !sawGlobal {
			t.Fatal("gitEnv dropped GIT_CONFIG_GLOBAL")
		}
	})

	t.Run("git_zero_args_no_panic", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("Git(repo) with 0 args panicked: %v", r)
			}
		}()
		if _, err := Git(repo); err == nil {
			t.Fatal("Git(repo) with 0 args returned nil error; want error")
		}
	})

	t.Run("ancestors_shift_overflow_clamped", func(t *testing.T) {
		for _, most := range []int{32, 64, 65} {
			got, err := AncestorsOf(repo, head, most)
			if err != nil {
				t.Fatalf("AncestorsOf(most=%d) err = %v, want nil", most, err)
			}
			if len(got) != 2 {
				t.Fatalf("AncestorsOf(most=%d) = %v (len %d), want 2 ancestors", most, got, len(got))
			}
		}
	})

	t.Run("ship_source_refuses_bad_tip_and_negative_pack_threads", func(t *testing.T) {
		bNeg := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
			return map[string]any{"ok": true, "pack_threads": -1}, nil
		})
		if _, err := ShipSource(bNeg, repo, "p", "r", head, nil); err == nil || !strings.Contains(err.Error(), "pack_threads") {
			t.Fatalf("ShipSource(pack_threads=-1) err = %v, want pack_threads refusal", err)
		}

		bOK := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
			return map[string]any{"ok": true, "pack_threads": 1}, nil
		})
		for _, badTip := range []string{"../heads/main", "-d", "--stdin"} {
			if _, err := ShipSource(bOK, repo, "p", "r", badTip, nil); err == nil || !strings.Contains(err.Error(), "invalid tip") {
				t.Fatalf("ShipSource(%q) err = %v, want invalid tip refusal", badTip, err)
			}
		}
	})

	t.Run("shallow_safe_refuses_option_tree", func(t *testing.T) {
		shallowDir := filepath.Join(t.TempDir(), "shallow")
		cmd := exec.Command("git", "clone", "-q", "--depth=1", "file://"+repo, shallowDir)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git clone --depth=1: %v\n%s", err, out)
		}
		if _, err := ShallowSafe(shallowDir, head, "-S", nil); err == nil || !strings.Contains(err.Error(), "invalid tree") {
			t.Fatalf("ShallowSafe(tree=\"-S\") err = %v, want invalid tree refusal", err)
		}
	})
}

func TestHardeningWave2GatewayInjectionBoundsAndDropMaster(t *testing.T) {
	prevEnding := ending.Swap(false)
	defer ending.Store(prevEnding)

	t.Run("nil_door_and_option_injection_refused", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("newGateway(nil, \"\") panicked: %v", r)
			}
		}()
		if _, err := newGateway(nil, ""); err == nil {
			t.Fatal("newGateway(nil, \"\") = nil error; want refusal")
		}

		stubDir := t.TempDir()
		marker := filepath.Join(stubDir, "ssh-invoked")
		stub := filepath.Join(stubDir, "ssh-stub")
		script := "#!/bin/sh\necho ran > " + marker + "\nexit 1\n"
		if err := os.WriteFile(stub, []byte(script), 0o700); err != nil {
			t.Fatal(err)
		}
		oldSSH := sshPath
		sshPath = stub
		t.Cleanup(func() { sshPath = oldSSH })

		baseDoor := func() *Door {
			return &Door{
				User:       "u",
				Host:       "127.0.0.1",
				Port:       "22",
				Identity:   filepath.Join(stubDir, "id"),
				KnownHosts: filepath.Join(stubDir, "kh"),
				Alias:      "fabd",
				IPQoS:      "none",
			}
		}
		cases := []struct {
			name string
			mut  func(*Door) string
		}{
			{"ipqos_newline", func(d *Door) string { d.IPQoS = "none\nProxyCommand=id"; return "" }},
			{"alias_newline", func(d *Door) string { d.Alias = "fabd\nProxyCommand=id"; return "" }},
			{"port_option", func(d *Door) string { d.Port = "-oProxyCommand=id"; return "" }},
			{"user_at_inject", func(d *Door) string { d.User = "u@evil"; return "" }},
			{"path_newline", func(d *Door) string { return "/tmp/s\nProxyCommand=id" }},
		}
		for _, tc := range cases {
			d := baseDoor()
			p := tc.mut(d)
			g, err := newGateway(d, p)
			if err == nil {
				g.close()
				t.Fatalf("%s: newGateway succeeded; want refusal", tc.name)
			}
			if _, statErr := os.Stat(marker); statErr == nil {
				t.Fatalf("%s: newGateway spawned ssh before rejecting invalid field", tc.name)
			}
		}
	})

	t.Run("control_path_nil_negative_and_107_cap", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("controlPath(nil) panicked: %v", r)
			}
		}()
		if got := controlPath(nil); got != "" {
			t.Fatalf("controlPath(nil) = %q, want empty", got)
		}

		dir := t.TempDir()
		id := filepath.Join(dir, "id")
		if err := os.WriteFile(id+".pub", []byte("ssh-ed25519 AAAAwave2key test\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		oldBase := controlBase
		controlBase = dir
		t.Cleanup(func() { controlBase = oldBase })

		negDoor := &Door{User: "u", Host: "127.0.0.1", Port: "22", Identity: id, SSHPersistS: -1}
		if got := controlPath(negDoor); got != "" {
			t.Fatalf("controlPath(SSHPersistS=-1) = %q, want empty", got)
		}

		longBase := filepath.Join(dir, strings.Repeat("a", 85))
		controlBase = longBase
		okDoor := &Door{User: "u", Host: "127.0.0.1", Port: "22", Identity: id, SSHPersistS: 60}
		if got := controlPath(okDoor); got != "" {
			t.Fatalf("controlPath(len=%d > 107) = %q, want empty", len(got), got)
		}
	})

	t.Run("drop_master_preserves_regular_file", func(t *testing.T) {
		oldSSH := sshPath
		sshPath = "/bin/true"
		t.Cleanup(func() { sshPath = oldSSH })

		reg := filepath.Join(t.TempDir(), "precious.txt")
		if err := os.WriteFile(reg, []byte("keep\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		dropMaster(reg)
		if _, err := os.Stat(reg); err != nil {
			t.Fatalf("dropMaster deleted regular file %s: %v", reg, err)
		}
	})

	t.Run("tail_runes_negative_and_master_name_oversized", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("tailRunes panicked: %v", r)
			}
		}()
		if got := tailRunes("hello", -1); got != "" {
			t.Fatalf("tailRunes(\"hello\", -1) = %q, want empty", got)
		}
		id := filepath.Join(t.TempDir(), "big")
		bigPub := "ssh-ed25519 " + strings.Repeat("A", 100<<10) + " comment\n"
		if err := os.WriteFile(id+".pub", []byte(bigPub), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := masterName(id); got != "" {
			t.Fatalf("masterName(100KiB .pub) = %q, want empty refusal", got)
		}
	})
}

func TestHardeningWave2CancelNilDoubleReleaseAndSignalType(t *testing.T) {
	t.Run("nil_receiver_release_no_panic", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("nil HeldJob.Release() panicked: %v", r)
			}
		}()
		var h *HeldJob
		h.Release()
	})

	t.Run("nil_binding_hold_and_double_release_no_deadlock", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("holdJob(nil, ...) panicked: %v", r)
			}
		}()
		var out bytes.Buffer
		h := holdJob(nil, "p", "job_1", "k1", &out, false, time.Second, func(int) {})
		done := make(chan struct{})
		go func() {
			h.Release()
			h.Release()
			close(done)
		}()
		select {
		case <-done:
		case <-time.After(2 * time.Second):
			t.Fatal("second HeldJob.Release() deadlocked")
		}
	})

	t.Run("non_syscall_signal_no_panic", func(t *testing.T) {
		var out bytes.Buffer
		exits := make(chan int, 1)
		h := holdJob(&Binding{}, "p", "job_1", "k1", &out, false, time.Second, func(code int) {
			exits <- code
		})
		defer h.Release()
		h.sigs <- wave2CustomSig("custom")
		select {
		case code := <-exits:
			if code != ExitCancelled {
				t.Fatalf("custom signal exit = %d, want %d", code, ExitCancelled)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("custom signal did not exit cleanly")
		}
	})
}

func TestHardeningWave2JobIndexGlobalPoisonAndRelativeRoot(t *testing.T) {
	base := t.TempDir()
	fabHome := filepath.Join(base, "fab-home")
	globalRoot := filepath.Join(fabHome, "_global", "fabd-client")
	if err := os.MkdirAll(globalRoot, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(globalRoot, "token"), []byte("tok\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	globalConf := `{"socket":"/tmp/global.sock","token_file":"token","project":"_global","repo":"r"}`
	if err := os.WriteFile(filepath.Join(globalRoot, "fabd-client.json"), []byte(globalConf), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAB_HOME", fabHome)
	t.Setenv("FLEET_HOME", "")
	t.Setenv("MELD_HOME", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")

	t.Run("bind_for_job_refuses_global", func(t *testing.T) {
		if b, err := BindForJob("", "_global", ""); err == nil {
			t.Fatalf("BindForJob accepted reserved _global project and bound %+v", b)
		}
	})

	t.Run("poison_entry_relative_root_and_trailing_garbage", func(t *testing.T) {
		idxPath, err := JobIndexPath()
		if err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(filepath.Dir(idxPath), 0o700); err != nil {
			t.Fatal(err)
		}
		absRoot := filepath.Join(base, "valid-root")
		raw := `{"bad": 123, "job_rel": {"root": "../evil"}, "job_ok": {"root": "` + absRoot + `", "project": "p"}}`
		if err := os.WriteFile(idxPath, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
		if rec, ok := LookupJobRoot("job_ok"); !ok || rec.Root != absRoot {
			t.Fatalf("LookupJobRoot(job_ok) poisoned by bad entry: (%+v, %v)", rec, ok)
		}
		if rec, ok := LookupJobRoot("job_rel"); ok {
			t.Fatalf("LookupJobRoot accepted relative root: %+v", rec)
		}
		if err := RecordJobRoot("job_new", absRoot, "p", "r"); err != nil {
			t.Fatalf("RecordJobRoot: %v", err)
		}
		if rec, ok := LookupJobRoot("job_new"); !ok || rec.Root != absRoot {
			t.Fatalf("LookupJobRoot(job_new) after RecordJobRoot = (%+v, %v)", rec, ok)
		}
		if rec, ok := LookupJobRoot("job_ok"); !ok || rec.Root != absRoot {
			t.Fatalf("LookupJobRoot(job_ok) after RecordJobRoot = (%+v, %v)", rec, ok)
		}

		if err := os.WriteFile(idxPath, []byte(`{"job_ok":{"root":"`+absRoot+`"}} trailing`), 0o600); err != nil {
			t.Fatal(err)
		}
		if rec, ok := LookupJobRoot("job_ok"); ok {
			t.Fatalf("LookupJobRoot accepted trailing garbage: %+v", rec)
		}
	})
}

func TestHardeningWave2PlaceNullFloatInfAndNonStringHost(t *testing.T) {
	t.Run("null_settings_refused", func(t *testing.T) {
		home := t.TempDir()
		if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte("null"), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv("FLEET_HOME", home)
		t.Setenv("MELD_HOME", "")
		if got, err := fleetSettings([]string{"fabd_node.front_host"}); err == nil {
			t.Fatalf("fleetSettings accepted null JSON: %v", got)
		}
	})

	t.Run("float_port_and_inf_refused", func(t *testing.T) {
		home := t.TempDir()
		if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
			t.Fatal(err)
		}
		body := `{"fabd_node.front_host":"127.0.0.1","fabd_node.gateway_port":8724.0}`
		if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv("FLEET_HOME", home)
		t.Setenv("MELD_HOME", "")
		if got, err := placeDoor(map[string]any{"fabd_place": true}, "conf.json", nil); err == nil {
			t.Fatalf("placeDoor accepted float port 8724.0: %v", got)
		}
		if _, err := gatewayPort(math.Inf(1)); err == nil || !strings.Contains(err.Error(), "not a whole number") {
			t.Fatalf("gatewayPort(+Inf) err = %v, want \"not a whole number\"", err)
		}
	})

	t.Run("non_string_front_host_refused", func(t *testing.T) {
		read := func([]string) (map[string]any, error) {
			return map[string]any{"fabd_node.front_host": 12345, "fabd_node.host": "127.0.0.1"}, nil
		}
		if got, err := placeDoor(map[string]any{"fabd_place": true}, "conf.json", read); err == nil {
			t.Fatalf("placeDoor silently ignored non-string front_host: %v", got)
		}
	})
}

func TestHardeningWave2ProofNilAuthNulPubAndDirKey(t *testing.T) {
	t.Run("nil_or_empty_auth_refused", func(t *testing.T) {
		if out, err := json.Marshal(provedRequest{Request: Request{Op: "whoami"}, Auth: nil}); err == nil {
			t.Fatalf("provedRequest with nil Auth marshaled to %s; want error", out)
		}
		if out, err := json.Marshal(provedRequest{Request: Request{Op: "whoami"}, Auth: &socketProof{}}); err == nil {
			t.Fatalf("provedRequest with empty Auth marshaled to %s; want error", out)
		}
	})

	ack := map[string]any{"domain_id": "dom1", "challenge": "chal1"}

	t.Run("pub_nul_injection_refused_before_keygen", func(t *testing.T) {
		id := filepath.Join(t.TempDir(), "id")
		if err := os.WriteFile(id, []byte("not-a-key\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(id+".pub", []byte("ssh-ed25519 AAAA\x00injected comment\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		_, err := prove(id, ack, time.Second)
		var refused *Refused
		if !errors.As(err, &refused) || !strings.Contains(refused.Detail, "public key is malformed") {
			t.Fatalf("prove(NUL in .pub) err = %v, want Refused(public key is malformed)", err)
		}
	})

	t.Run("directory_identity_refused_before_keygen", func(t *testing.T) {
		idDir := filepath.Join(t.TempDir(), "id-dir")
		if err := os.MkdirAll(idDir, 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(idDir+".pub", []byte("ssh-ed25519 AAAAvalidkey comment\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		_, err := prove(idDir, ack, time.Second)
		var refused *Refused
		if !errors.As(err, &refused) || !strings.Contains(refused.Detail, "private key is unreadable") {
			t.Fatalf("prove(dir identity) err = %v, want Refused(private key is unreadable)", err)
		}
	})
}

func TestHardeningWave2SettingsNilBindingAndDurationOverflow(t *testing.T) {
	t.Run("keep_on_loss_nil_binding", func(t *testing.T) {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("KeepOnLoss(nil) panicked: %v", r)
			}
		}()
		if !KeepOnLoss(nil) {
			t.Fatal("KeepOnLoss(nil) = false, want shipped default true")
		}
	})

	t.Run("seconds_and_chunk_timeout_overflow_clamped", func(t *testing.T) {
		if got := seconds(-5); got != 0 {
			t.Fatalf("seconds(-5) = %v, want 0", got)
		}
		for _, n := range []int64{10_000_000_000, 18_446_744_074, math.MaxInt64} {
			if got := seconds(n); got != time.Duration(math.MaxInt64) {
				t.Fatalf("seconds(%d) = %v, want MaxInt64", n, got)
			}
		}
		bHuge := &Binding{Gateway: &Door{Tuned: map[string]int64{"data_host_timeout_s": 10_000_000_000}}}
		if got := ChunkTimeout(bHuge, 0, 0); got != time.Duration(math.MaxInt64) {
			t.Fatalf("ChunkTimeout(huge base) = %v, want MaxInt64", got)
		}
		bSlow := &Binding{Gateway: &Door{Tuned: map[string]int64{"data_host_send_bytes_per_s": 1}}}
		if got := ChunkTimeout(bSlow, math.MaxInt64, 0); got != time.Duration(math.MaxInt64) {
			t.Fatalf("ChunkTimeout(MaxInt64 bytes) = %v, want MaxInt64", got)
		}
		if got := doorSetting(&Door{Tuned: map[string]int64{"server_alive_s": -5}}, "server_alive_s"); got <= 0 {
			t.Fatalf("doorSetting(negative tuned) = %d, want shipped default > 0", got)
		}
	})
}

func TestHardeningWave2SupersedeFramingCollisionAndMaxLength(t *testing.T) {
	repo, _ := wave2InitRepo(t, 1)

	k1 := SupersedeKey(repo, []string{"cmd", "\x01ref=v1"}, "", "", "")
	k2 := SupersedeKey(repo, []string{"cmd"}, "v1", "", "")
	if k1 == "" || k2 == "" || k1 == k2 {
		t.Fatalf("SupersedeKey ref framing collision: k1=%q k2=%q", k1, k2)
	}

	k3 := SupersedeKey(repo, []string{"a\x00b"}, "", "", "")
	k4 := SupersedeKey(repo, []string{"a", "b"}, "", "", "")
	if k3 == "" || k4 == "" || k3 == k4 {
		t.Fatalf("SupersedeKey NUL framing collision: k3=%q k4=%q", k3, k4)
	}

	kAgain := SupersedeKey(repo, []string{"cmd"}, "v1", "", "")
	if kAgain != k2 {
		t.Fatalf("SupersedeKey not deterministic: %q != %q", kAgain, k2)
	}

	longBranch := strings.Repeat("a", 200) + "/" + strings.Repeat("b", 200) + "/" + strings.Repeat("c", 100)
	wave2RunGit(t, repo, "checkout", "-q", "-b", longBranch)
	if got := SupersedeKey(repo, []string{"cmd"}, "", "", ""); len(got) > 512 {
		t.Fatalf("SupersedeKey on 502-byte branch exceeded 512 bytes (len=%d)", len(got))
	}
}
