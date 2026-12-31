package fabd

import (
	"archive/tar"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"maps"
	"math"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

const (
	// ExitArtifact is the exit of a job that succeeded while a file it was asked to return did not arrive.
	ExitArtifact = 97
	artifactWait = time.Hour
	cancelArtifactWait = 10 * time.Second
)

// FetchArtifacts puts a finished job's artifacts in .fab-artifacts/<job> (FAB_ARTIFACT_DIR moves the base). A stream that
// arrives cut, unreadable or with a file whose digest differs is fetched again, up to FAB_ARTIFACT_TRIES times in all
// (default 3), FAB_ARTIFACT_RETRY_S seconds before the first retry (default 2) and doubling; a refusal is not retried.
// -> false when anything asked for did not arrive.
func FetchArtifacts(b *Binding, project, jobID string, say func(string)) bool {
	return fetchDelivery(b, project, jobID, nil, say)
}

// FetchArtifact is `--file PATH [--to FILE]`: one entry of the job's artifacts, into to, or ("") beside the whole
// delivery's folder, never in it, so a later whole fetch still finds its name free.
func FetchArtifact(b *Binding, project, jobID, path, to string, say func(string)) bool {
	return fetchDelivery(b, project, jobID, &oneArtifact{path, to}, say)
}

type oneArtifact struct{ path, to string }

func fetchDelivery(b *Binding, project, jobID string, one *oneArtifact, say func(string)) bool {
	base := filepath.Clean(firstNonEmpty(os.Getenv("FAB_ARTIFACT_DIR"), ArtifactBase))
	if one != nil && one.to != "" {
		// The download lies beside FILE: the room is read on its disk, and the rename stays on it.
		base = filepath.Dir(one.to)
	}
	tries := max(int(envNumber("FAB_ARTIFACT_TRIES", 3, true)), 1)
	pause := envNumber("FAB_ARTIFACT_RETRY_S", 2, false)
	for attempt := 1; attempt <= tries; attempt++ {
		if done, ok := fetchArtifactsOnce(b, project, jobID, base, one, say, attempt < tries); ok {
			return done
		}
		errLine("artifact delivery of %s arrived cut or damaged (try %d of %d); fetching it again", jobID, attempt, tries)
		time.Sleep(artifactRetryDelay(pause, attempt))
	}
	return false
}

func artifactRetryDelay(pause float64, attempt int) time.Duration {
	if pause <= 0 || math.IsNaN(pause) || math.IsInf(pause, 0) {
		return 0
	}
	secs := min(pause*float64(int64(1)<<max(0, min(attempt-1, 30))), float64(24*time.Hour/time.Second))
	return time.Duration(secs * float64(time.Second))
}

// envNumber is client.py's _env_number: the variable as a whole (whole) or real number, never below zero; one that does
// not read is the default.
func envNumber(name string, def float64, whole bool) float64 {
	raw := strings.TrimSpace(os.Getenv(name))
	if raw == "" {
		return def
	}
	var value float64
	var err error
	if whole {
		var n int64
		n, err = strconv.ParseInt(raw, 10, 64)
		value = float64(n)
	} else {
		value, err = strconv.ParseFloat(raw, 64)
	}
	if err != nil || math.IsNaN(value) || math.IsInf(value, 0) {
		return def
	}
	return max(value, 0)
}

// Probe the filesystem before creating the artifact directory. For a new path,
// the nearest existing parent is where mkdir and the download would write.
func artifactProbePath(base string) (string, error) {
	where, err := filepath.Abs(base)
	if err != nil {
		return "", err
	}
	for {
		st, err := os.Stat(where)
		if err == nil {
			if !st.IsDir() {
				return "", fmt.Errorf("%s is not a directory", where)
			}
			return where, nil
		}
		parent := filepath.Dir(where)
		if !errors.Is(err, os.ErrNotExist) || parent == where {
			return "", err
		}
		// A dangling symlink isn't a directory MkdirAll can create on its parent volume.
		if _, linkErr := os.Lstat(where); !errors.Is(linkErr, os.ErrNotExist) {
			return "", err
		}
		where = parent
	}
}

// A download is read once and thrown away: one of at most artifactKeep stays in memory, where that has artifactKeepRoom
// free, so that only the unpacked files reach a drive.
var artifactKeep, artifactKeepRoom int64 = 512 << 20, 4 << 30

var artifactDiskFree = func(path string) (int64, error) {
	_, free, err := diskBytes(path)
	return free, err
}

func artifactRoom(b *Binding, base string) (int64, string, error) {
	cushion, limit := doorSetting(b.Gateway, "artifact_cushion_bytes"), doorSetting(b.Gateway, "artifact_max_bytes")
	where, err := artifactProbePath(base)
	if err != nil {
		return 0, "", fmt.Errorf("the free space of %s does not read (%v)", base, err)
	}
	free, err := artifactDiskFree(where)
	if err != nil {
		return 0, "", fmt.Errorf("the free space of %s does not read (%v)", where, err)
	}
	if free <= cushion {
		return 0, "", fmt.Errorf("%s has %s free and client.artifact_cushion_bytes keeps %s free, so no byte of it fits; free space there or set FAB_ARTIFACT_DIR to a disk with room",
			where, SizeWords(free), SizeWords(cushion))
	}
	room := free - cushion
	if limit > 0 && limit < room {
		return limit, "the client.artifact_max_bytes cap of " + SizeWords(limit), nil
	}
	return room, fmt.Sprintf("the available space on %s (%s free, of which client.artifact_cushion_bytes keeps %s)", where, SizeWords(free), SizeWords(cushion)), nil
}

// tarPayload counts the logical regular file bytes before extraction makes a second copy.
func tarPayload(path string) (int64, error) {
	stream, err := os.Open(path)
	if err != nil {
		return 0, err
	}
	defer stream.Close()
	reader := tar.NewReader(stream)
	var total int64
	for {
		header, err := reader.Next()
		if errors.Is(err, io.EOF) {
			return total, nil
		}
		if err != nil {
			return 0, err
		}
		if header.Typeflag == tar.TypeReg {
			if header.Size < 0 || header.Size > math.MaxInt64-total {
				return 0, fmt.Errorf("artifact payload has invalid size at %q", header.Name)
			}
			total += header.Size
		}
	}
}

// fetchArtifactsOnce is one fetch: (delivered, true), or (_, false) when the stream was cut or damaged and quiet asks the
// caller to try again; its errors are then the caller's one line, not each file's.
func fetchArtifactsOnce(b *Binding, project, jobID, base string, one *oneArtifact, say func(string), quiet bool) (bool, bool) {
	fail := func(err error) (bool, bool) {
		errLine("artifact delivery FAILED for %s: %v", jobID, err)
		return false, true
	}
	retry := func(err error) (bool, bool) {
		if quiet {
			return false, false
		}
		return fail(err)
	}
	if jobID == "" || jobID == "." || jobID == ".." || strings.ContainsAny(jobID, "/\\\x00") {
		return fail(fmt.Errorf("invalid job id %q", jobID))
	}
	most, bound, err := artifactRoom(b, base)
	if err != nil {
		errLine("artifact delivery REFUSED for %s: %v", jobID, err)
		return false, true
	}
	if err := os.MkdirAll(base, 0o755); err != nil {
		return fail(err)
	}
	if one == nil || one.to == "" {
		ExcludeArtifacts(base) // before the first byte: a partial download is never a checkout's untracked work
	}
	scratch, err := os.MkdirTemp(base, ".incoming-")
	if err != nil {
		return fail(err)
	}
	defer os.RemoveAll(scratch)
	tarPath := filepath.Join(scratch, "artifacts.tar")
	request := proto.Request{Op: "job.artifacts", Fields: map[string]any{"project": project, "job": jobID}}
	if one != nil {
		request.Fields["file"] = one.path
	}
	sink := sinkTo{path: tarPath, limit: most}
	if held := memoryScratch(artifactKeepRoom); held != "" {
		defer os.RemoveAll(held)
		sink.first, sink.keep = filepath.Join(held, "artifacts.tar"), artifactKeep
	}
	reply, err := callSinkKept(b, request, sink, artifactWait)
	if err != nil {
		var full *SinkFull
		var cut *Unreachable
		switch {
		case errors.As(err, &full):
			errLine("artifact delivery STOPPED for %s at %s: %s; the partial download was deleted. Free space or set FAB_ARTIFACT_DIR to a disk with room", jobID, SizeWords(most), bound)
			return false, true
		case errors.As(err, &cut):
			return retry(err)
		case isNoArtifacts(err) && jobStoppedByHand(b, project, jobID):
			time.Sleep(cancelArtifactWait)
			errLine("artifact delivery of %s was asked before its run had ended; asking once more after %s", jobID, cancelArtifactWait)
			again, againErr := callSinkKept(b, request, sink, artifactWait)
			switch {
			case againErr == nil:
				reply = again
			case errors.As(againErr, &full):
				errLine("artifact delivery STOPPED for %s at %s: %s; the partial download was deleted. Free space or set FAB_ARTIFACT_DIR to a disk with room", jobID, SizeWords(most), bound)
				return false, true
			default:
				errLine("artifact delivery FAILED for %s: %v; its files, when the node packed them, come back with `fab job artifacts %s`", jobID, againErr, jobID)
				return false, true
			}
		default:
			return fail(err)
		}
	}
	unpackError := func(err error) (bool, bool) {
		var local *os.PathError
		if errors.As(err, &local) && !errors.Is(err, os.ErrExist) && !errors.Is(err, syscall.ENOTDIR) {
			return fail(err)
		}
		return retry(err)
	}
	if one != nil && reply["file"] != one.path {
		return fail(errors.New("this fabd does not serve --file: it answered with the whole delivery, which was deleted"))
	}
	if sink.first != "" {
		if _, err := os.Lstat(tarPath); errors.Is(err, os.ErrNotExist) {
			tarPath = sink.first
		} else if err != nil {
			return fail(err)
		}
	}
	need, err := tarPayload(tarPath)
	if err != nil {
		return unpackError(err)
	}
	left, bound, err := artifactRoom(b, scratch)
	if err != nil {
		errLine("artifact delivery REFUSED for %s: %v; the download was deleted", jobID, err)
		return false, true
	}
	if need > left {
		errLine("artifact delivery REFUSED for %s: its files hold %s and unpacking them would pass %s; the download was deleted", jobID, SizeWords(need), bound)
		return false, true
	}
	if err := extractData(tarPath, scratch); err != nil {
		return unpackError(err)
	}
	raw, err := os.ReadFile(filepath.Join(scratch, ".fabd-artifacts.json"))
	if errors.Is(err, os.ErrNotExist) {
		return retry(err)
	}
	if err != nil {
		return fail(err)
	}
	var manifest struct {
		Files         map[string]string `json:"files"`
		Failed        map[string]string `json:"failed"`
		BuildHostLibc json.RawMessage   `json:"build_host_libc"`
	}
	if err := json.Unmarshal(raw, &manifest); err != nil {
		return retry(err)
	}
	tree := filepath.Join(scratch, "tree")
	if one != nil {
		want, ok := manifest.Files[one.path]
		if !ok {
			return retry(fmt.Errorf("the delivery's manifest does not name %q", one.path))
		}
		// The other files were not asked for, and what another selector failed to collect is not about this one.
		manifest.Files, manifest.Failed = map[string]string{one.path: want}, nil
	}
	bad := map[string]string{}
	maps.Copy(bad, manifest.Failed)
	damaged := false
	for name, want := range manifest.Files {
		if why := verifyArtifact(tree, name, want); why != "" {
			bad[name], damaged = why, true
		}
	}
	if damaged && quiet {
		return false, false
	}
	for name, why := range bad {
		errLine("artifact %s: %s", name, why)
	}
	if one != nil {
		if len(bad) != 0 {
			return false, true
		}
		destination := one.to
		if destination == "" {
			destination = filepath.Join(base, jobID+".files", one.path)
		}
		err := os.MkdirAll(filepath.Dir(destination), 0o755)
		if err == nil {
			// A rename: a second asker of the same file finds a whole one, its own or the first's.
			err = os.Rename(filepath.Join(tree, one.path), destination)
		}
		if err != nil {
			return fail(err)
		}
		if say != nil {
			say(artifactLibcLine(manifest.BuildHostLibc))
			say("artifact " + one.path + " in " + destination)
		}
		return true, true
	}
	destination := filepath.Join(base, jobID)
	// A damaged copy never takes the name, or the retry that would have arrived whole would find it there.
	if st, err := os.Lstat(tree); err == nil && st.IsDir() && !damaged {
		if !publishArtifacts(tree, destination) {
			errLine("artifact delivery FAILED for %s: %s holds something else; it was left as it was. Move it, or set FAB_ARTIFACT_DIR", jobID, destination)
			return false, true
		}
		if say != nil {
			say(artifactLibcLine(manifest.BuildHostLibc))
			say("artifacts in " + destination)
		}
	}
	if len(bad) == 0 && reply["confirm"] == true {
		confirmArtifacts(b, project, jobID, raw)
	}
	return len(bad) == 0, true
}

// confirmArtifacts tells fabd that this delivery stands unpacked with every file checked, naming the manifest it came with: the
// node may then remove its copy early (node.gc_out_fetched_h). One call and no retry, and its failure is no failure of the
// fetch: output nobody confirmed only stays its days.
func confirmArtifacts(b *Binding, project, jobID string, manifest []byte) {
	sum := sha256.Sum256(manifest)
	_, _ = Call(b, proto.Request{Op: "job.artifacts_received", Fields: map[string]any{"project": project, "job": jobID, "manifest": hex.EncodeToString(sum[:])}}, "", 20*time.Second)
}

func relEscapes(clean string) bool {
	return filepath.IsAbs(clean) || clean == ".." || strings.HasPrefix(clean, "../")
}

func verifyArtifact(tree, name, want string) string {
	clean := filepath.Clean(name)
	if clean == "." || relEscapes(clean) {
		return "manifest path escapes tree"
	}
	if err := ensureNoSymlinkPath(tree, clean, true); err != nil {
		return err.Error()
	}
	sum, err := fileDigest(filepath.Join(tree, clean))
	if err != nil {
		return err.Error()
	}
	if sum != want {
		return "digest differs from the node's"
	}
	return ""
}

// ensureNoSymlinkPath checks that no ancestor component of rel under root (and, when checkLeaf is true, rel itself)
// is a symlink, so tar extraction and manifest verification can never follow an earlier symlink out of root.
func ensureNoSymlinkPath(root, rel string, checkLeaf bool) error {
	parts := strings.Split(filepath.ToSlash(filepath.Clean(rel)), "/")
	if !checkLeaf && len(parts) > 0 {
		parts = parts[:len(parts)-1]
	}
	cur := root
	for _, p := range parts {
		if p == "" || p == "." {
			continue
		}
		cur = filepath.Join(cur, p)
		st, err := os.Lstat(cur)
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		if err != nil {
			return err
		}
		if st.Mode()&os.ModeSymlink != 0 {
			return fmt.Errorf("the delivery traverses symlink %q", rel)
		}
	}
	return nil
}

// extractData unpacks the delivery the way Python's "data" filter does: nothing outside the directory, no device, no
// link that leaves it, and no write bit for anyone else.
func extractData(tarPath, into string) error {
	stream, err := os.Open(tarPath)
	if err != nil {
		return err
	}
	defer stream.Close()
	reader := tar.NewReader(stream)
	var links []struct{ name, target string }
	for {
		header, err := reader.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return err
		}
		name := filepath.Clean(header.Name)
		if relEscapes(name) {
			return fmt.Errorf("the delivery names %q, outside itself", header.Name)
		}
		if err := ensureNoSymlinkPath(into, name, header.Typeflag == tar.TypeDir); err != nil {
			return err
		}
		target := filepath.Join(into, name)
		switch header.Typeflag {
		case tar.TypeDir:
			err = os.MkdirAll(target, 0o755)
		case tar.TypeReg:
			if err = os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
				return err
			}
			mode := fs.FileMode(header.Mode).Perm()&^0o022 | 0o600
			var out *os.File
			if out, err = os.OpenFile(target, os.O_CREATE|os.O_EXCL|os.O_WRONLY, mode); err != nil {
				return err
			}
			_, err = io.Copy(out, reader)
			if cerr := out.Close(); err == nil {
				err = cerr
			}
		case tar.TypeSymlink:
			slashName := filepath.ToSlash(name)
			if slashName == "tree" || filepath.IsAbs(header.Linkname) ||
				relEscapes(filepath.Clean(filepath.Join(filepath.Dir(name), header.Linkname))) {
				return fmt.Errorf("the delivery links %q outside itself", header.Name)
			}
			if rel, ok := strings.CutPrefix(slashName, "tree/"); ok &&
				relEscapes(filepath.Clean(filepath.Join(filepath.Dir(rel), header.Linkname))) {
				return fmt.Errorf("the delivery links %q outside tree", header.Name)
			}
			if err = os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
				return err
			}
			if err = os.Symlink(header.Linkname, target); err == nil {
				links = append(links, struct{ name, target string }{name, header.Linkname})
			}
		default:
			return fmt.Errorf("the delivery holds %q, which is not a plain file or directory", header.Name)
		}
		if err != nil {
			return err
		}
	}
	// Verify symlink chains never escape into (e.g., a -> b/c, b/c -> ../..) and tree/ links never escape tree/.
	if len(links) > 0 {
		entries := make([]inputEntry, 0, len(links))
		var treeEntries []inputEntry
		for _, l := range links {
			slashName := filepath.ToSlash(l.name)
			entries = append(entries, inputEntry{name: slashName, kind: "link", target: l.target})
			if rel, ok := strings.CutPrefix(slashName, "tree/"); ok {
				treeEntries = append(treeEntries, inputEntry{name: rel, kind: "link", target: l.target})
			}
		}
		for _, check := range []struct {
			scope string
			list  []inputEntry
		}{{"itself", entries}, {"tree", treeEntries}} {
			if len(check.list) > 0 {
				if why := inputLinkRefusal(check.list); why != "" {
					return fmt.Errorf("the delivery links outside %s: %s", check.scope, why)
				}
			}
		}
	}
	return nil
}

// publishArtifacts gives a checked tree its final name, whole. A rename is atomic, and it refuses a directory with
// anything in it or a file, so the fetch that loses a race reads what the winner put there.
func publishArtifacts(tree, destination string) bool {
	if _, err := os.Lstat(destination); errors.Is(err, os.ErrNotExist) || isEmptyDir(destination) {
		err := os.Rename(tree, destination)
		if err == nil {
			return true
		}
		if !errors.Is(err, syscall.ENOTEMPTY) && !errors.Is(err, syscall.EEXIST) && !errors.Is(err, syscall.ENOTDIR) && !errors.Is(err, syscall.EISDIR) {
			errLine("artifact delivery: %v", err)
			return false
		}
	}
	have, herr := treeShape(destination)
	want, werr := treeShape(tree)
	return herr == nil && werr == nil && have != nil && want != nil && maps.Equal(have, want)
}

func isEmptyDir(path string) bool {
	entries, err := os.ReadDir(path)
	return err == nil && len(entries) == 0
}

// treeShape is every entry under a real directory, by type, link target and content. nil when path is anything else.
func treeShape(path string) (map[string]string, error) {
	st, err := os.Lstat(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	if !st.IsDir() {
		return nil, nil
	}
	shape := map[string]string{}
	err = filepath.WalkDir(path, func(p string, entry fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if p == path {
			return nil
		}
		rel, _ := filepath.Rel(path, p)
		switch {
		case entry.Type()&fs.ModeSymlink != 0:
			target, err := os.Readlink(p)
			if err != nil {
				return err
			}
			shape[rel] = "link " + target
		case entry.IsDir():
			shape[rel] = "dir"
		default:
			sum, err := fileDigest(p)
			if err != nil {
				return err
			}
			shape[rel] = "file " + sum
		}
		return nil
	})
	return shape, err
}

func fileDigest(path string) (string, error) {
	stream, err := os.Open(path)
	if err != nil {
		return "", err
	}
	defer stream.Close()
	digest := sha256.New()
	if _, err := io.Copy(digest, stream); err != nil {
		return "", err
	}
	return hex.EncodeToString(digest.Sum(nil)), nil
}

var artifactLibcIdentity = regexp.MustCompile(`^glibc [0-9]+(?:\.[0-9]+)+$`)

// artifactLibcLine reports optional host provenance, not a property of the binary. Old, malformed and future metadata
// stays unknown and never changes whether the delivery is accepted.
func artifactLibcLine(raw json.RawMessage) string {
	var value struct {
		Status   string `json:"status"`
		Identity string `json:"identity"`
	}
	label := "unknown"
	if json.Unmarshal(raw, &value) == nil {
		if value.Status == "unsupported" {
			label = "unsupported"
		} else if value.Status == "known" && len(value.Identity) <= 80 && artifactLibcIdentity.MatchString(value.Identity) {
			label = value.Identity
		}
	}
	return "artifact build-host libc: " + label + " (provenance only; not a binary ABI requirement or compatibility check)"
}

// isNoArtifacts reads fabd's "this job holds no files" refusal (ErrorCode::NoArtifacts, "NO_ARTIFACTS").
func isNoArtifacts(err error) bool {
	var ref *Refused
	return errors.As(err, &ref) && ref.Code == "NO_ARTIFACTS"
}

// jobStoppedByHand reads a job whose last stop was a cancel of its own (fab kill / job.cancel): the reason fabd writes
// names who stopped it, so a fetch that was asked in the same moment knows to ask once more before printing the failure.
func jobStoppedByHand(b *Binding, project, jobID string) bool {
	reply, err := Call(b, proto.Request{Op: "job.get", Fields: map[string]any{"project": project, "job": jobID}}, "", 20*time.Second)
	if err != nil {
		return false
	}
	doc, _ := reply["job"].(map[string]any)
	if doc == nil {
		return false
	}
	// A hand-cancelled running job is still CANCEL_REQUESTED while its attempt thread is being killed (engine's
	// cancel_job_judged), so both words mean "stopped by hand" here.
	switch Str(doc["state"]) {
	case "CANCELLED", "CANCEL_REQUESTED":
		return true
	}
	return false
}
