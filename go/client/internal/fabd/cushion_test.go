package fabd

import (
	"archive/tar"
	"encoding/json"
	"errors"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// Independent of the submission floor unit, like the artifact fixture in overlay 390.
const cushionGiB = int64(1) << 30

func TestCushionFreeFloors(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv(cushionOverride, "off") // capture all three judgments, including quiet
	stat, log := statCushionVolume, logDiskOverride
	t.Cleanup(func() { statCushionVolume, logDiskOverride = stat, log })
	for _, c := range []struct {
		size, free   int64
		warn, refuse bool
	}{
		{600, 60 * cushionGiB, false, false},
		{600, 60*cushionGiB - 1, true, false},
		{1000, 20 * cushionGiB, true, false},
		{1000, 20*cushionGiB - 1, false, true},
		{100, 19 * cushionGiB, false, false}, // low free space alone is not enough
	} {
		statCushionVolume = func(string) (cushionVolume, error) {
			return cushionVolume{"/disk", c.size * cushionGiB, c.free, 1}, nil
		}
		var line string
		logDiskOverride = func(s string) { line = s }
		if code := CheckSubmitDisk(""); code != 0 || !strings.Contains(line, "/disk (holds ") ||
			strings.Contains(line, "at or over 90% used and under 60 GiB free") != c.warn || strings.Contains(line, "REFUSED this new job") != c.refuse {
			t.Fatalf("%d GiB with %d bytes free: exit=%d log=%q", c.size, c.free, code, line)
		}
	}
}

func TestSubmitCushionPolicyAndOverride(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FAB_HOME", home)
	t.Setenv("TMPDIR", filepath.Join(home, "tmp"))
	t.Setenv("FABD_CLIENT_ROOT", filepath.Join(home, "client"))
	t.Setenv(cushionOverride, "")
	stat, log := statCushionVolume, logDiskOverride
	t.Cleanup(func() { statCushionVolume, logDiskOverride = stat, log })
	var calls []string
	var logged []string
	var vol cushionVolume
	statCushionVolume = func(path string) (cushionVolume, error) {
		calls = append(calls, path)
		return vol, nil
	}
	logDiskOverride = func(line string) { logged = append(logged, line) }
	for _, c := range []struct {
		size, free int64
		code       int
	}{{20, 10, 0}, {1650, 48, 0}, {1800, 20, 0}, {1900, 19, ExitRefused}} {
		vol = cushionVolume{"/synthetic", c.size * cushionGiB, c.free * cushionGiB, 1}
		if code := CheckSubmitDisk(""); code != c.code {
			t.Fatalf("size=%d free=%d: exit=%d, want %d", c.size, c.free, code, c.code)
		}
	}
	if len(calls) != 8 || calls[0] != os.TempDir() || calls[1] != os.Getenv("FABD_CLIENT_ROOT") {
		t.Fatalf("default probes: %v", calls)
	}
	t.Setenv(cushionOverride, "yes")
	if code := CheckSubmitDisk(""); code != ExitRefused || len(logged) != 0 {
		t.Fatalf("wrong override bypassed a refusal: exit=%d log=%v", code, logged)
	}
	t.Setenv(cushionOverride, "off")
	if code := CheckSubmitDisk(""); code != 0 || len(logged) != 1 || !strings.Contains(logged[0], "OVERRIDDEN by FAB_DISK_CUSHION=off") ||
		strings.Count(logged[0], "/synthetic (holds ") != 1 || !strings.Contains(logged[0], "REFUSED this new job") {
		t.Fatalf("override: exit=%d log=%v", code, logged)
	}
	t.Setenv(cushionOverride, "")
	global := filepath.Join(home, "_global")
	if err := os.Mkdir(global, 0o700); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		settings string
		probes   int
		code     int
	}{
		{`{"disk.cushion.refuse_min_free_gb":9223372036854775807}`, 2, ExitRefused},
		{`{"disk.cushion.refuse_pct":101}`, 0, 0}, // malformed law fails open
		{`{"disk.cushion.refuse_pct":100}`, 2, 0}, // 100 disables this level
	} {
		if err := os.WriteFile(filepath.Join(global, "settings.json"), []byte(c.settings), 0o600); err != nil {
			t.Fatal(err)
		}
		calls = nil
		if code := CheckSubmitDisk(""); code != c.code || len(calls) != c.probes {
			t.Fatalf("%s: exit=%d probes=%v", c.settings, code, calls)
		}
	}
}

func TestArtifactCushionPreflightStreamAndUnpack(t *testing.T) {
	t.Run("door tuning and local errors", testArtifactDoorOverridesAndLocalSinkErrors)
	orig := artifactDiskFree
	t.Cleanup(func() { artifactDiskFree = orig })
	const body = "synthetic result\n"
	wire := delivery(t, map[string]string{"report": digestOf(body)}, map[string]string{"report": body})
	var calls atomic.Int32
	b := fakeFabd(t, func(_ map[string]any) (map[string]any, []byte) {
		calls.Add(1)
		return map[string]any{"ok": true}, wire
	})
	t.Setenv("FAB_ARTIFACT_TRIES", "2")
	t.Setenv("FAB_ARTIFACT_RETRY_S", "0")
	for _, c := range []struct {
		name     string
		readings []int64
		calls    int32
		want     bool
	}{
		{"no room before writing", []int64{2 * cushionGiB}, 0, false},
		{"stream one byte past room", []int64{2*cushionGiB + int64(len(wire)) - 1}, 1, false},
		{"unpack needs more room", []int64{2*cushionGiB + int64(len(wire)), 2*cushionGiB + 1}, 1, false},
		{"exact download bound delivers", []int64{2*cushionGiB + int64(len(wire)), 2*cushionGiB + int64(len(wire))}, 1, true},
	} {
		t.Run(c.name, func(t *testing.T) {
			root := t.TempDir()
			base := filepath.Join(root, "new", ArtifactBase)
			t.Setenv("FAB_ARTIFACT_DIR", base)
			reads := 0
			artifactDiskFree = func(path string) (int64, error) {
				if reads >= len(c.readings) || (reads == 0 && path != root) ||
					(reads == 1 && !strings.HasPrefix(filepath.Base(path), ".incoming-")) {
					t.Fatalf("unexpected disk probe %q at %d", path, reads)
				}
				reads++
				return c.readings[reads-1], nil
			}
			calls.Store(0)
			if got := FetchArtifacts(b, "p", "job_synthetic", nil); got != c.want || calls.Load() != c.calls || reads != len(c.readings) {
				t.Fatalf("delivered=%v calls=%d disk probes=%d", got, calls.Load(), reads)
			}
			switch {
			case c.want:
				got, err := os.ReadFile(filepath.Join(base, "job_synthetic", "report"))
				if err != nil || string(got) != body {
					t.Fatalf("published content=%q err=%v", got, err)
				}
			case c.calls == 0:
				if _, err := os.Stat(filepath.Dir(base)); !os.IsNotExist(err) {
					t.Fatalf("initial refusal left a directory: %v", err)
				}
			default:
				if entries, err := os.ReadDir(base); err != nil || len(entries) != 0 {
					t.Fatalf("aborted delivery left files: %v (%v)", entries, err)
				}
			}
		})
	}
}

func testArtifactDoorOverridesAndLocalSinkErrors(t *testing.T) {
	orig := artifactDiskFree
	t.Cleanup(func() { artifactDiskFree = orig })
	artifactDiskFree = func(string) (int64, error) { return 100, nil }
	gw := &Door{Tuned: tunedFromConf(map[string]any{
		"artifact_cushion_bytes": json.Number("10"), "artifact_max_bytes": json.Number("7"),
	})}
	base := t.TempDir()
	if got, note, err := artifactRoom(&Binding{Gateway: gw}, base); err != nil || got != 7 || !strings.Contains(note, "client.artifact_max_bytes") {
		t.Fatalf("door max: room=%d %q %v", got, note, err)
	}
	gw.Tuned["artifact_max_bytes"] = 0
	if got, _, err := artifactRoom(&Binding{Gateway: gw}, base); err != nil || got != 90 {
		t.Fatalf("door cushion: room=%d %v", got, err)
	}
	gw.Tuned["artifact_cushion_bytes"] = 100
	if _, _, err := artifactRoom(&Binding{Gateway: gw}, base); err == nil || strings.Contains(err.Error(), "lower the setting") || !strings.Contains(err.Error(), "FAB_ARTIFACT_DIR") {
		t.Fatalf("no room must name an actionable destination: %v", err)
	}
	var calls atomic.Int32
	b := fakeFabd(t, func(_ map[string]any) (map[string]any, []byte) {
		calls.Add(1)
		return map[string]any{"ok": true}, nil
	})
	_, err := CallSink(b, proto.Request{Op: "job.artifacts"}, base, 7, time.Second) // opening a directory fails even as root
	var pathErr *os.PathError
	if !errors.As(err, &pathErr) || pathErr.Path != base || calls.Load() != 1 {
		t.Fatalf("local open: err=%T %v calls=%d", err, err, calls.Load())
	}
}

func TestArtifactSinkFullFromExchange(t *testing.T) {
	input := strings.NewReader("123456789")
	sink := sinkTo{path: filepath.Join(t.TempDir(), "artifact"), limit: 3}
	if full, err := sink.drain(input); !full || err != nil {
		t.Fatalf("overrun: full=%t err=%v", full, err)
	}
	if left, err := io.ReadAll(input); err != nil || string(left) != "56789" {
		t.Fatalf("unconsumed bytes=%q err=%v", left, err)
	}
	if _, err := os.Stat(sink.path); !os.IsNotExist(err) {
		t.Fatalf("partial sink still present: %v", err)
	}
	var calls atomic.Int32
	b := fakeFabd(t, func(_ map[string]any) (map[string]any, []byte) {
		calls.Add(1)
		return map[string]any{"ok": true}, []byte("1234")
	})
	_, err := CallSink(b, proto.Request{Op: "job.artifacts"}, sink.path, sink.limit, time.Second)
	var full *SinkFull
	if !errors.As(err, &full) || full.Op != "job.artifacts" || full.Limit != sink.limit || calls.Load() != 1 {
		t.Fatalf("exchange: %T %v after %d calls", err, err, calls.Load())
	}
}

func TestArtifactCushionDefaultAndSizeBounds(t *testing.T) {
	if got := doorSetting(nil, "artifact_cushion_bytes"); got != 2*cushionGiB {
		t.Fatalf("shipped cushion = %d, want 2 GiB", got)
	}
	// Adding a probe byte to MaxInt64 would turn the download bound negative.
	path := filepath.Join(t.TempDir(), "artifact")
	if full, err := (sinkTo{path: path, limit: math.MaxInt64}).drain(strings.NewReader("abc")); full || err != nil {
		t.Fatalf("large limit: full=%t err=%v", full, err)
	}
	if data, err := os.ReadFile(path); err != nil || string(data) != "abc" {
		t.Fatalf("large limit copied %q: %v", data, err)
	}
	// A single byte followed by a MaxInt64 header overflows the payload sum.
	// The second body is intentionally absent: reject the header before reading it.
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	tw := tar.NewWriter(f)
	if err := tw.WriteHeader(&tar.Header{Name: "one", Size: 1}); err != nil {
		t.Fatal(err)
	}
	if _, err := tw.Write([]byte("x")); err != nil {
		t.Fatal(err)
	}
	if err := tw.WriteHeader(&tar.Header{Name: "huge", Size: math.MaxInt64, Format: tar.FormatGNU}); err != nil {
		t.Fatal(err)
	}
	if got, err := tarPayload(path); err == nil || !strings.Contains(err.Error(), "invalid size at \"huge\"") {
		t.Fatalf("overflowing tar: bytes=%d err=%v", got, err)
	}
}

// A small download never lies on the delivery's drive; a longer one moves there, and both arrive byte for byte.
func TestArtifactDownloadStaysInMemoryOrMovesToDisk(t *testing.T) {
	body := strings.Repeat("synthetic result\n", 4096)
	wire := delivery(t, map[string]string{"report": digestOf(body)}, map[string]string{"report": body})
	b := fakeFabd(t, func(_ map[string]any) (map[string]any, []byte) { return map[string]any{"ok": true}, wire })
	free, keep, room, root := artifactDiskFree, artifactKeep, artifactKeepRoom, memoryRoot
	t.Cleanup(func() { artifactDiskFree, artifactKeep, artifactKeepRoom, memoryRoot = free, keep, room, root })
	artifactKeepRoom = 0 // the test's folder lies on a job's /tmp, which can be smaller than the room a real download asks
	for _, most := range []int64{int64(len(wire)) + 1, int64(len(wire)), 7} {
		base := filepath.Join(t.TempDir(), ArtifactBase)
		t.Setenv("FAB_ARTIFACT_DIR", base)
		memoryRoot, artifactKeep = t.TempDir(), most
		reads, onDisk := 0, false
		artifactDiskFree = func(path string) (int64, error) {
			if reads++; reads == 2 { // downloaded, not yet unpacked
				_, err := os.Stat(filepath.Join(path, "artifacts.tar"))
				onDisk = err == nil
			}
			return 1 << 40, nil
		}
		if !FetchArtifacts(b, "p", "job_synthetic", nil) {
			t.Fatalf("keep=%d: not delivered", most)
		}
		if want := most <= int64(len(wire)); onDisk != want {
			t.Fatalf("keep=%d of %d bytes: on disk=%t, want %t", most, len(wire), onDisk, want)
		}
		if got, err := os.ReadFile(filepath.Join(base, "job_synthetic", "report")); err != nil || string(got) != body {
			t.Fatalf("keep=%d: delivered %d bytes, err=%v", most, len(got), err)
		}
		if left, err := os.ReadDir(memoryRoot); err != nil || len(left) != 0 {
			t.Fatalf("keep=%d: memory holds %v (%v)", most, left, err)
		}
	}
}

// The first delivery into a checkout: its partial download must already be out of git's sight, or a concurrent observed
// run reads the checkout as dirty.
func TestArtifactFolderIsExcludedBeforeTheDownload(t *testing.T) {
	repo := t.TempDir()
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
		return string(out)
	}
	git("init", "-q")
	const body = "synthetic result\n"
	wire := delivery(t, map[string]string{"report": digestOf(body)}, map[string]string{"report": body})
	b := fakeFabd(t, func(_ map[string]any) (map[string]any, []byte) { return map[string]any{"ok": true}, wire })
	t.Setenv("FAB_ARTIFACT_DIR", filepath.Join(repo, ArtifactBase))
	orig := artifactDiskFree
	t.Cleanup(func() { artifactDiskFree = orig })
	reads, seen := 0, ""
	artifactDiskFree = func(string) (int64, error) {
		if reads++; reads == 2 { // the tar is on disk and not yet unpacked
			seen = git("status", "--porcelain", "--untracked-files=all")
		}
		return 1 << 40, nil
	}
	if !FetchArtifacts(b, "p", "job_synthetic", nil) || reads != 2 {
		t.Fatalf("not delivered after %d disk probes", reads)
	}
	if seen != "" {
		t.Fatalf("the partial download is untracked work:\n%s", seen)
	}
}
