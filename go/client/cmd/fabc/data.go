// Data for a job and result files back: `--input`, `--artifact`, `fab job artifacts`.
// The same checks client.py makes: a deterministic tar, so a retry uploads nothing;
// each result file against the digest the node recorded; a damaged copy never takes the name.
package main

import (
	"archive/tar"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const (
	exitArtifact = 97
	dataTimeout  = time.Hour
)

// stageInput writes a deterministic tar of the DATA at path: a directory's contents, or one file under its own name.
func stageInput(path, parent string) (string, string, error) {
	path, err := filepath.Abs(path)
	if err != nil {
		return "", "", err
	}
	info, err := os.Stat(path)
	if err != nil {
		return "", "", fmt.Errorf("fab: --input %s is not a file or directory", path)
	}
	type row struct{ source, name string }
	var rows []row
	if st, err := os.Lstat(path); err == nil && st.Mode()&os.ModeSymlink != 0 && !info.IsDir() {
		return "", "", fmt.Errorf("fab: --input %s is not a file or directory", path)
	}
	switch {
	case info.IsDir():
		if _, err := os.Lstat(filepath.Join(path, ".git")); err == nil {
			return "", "", fmt.Errorf("fab: --input %s is inside Git: stage generated DATA outside every repository", path)
		}
		err := filepath.WalkDir(path, func(p string, _ fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}
			if p != path {
				rel, _ := filepath.Rel(path, p)
				rows = append(rows, row{p, rel})
			}
			return nil
		})
		if err != nil {
			return "", "", err
		}
		sort.Slice(rows, func(i, j int) bool { return rows[i].source < rows[j].source })
	case info.Mode().IsRegular():
		rows = []row{{path, filepath.Base(path)}}
	default:
		return "", "", fmt.Errorf("fab: --input %s is not a file or directory", path)
	}
	entries := make([]inputEntry, 0, len(rows))
	for _, one := range rows {
		st, err := os.Lstat(one.source)
		if err != nil {
			return "", "", err
		}
		switch {
		case st.Mode()&os.ModeSymlink != 0:
			target, err := os.Readlink(one.source)
			if err != nil {
				return "", "", err
			}
			entries = append(entries, inputEntry{one.name, "link", target})
		case st.IsDir():
			entries = append(entries, inputEntry{one.name, "dir", ""})
		case st.Mode().IsRegular():
			entries = append(entries, inputEntry{one.name, "file", ""})
		default:
			return "", "", fmt.Errorf("fab: --input holds %s, which is not a plain file, directory or link", one.source)
		}
	}
	if why := inputLinkRefusal(entries); why != "" {
		return "", "", fmt.Errorf("fab: --input refuses %s: a link may only name a path inside the DATA; copy what it names in"+
			" (cp -rL), leave it out, or pass --input-follow-outside to send the file it names", why)
	}
	tarPath := filepath.Join(parent, "input.tar")
	out, err := os.Create(tarPath)
	if err != nil {
		return "", "", err
	}
	defer out.Close()
	digest := sha256.New()
	writer := tar.NewWriter(io.MultiWriter(out, digest))
	for _, one := range rows {
		st, err := os.Lstat(one.source)
		if err != nil {
			return "", "", err
		}
		header := &tar.Header{Name: one.name, Mode: int64(st.Mode().Perm()), Format: tar.FormatPAX, ModTime: time.Unix(0, 0)}
		if st.Mode()&os.ModeSymlink != 0 {
			if header.Linkname, err = os.Readlink(one.source); err != nil {
				return "", "", err
			}
			header.Typeflag = tar.TypeSymlink
		} else if st.IsDir() {
			header.Typeflag, header.Name = tar.TypeDir, one.name+"/"
		} else if !st.Mode().IsRegular() {
			return "", "", fmt.Errorf("fab: --input holds %s, which is not a plain file, directory or link", one.source)
		} else {
			header.Typeflag, header.Size = tar.TypeReg, st.Size()
		}
		if err := writer.WriteHeader(header); err != nil {
			return "", "", err
		}
		if st.Mode().IsRegular() {
			source, err := os.Open(one.source)
			if err != nil {
				return "", "", err
			}
			_, err = io.Copy(writer, source)
			source.Close()
			if err != nil {
				return "", "", err
			}
		}
	}
	if err := writer.Close(); err != nil {
		return "", "", err
	}
	return tarPath, hex.EncodeToString(digest.Sum(nil)), nil
}

// inputEntry is one member of DATA for inputLinkRefusal: kind "dir", "file" or "link", target a link's text.
type inputEntry struct{ name, kind, target string }

// inputLinkHops is the kernel's own bound on links followed in one path walk (MAXSYMLINKS).
const inputLinkHops = 40

// inputLinkRefusal is nodejob.input_link_refusal, which fabd and the node apply to the same bytes: why DATA's links do
// not stay inside it, or "". A link's target must be relative and, followed through the whole tree as the kernel follows
// it, stay at or under the root; no member sits under a link or a file, and no name comes twice.
func inputLinkRefusal(entries []inputEntry) string {
	tree := map[string]inputEntry{}
	for _, one := range entries {
		one.name = strings.TrimRight(one.name, "/")
		if _, twice := tree[one.name]; twice {
			return one.name + " comes twice in the DATA"
		}
		tree[one.name] = one
	}
	names := make([]string, 0, len(tree))
	for name := range tree {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		parts := strings.Split(name, "/")
		for depth := 1; depth < len(parts); depth++ {
			above := strings.Join(parts[:depth], "/")
			if one, ok := tree[above]; ok && one.kind != "dir" {
				return fmt.Sprintf("%s sits under %s, which is a %s, not a directory", name, above, one.kind)
			}
		}
	}
	var resolve func(at []string, target string, hops *int) ([]string, string)
	resolve = func(at []string, target string, hops *int) ([]string, string) {
		for _, word := range strings.Split(target, "/") {
			switch word {
			case "", ".":
				continue
			case "..":
				if len(at) == 0 {
					return nil, "points outside the DATA"
				}
				at = at[:len(at)-1]
				continue
			}
			at = append(at[:len(at):len(at)], word)
			if one, ok := tree[strings.Join(at, "/")]; ok && one.kind == "link" {
				if *hops++; *hops > inputLinkHops {
					return nil, fmt.Sprintf("follows more than %d links (a loop)", inputLinkHops)
				}
				var why string
				if at, why = resolve(at[:len(at)-1], one.target, hops); why != "" {
					return nil, why
				}
			}
		}
		return at, ""
	}
	for _, name := range names {
		one := tree[name]
		if one.kind != "link" {
			continue
		}
		if one.target == "" || strings.HasPrefix(one.target, "/") || strings.ContainsRune(one.target, 0) {
			return fmt.Sprintf("%s -> %s is not a relative link inside the DATA", name, one.target)
		}
		parts := strings.Split(name, "/")
		hops := 0
		if _, why := resolve(parts[:len(parts)-1], one.target, &hops); why != "" {
			return fmt.Sprintf("%s -> %s %s", name, one.target, why)
		}
	}
	return ""
}

// shipInput makes fabd hold this DATA and names its digest: client.py's ship_input. It sends the tar in chunks of the
// size fabd names (input.chunk_bytes); fabd keeps every whole chunk under the digest, so after a dropped connection,
// here or in a later run of the same DATA, input.check names the byte to go on from and no finished chunk goes again.
// Only a call with no answer is retried, RetryDelays apart, each after a fresh check.
func shipInput(b *fabd.Binding, project, repo, path string, say func(string)) (string, error) {
	scratch, err := os.MkdirTemp("", "fabc-input-")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(scratch)
	tarPath, digest, err := stageInput(path, scratch)
	if err != nil {
		return "", err
	}
	st, err := os.Stat(tarPath)
	if err != nil {
		return "", err
	}
	size := st.Size()
	scope := func(extra map[string]any) map[string]any {
		fields := map[string]any{"project": project, "repo": repo, "sha256": digest, "size": size}
		for k, v := range extra {
			fields[k] = v
		}
		return fields
	}
	check, err := fabd.CallRetrying(b, proto.Request{Op: "input.check", Fields: scope(nil)}, "")
	if err != nil {
		return "", err
	}
	if fabd.Truthy(check["held"]) {
		say("input: " + digest[:12] + " held")
		return digest, nil
	}
	have, chunk := fabd.NumInt(check["have"]), fabd.NumInt(check["chunk_bytes"])
	if chunk <= 0 {
		chunk = size // an older fabd takes the whole tar as one chunk
	}
	resume := ""
	if have > 0 {
		resume = fmt.Sprintf(", resuming at byte %d", have)
	}
	say(fmt.Sprintf("input: uploading %d bytes, digest %s%s", size-have, digest[:12], resume))
	delays := fabd.RetryDelays()
	misses := 0
	for {
		length := min(chunk, size-have)
		reply, err := fabd.CallRange(b, proto.Request{Op: "input.put", Fields: scope(map[string]any{"offset": have, "length": length})}, tarPath, have, length, 0)
		if err != nil {
			var refused *fabd.Refused
			isRefused := errors.As(err, &refused)
			if isRefused && refused.Code != "OFFSET" && refused.Code != "BUSY" {
				return "", err
			}
			var un *fabd.Unreachable
			if !isRefused && !errors.As(err, &un) {
				return "", err
			}
			if misses == len(delays) {
				if isRefused {
					return "", err
				}
				return "", &fabd.Unreachable{Msg: fmt.Sprintf("%s; fabd keeps %d of %d bytes, and the same --input resumes there", err, have, size)}
			}
			time.Sleep(delays[misses])
			misses++
			check, err := fabd.CallRetrying(b, proto.Request{Op: "input.check", Fields: scope(nil)}, "")
			if err != nil {
				return "", err
			}
			if fabd.Truthy(check["held"]) {
				return digest, nil
			}
			have = fabd.NumInt(check["have"])
			continue
		}
		misses = 0
		if held, ok := reply["held"]; !ok || fabd.Truthy(held) {
			return digest, nil
		}
		have = fabd.NumInt(reply["have"])
	}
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

// publishArtifacts gives a checked tree its final name, whole. A rename is atomic, and it refuses a directory with
// anything in it or a file, so the fetch that loses a race reads what the winner put there.
func publishArtifacts(tree, destination string) bool {
	if _, err := os.Lstat(destination); errors.Is(err, os.ErrNotExist) || isEmptyDir(destination) {
		err := os.Rename(tree, destination)
		if err == nil {
			return true
		}
		if !errors.Is(err, syscall.ENOTEMPTY) && !errors.Is(err, syscall.EEXIST) && !errors.Is(err, syscall.ENOTDIR) && !errors.Is(err, syscall.EISDIR) {
			errf("artifact delivery: %v", err)
			return false
		}
	}
	have, herr := treeShape(destination)
	want, werr := treeShape(tree)
	if herr != nil || werr != nil || have == nil || want == nil || len(have) != len(want) {
		return false
	}
	for name, shape := range want {
		if have[name] != shape {
			return false
		}
	}
	return true
}

func isEmptyDir(path string) bool {
	entries, err := os.ReadDir(path)
	return err == nil && len(entries) == 0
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
	for {
		header, err := reader.Next()
		if errors.Is(err, io.EOF) {
			return nil
		}
		if err != nil {
			return err
		}
		name := filepath.Clean(header.Name)
		if filepath.IsAbs(name) || name == ".." || strings.HasPrefix(name, "../") {
			return fmt.Errorf("the delivery names %q, outside itself", header.Name)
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
			resolved := filepath.Clean(filepath.Join(filepath.Dir(name), header.Linkname))
			if filepath.IsAbs(header.Linkname) || resolved == ".." || strings.HasPrefix(resolved, "../") {
				return fmt.Errorf("the delivery links %q outside itself", header.Name)
			}
			if err = os.MkdirAll(filepath.Dir(target), 0o755); err != nil {
				return err
			}
			err = os.Symlink(header.Linkname, target)
		default:
			return fmt.Errorf("the delivery holds %q, which is not a plain file or directory", header.Name)
		}
		if err != nil {
			return err
		}
	}
}

var artifactLibcIdentity = regexp.MustCompile(`^glibc [0-9]+(?:\.[0-9]+)+$`)

// artifactLibcLine reports optional host provenance, not a property of the binary. Old, malformed and future
// metadata stays unknown and never changes whether the delivery is accepted.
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

// fetchArtifacts is client.py's fetch_artifacts: a finished job's artifacts into .fab-artifacts/<job> (FAB_ARTIFACT_DIR
// moves the base), each file checked against the digest the node recorded. A stream that arrives cut, unreadable or with a
// file whose digest differs is fetched again, up to FAB_ARTIFACT_TRIES times in all (default 3), FAB_ARTIFACT_RETRY_S
// seconds before the first retry (default 2) and doubling; a refusal is not retried. -> false when anything asked for did
// not arrive.
func fetchArtifacts(b *fabd.Binding, project, jobID string, say func(string)) bool {
	return fetchDelivery(b, project, jobID, nil, say)
}

// oneArtifact is `--file PATH [--to FILE]`: one entry of the job's artifacts, and where it goes ("": beside the whole
// delivery's folder, never in it, so a later whole fetch still finds its name free).
type oneArtifact struct{ path, to string }

func fetchDelivery(b *fabd.Binding, project, jobID string, one *oneArtifact, say func(string)) bool {
	base := os.Getenv("FAB_ARTIFACT_DIR")
	if base == "" {
		base = fabd.ArtifactBase
	}
	if one != nil && one.to != "" {
		// The download lies beside FILE: the room is read on its disk, and the rename stays on it.
		base = filepath.Dir(one.to)
	}
	if err := os.MkdirAll(base, 0o755); err != nil {
		errf("artifact delivery FAILED for %s: %v", jobID, err)
		return false
	}
	if one == nil || one.to == "" {
		fabd.ExcludeArtifacts(base)
	}
	tries := int(envNumber("FAB_ARTIFACT_TRIES", 3, true))
	if tries < 1 {
		tries = 1
	}
	pause := envNumber("FAB_ARTIFACT_RETRY_S", 2, false)
	for attempt := 1; attempt <= tries; attempt++ {
		if done, ok := fetchArtifactsOnce(b, project, jobID, base, one, say, attempt < tries); ok {
			return done
		}
		errf("artifact delivery of %s arrived cut or damaged (try %d of %d); fetching it again", jobID, attempt, tries)
		time.Sleep(time.Duration(pause * float64(int64(1)<<(attempt-1)) * float64(time.Second)))
	}
	return false
}

// envNumber is client.py's _env_number: the variable as a whole (whole) or real number, never below zero; one that does
// not read is the default.
func envNumber(name string, def float64, whole bool) float64 {
	raw := os.Getenv(name)
	if raw == "" {
		return def
	}
	var value float64
	var err error
	if whole {
		var n int64
		n, err = strconv.ParseInt(strings.TrimSpace(raw), 10, 64)
		value = float64(n)
	} else {
		value, err = strconv.ParseFloat(strings.TrimSpace(raw), 64)
	}
	if err != nil {
		return def
	}
	return max(value, 0)
}

// diskFree is client.py's disk_free: the bytes an unprivileged writer can still put on path's filesystem (statfs f_bavail,
// df's Avail). A var so a test can stand a fake filesystem in.
var diskFree = func(path string) (int64, error) {
	var st syscall.Statfs_t
	if err := syscall.Statfs(path, &st); err != nil {
		return 0, err
	}
	return int64(st.Bavail) * int64(st.Bsize), nil
}

func sizeWords(n int64) string { return fabd.SizeWords(n) }

// artifactRoom is client.py's artifact_room: the most bytes one fetch into base may write and the words naming
// that bound, or a refusal line when no byte fits. fabd sends no size ahead of the stream, so the bound is the
// disk's free space less client.artifact_cushion_bytes, read before the first byte, and client.artifact_max_bytes
// when that is lower (0: no cap); both are door settings (the door's own, else client-settings.json's).
func artifactRoom(b *fabd.Binding, base, jobID string) (int64, string, string) {
	cushion, limit := fabd.ArtifactCushionBytes(b), fabd.ArtifactMaxBytes(b)
	where, err := filepath.Abs(base)
	if err != nil {
		where = base
	}
	free, err := diskFree(base)
	if err != nil {
		return 0, "", fmt.Sprintf("artifact delivery REFUSED for %s: the free space of %s does not read (%v)", jobID, where, err)
	}
	room := free - cushion
	if room <= 0 {
		return 0, "", fmt.Sprintf("artifact delivery REFUSED for %s: %s has %s free and client.artifact_cushion_bytes keeps %s"+
			" free, so no byte of it fits; free space there, set FAB_ARTIFACT_DIR to a disk with room, or lower the setting",
			jobID, where, sizeWords(free), sizeWords(cushion))
	}
	if limit > 0 && limit < room {
		return limit, "over client.artifact_max_bytes " + sizeWords(limit), ""
	}
	return room, fmt.Sprintf("%s has %s free and client.artifact_cushion_bytes keeps %s free", where, sizeWords(free),
		sizeWords(cushion)), ""
}

// tarPayload is the bytes a delivery's regular files hold, read from its headers alone.
func tarPayload(tarPath string) (int64, error) {
	stream, err := os.Open(tarPath)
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
			if header.Size < 0 {
				return 0, fmt.Errorf("artifact %q has negative size %d", header.Name, header.Size)
			}
			if header.Size > math.MaxInt64-total {
				return 0, fmt.Errorf("artifact payload size overflows int64 at %q", header.Name)
			}
			total += header.Size
		}
	}
}

// fetchArtifactsOnce is one fetch (client.py _fetch_artifacts_once): (delivered, true), or (_, false) when the stream was
// cut or damaged and quiet asks the caller to try again; its errors are then the caller's one line, not each file's.
func fetchArtifactsOnce(b *fabd.Binding, project, jobID, base string, one *oneArtifact, say func(string), quiet bool) (bool, bool) {
	fail := func(err error) (bool, bool) {
		errf("artifact delivery FAILED for %s: %v", jobID, err)
		return false, true
	}
	most, bound, refusal := artifactRoom(b, base, jobID)
	if refusal != "" {
		errf("%s", refusal)
		return false, true
	}
	retry := func(err error) (bool, bool) {
		if quiet {
			return false, false
		}
		return fail(err)
	}
	scratch, err := os.MkdirTemp(base, ".incoming-")
	if err != nil {
		return retry(err)
	}
	defer os.RemoveAll(scratch)
	tarPath := filepath.Join(scratch, "artifacts.tar")
	request := proto.Request{Op: "job.artifacts", Fields: map[string]any{"project": project, "job": jobID}}
	if one != nil {
		request.Fields["file"] = one.path
	}
	reply, err := fabd.CallSink(b, request, tarPath, most, dataTimeout)
	if err != nil {
		var refused *fabd.Refused
		var full *fabd.SinkFull
		if errors.As(err, &full) {
			errf("artifact delivery STOPPED for %s at %s: %s; the partial download was deleted. Free space, set"+
				" FAB_ARTIFACT_DIR to a disk with room, or raise the setting", jobID, sizeWords(most), bound)
			return false, true
		}
		if errors.As(err, &refused) {
			return fail(err)
		}
		return retry(err)
	}
	if one != nil && reply["file"] != one.path {
		return fail(errors.New("this fabd does not serve --file: it answered with the whole delivery, which was deleted"))
	}
	// Unpacking writes the files again beside the tar: they too keep the cushion.
	need, err := tarPayload(tarPath)
	if err != nil {
		return retry(err)
	}
	if left, bound, refusal := artifactRoom(b, scratch, jobID); refusal != "" || need > left {
		if refusal == "" {
			refusal = fmt.Sprintf("artifact delivery REFUSED for %s: its files hold %s and unpacking them would pass %s;"+
				" the download was deleted", jobID, sizeWords(need), bound)
		}
		errf("%s", refusal)
		return false, true
	}
	if err := extractData(tarPath, scratch); err != nil {
		return retry(err)
	}
	raw, err := os.ReadFile(filepath.Join(scratch, ".fabd-artifacts.json"))
	if err != nil {
		return retry(err)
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
	for name, why := range manifest.Failed {
		bad[name] = why
	}
	damaged := false
	for name, want := range manifest.Files {
		sum, err := fileDigest(filepath.Join(tree, name))
		if err != nil {
			bad[name], damaged = err.Error(), true
		} else if sum != want {
			bad[name], damaged = "digest differs from the node's", true
		}
	}
	if damaged && quiet {
		return false, false
	}
	for name, why := range bad {
		errf("artifact %s: %s", name, why)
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
	if st, err := os.Stat(tree); err == nil && st.IsDir() && !damaged {
		if !publishArtifacts(tree, destination) {
			errf("artifact delivery FAILED for %s: %s holds something else; it was left as it was. Move it, or set FAB_ARTIFACT_DIR", jobID, destination)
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
func confirmArtifacts(b *fabd.Binding, project, jobID string, manifest []byte) {
	sum := sha256.Sum256(manifest)
	_, _ = fabd.Call(b, proto.Request{Op: "job.artifacts_received", Fields: map[string]any{"project": project, "job": jobID, "manifest": hex.EncodeToString(sum[:])}}, "", 20*time.Second)
}
