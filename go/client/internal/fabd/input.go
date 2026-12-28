package fabd

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

const inputManifestFormat = "fabd-input-2"

type inputRow struct {
	source string
	name   string
	kind   string
	target string
}

func collectInputTree(path string, followOutside bool) ([]inputRow, error) {
	path, err := filepath.Abs(path)
	if err != nil {
		return nil, err
	}
	info, err := os.Stat(path)
	if err != nil {
		return nil, fmt.Errorf("fab: --input %s is not a file or directory", path)
	}
	type rawRow struct{ source, name string }
	var rows []rawRow
	if st, err := os.Lstat(path); err == nil && st.Mode()&os.ModeSymlink != 0 && !info.IsDir() {
		return nil, fmt.Errorf("fab: --input %s is not a file or directory", path)
	}
	switch {
	case info.IsDir():
		if _, err := os.Lstat(filepath.Join(path, ".git")); err == nil {
			return nil, fmt.Errorf("fab: --input %s is inside Git: stage generated DATA outside every repository", path)
		}
		err := filepath.WalkDir(path, func(p string, _ fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}
			if p != path {
				rel, _ := filepath.Rel(path, p)
				rows = append(rows, rawRow{p, filepath.ToSlash(rel)})
			}
			return nil
		})
		if err != nil {
			return nil, err
		}
	case info.Mode().IsRegular():
		rows = []rawRow{{path, filepath.Base(path)}}
	default:
		return nil, fmt.Errorf("fab: --input %s is not a file or directory", path)
	}

	entries := make([]inputEntry, 0, len(rows))
	out := make([]inputRow, 0, len(rows))
	sources := make(map[string]string, len(rows))
	for _, one := range rows {
		sources[one.name] = one.source
		st, err := os.Lstat(one.source)
		if err != nil {
			return nil, err
		}
		switch {
		case st.Mode()&os.ModeSymlink != 0:
			target, err := os.Readlink(one.source)
			if err != nil {
				return nil, err
			}
			entries = append(entries, inputEntry{one.name, "link", target})
			out = append(out, inputRow{source: one.source, name: one.name, kind: "link", target: target})
		case st.IsDir():
			entries = append(entries, inputEntry{one.name, "dir", ""})
			out = append(out, inputRow{source: one.source, name: one.name, kind: "dir"})
		case st.Mode().IsRegular():
			entries = append(entries, inputEntry{one.name, "file", ""})
			out = append(out, inputRow{source: one.source, name: one.name, kind: "file"})
		default:
			return nil, fmt.Errorf("fab: --input holds %s, which is not a plain file, directory or link", one.source)
		}
	}
	if refusals := inputLinkRefusals(entries); len(refusals) > 0 {
		followed := map[string]string{}
		for _, ref := range refusals {
			src := sources[ref.name]
			st, lerr := os.Lstat(src)
			if !followOutside || lerr != nil || st.Mode()&os.ModeSymlink == 0 {
				return nil, fmt.Errorf("fab: --input refuses %s: a link may only name a path inside the DATA; copy what it names in"+
					" (cp -rL), leave it out, or pass --input-follow-outside to send the file it names", ref.why)
			}
			real, err := filepath.EvalSymlinks(src)
			if err != nil {
				return nil, fmt.Errorf("fab: --input-follow-outside: %s names no file to send (%s)", ref.why, src)
			}
			rst, err := os.Stat(real)
			if err != nil {
				return nil, fmt.Errorf("fab: --input-follow-outside: %s names no file to send (%s)", ref.why, real)
			}
			if !rst.Mode().IsRegular() {
				kind := "file"
				if rst.IsDir() {
					kind = "directory"
				}
				return nil, fmt.Errorf("fab: --input refuses %s: --input-follow-outside sends ONE FILE and never follows a link to a %s,"+
					" inside the DATA or outside it. Copy what it names into the DATA and pass the copy: cp -al %s <DATA>/%s"+
					" (cp -rL for a link to a file), or leave the link out", ref.why, kind, src, ref.name)
			}
			followed[ref.name] = real
		}
		for i := range entries {
			if _, ok := followed[entries[i].name]; ok {
				entries[i].kind = "file"
				entries[i].target = ""
			}
		}
		for i := range out {
			if real, ok := followed[out[i].name]; ok {
				out[i].source = real
				out[i].kind = "file"
				out[i].target = ""
			}
		}
		if why := inputLinkRefusal(entries); why != "" {
			return nil, fmt.Errorf("fab: --input refuses %s", why)
		}
	}
	sort.Slice(out, func(i, j int) bool { return out[i].name < out[j].name })
	return out, nil
}

type blobRef struct {
	source string
	size   int64
}

func InputManifest(path string) ([]byte, map[string]blobRef, error) {
	return InputManifestFollowing(path, false)
}

// InputManifestFollowing is InputManifest with optional --input-follow-outside resolution.
func InputManifestFollowing(path string, followOutside bool) ([]byte, map[string]blobRef, error) {
	rows, err := collectInputTree(path, followOutside)
	if err != nil {
		return nil, nil, err
	}
	entries := make([][]any, 0, len(rows))
	blobs := map[string]blobRef{}
	for _, row := range rows {
		if row.kind == "link" {
			entries = append(entries, []any{row.name, "link", int64(0o777), row.target, int64(0)})
			continue
		}
		st, err := os.Stat(row.source)
		if err != nil {
			return nil, nil, err
		}
		mode := int64(st.Mode().Perm())
		if row.kind == "dir" {
			entries = append(entries, []any{row.name, "dir", mode, nil, int64(0)})
			continue
		}
		f, err := os.Open(row.source)
		if err != nil {
			return nil, nil, err
		}
		h := sha256.New()
		n, err := io.Copy(h, f)
		f.Close()
		if err != nil {
			return nil, nil, err
		}
		dig := hex.EncodeToString(h.Sum(nil))
		entries = append(entries, []any{row.name, "file", mode, dig, n})
		blobs[dig] = blobRef{source: row.source, size: n}
	}
	// Exact Python json.dumps({"format": "fabd-input-2", "entries": entries}, separators=(",", ":")).
	type manifestDoc struct {
		Format  string  `json:"format"`
		Entries [][]any `json:"entries"`
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(manifestDoc{Format: inputManifestFormat, Entries: entries}); err != nil {
		return nil, nil, err
	}
	raw := bytes.TrimSuffix(buf.Bytes(), []byte("\n"))
	return raw, blobs, nil
}

// StageInputFollowing is StageInput with optional --input-follow-outside resolution.
func StageInputFollowing(path, parent string, followOutside bool) (string, string, error) {
	rows, err := collectInputTree(path, followOutside)
	if err != nil {
		return "", "", err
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
		switch one.kind {
		case "link":
			header.Typeflag = tar.TypeSymlink
			header.Linkname = one.target
		case "dir":
			header.Typeflag, header.Name = tar.TypeDir, one.name+"/"
		default:
			header.Typeflag, header.Size = tar.TypeReg, st.Size()
		}
		if err := writer.WriteHeader(header); err != nil {
			return "", "", err
		}
		if one.kind == "file" {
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

type inputEntry struct{ name, kind, target string }

type inputLinkRefusalItem struct{ name, why string }

const inputLinkHops = 40

func inputLinkRefusal(entries []inputEntry) string {
	if refs := inputLinkRefusals(entries); len(refs) > 0 {
		return refs[0].why
	}
	return ""
}

func inputLinkRefusals(entries []inputEntry) []inputLinkRefusalItem {
	tree := map[string]inputEntry{}
	for _, one := range entries {
		one.name = strings.TrimRight(one.name, "/")
		if _, twice := tree[one.name]; twice {
			return []inputLinkRefusalItem{{one.name, one.name + " comes twice in the DATA"}}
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
				return []inputLinkRefusalItem{{name, fmt.Sprintf("%s sits under %s, which is a %s, not a directory", name, above, one.kind)}}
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
	var refusals []inputLinkRefusalItem
	for _, name := range names {
		one := tree[name]
		if one.kind != "link" {
			continue
		}
		if one.target == "" || strings.HasPrefix(one.target, "/") || strings.ContainsRune(one.target, 0) {
			refusals = append(refusals, inputLinkRefusalItem{name, fmt.Sprintf("%s -> %s is not a relative link inside the DATA", name, one.target)})
			continue
		}
		parts := strings.Split(name, "/")
		hops := 0
		if _, why := resolve(parts[:len(parts)-1], one.target, &hops); why != "" {
			refusals = append(refusals, inputLinkRefusalItem{name, fmt.Sprintf("%s -> %s %s", name, one.target, why)})
		}
	}
	return refusals
}

func ShipInput(b *Binding, project, repo, path string, say func(string)) (string, error) {
	return ShipInputFollowing(b, project, repo, path, false, say)
}

// ShipInputFollowing is ShipInput with optional --input-follow-outside resolution.
func ShipInputFollowing(b *Binding, project, repo, path string, followOutside bool, say func(string)) (string, error) {
	raw, blobs, err := InputManifestFollowing(path, followOutside)
	if err != nil {
		return "", err
	}
	// The list of missing files comes back in one frame and their names go out in one: past this many files (160 bytes each
	// is more than either takes) they go as one tar.
	if len(blobs) > proto.MaxFrameBytes/160 {
		return shipInputTar(b, project, repo, path, followOutside, say)
	}
	sum := sha256.Sum256(raw)
	digest := hex.EncodeToString(sum[:])
	scope := func(extra map[string]any) map[string]any {
		f := map[string]any{"project": project, "repo": repo, "sha256": digest}
		for k, v := range extra {
			f[k] = v
		}
		return f
	}
	have, err := CallRetrying(b, proto.Request{Op: "input.have", Fields: scope(nil)}, "")
	if err != nil {
		var ref *Refused
		if errors.As(err, &ref) && ref.Code == "UNKNOWN_OPERATION" {
			return shipInputTar(b, project, repo, path, followOutside, say)
		}
		return "", err
	}
	chunk := NumInt(have["chunk_bytes"])
	if chunk <= 0 {
		chunk = 16 << 20
	}
	if !Truthy(have["manifest"]) {
		tmp, err := os.CreateTemp("", "fabc-manifest-")
		if err != nil {
			return "", err
		}
		tmpName := tmp.Name()
		_, werr := tmp.Write(raw)
		cerr := tmp.Close()
		defer os.Remove(tmpName)
		if werr != nil {
			return "", werr
		}
		if cerr != nil {
			return "", cerr
		}
		have, err = Call(b, proto.Request{Op: "input.manifest", Fields: scope(map[string]any{"size": int64(len(raw))})}, tmpName, 600*time.Second)
		if err != nil {
			return "", err
		}
	}
	missing := stringList(have["missing"])
	if len(missing) == 0 {
		var totalBytes int64
		for _, br := range blobs {
			totalBytes += br.size
		}
		if say != nil {
			say(fmt.Sprintf("input: %s held (%d files, %d bytes)", digest[:12], len(blobs), totalBytes))
		}
		return digest, nil
	}
	var uploadBytes int64
	for _, d := range missing {
		br, ok := blobs[d]
		if !ok {
			return "", fmt.Errorf("fab: fabd asks for file %s this DATA does not hold", d)
		}
		uploadBytes += br.size
	}
	if say != nil {
		say(fmt.Sprintf("input: uploading %d bytes in %d of %d files, digest %s", uploadBytes, len(missing), len(blobs), digest[:12]))
	}
	resumable := have["blob_ranges"] == true
	offsets := intMap(have["received"])
	if err := sendBlobs(b, scope, blobs, missing, chunk, resumable, offsets); err != nil {
		return "", err
	}
	finalCheck, err := CallRetrying(b, proto.Request{Op: "input.have", Fields: scope(nil)}, "")
	if err != nil {
		return "", err
	}
	if left := stringList(finalCheck["missing"]); len(left) > 0 {
		return "", fmt.Errorf("fab: fabd still lacks %d file(s) of input %s", len(left), digest[:12])
	}
	return digest, nil
}

// resumeAt is where an upload goes on. fabd can hold every byte of a file that is not finished yet: another upload
// of it is at its checksum, or ended there. The last byte is then sent again; fabd waits for the other upload, or
// checks and finishes the file itself.
func resumeAt(have, size int64) int64 {
	if size > 0 && have == size {
		return size - 1
	}
	return have
}

func sendBlobs(b *Binding, scope func(map[string]any) map[string]any, blobs map[string]blobRef, missing []string, chunk int64, resumable bool, offsets map[string]int64) error {
	pending := append([]string(nil), missing...)
	delays := RetryDelays()
	misses := 0
	reconcile := false
	for len(pending) > 0 || reconcile {
		if reconcile {
			check, err := Call(b, proto.Request{Op: "input.have", Fields: scope(nil)}, "", 0)
			if err != nil {
				if misses == len(delays) {
					return &Unreachable{Msg: fmt.Sprintf("%s; input upload outcome UNKNOWN; the same DATA resumes from input.have", err)}
				}
				time.Sleep(delays[misses])
				misses++
				continue
			}
			pending = stringList(check["missing"])
			offsets = intMap(check["received"])
			reconcile = false
			if len(pending) == 0 {
				return nil
			}
		}
		first := pending[0]
		br, ok := blobs[first]
		if !ok {
			return fmt.Errorf("fab: fabd asks for file %s this DATA does not hold", first)
		}
		off := int64(0)
		if resumable {
			off = resumeAt(offsets[first], br.size)
			if off < 0 || (br.size > 0 && off >= br.size) || (br.size == 0 && off != 0) {
				return fmt.Errorf("fab: fabd reported invalid offset %d for file %s (size %d)", off, first, br.size)
			}
		}
		var (
			reqFields map[string]any
			parts     []StreamPart
			batchLen  int
			ranged    = resumable && (off > 0 || br.size > chunk)
			length    int64
			sentBytes int64
			readBytes int64
		)
		if ranged {
			length = min(chunk, br.size-off)
			batchLen = 1
			sentBytes = length
			if off+length >= br.size {
				readBytes = br.size
			}
			reqFields = scope(map[string]any{
				"blobs":  []any{[]any{first, br.size}},
				"offset": off,
				"length": length,
			})
			parts = []StreamPart{{Path: br.source, Offset: off, Length: length}}
		} else {
			var batch []string
			var blobSpecs []any
			var total int64
			for _, d := range pending {
				r, ok := blobs[d]
				if !ok {
					return fmt.Errorf("fab: fabd asks for file %s this DATA does not hold", d)
				}
				if len(batch) > 0 && (total+r.size > chunk || (resumable && offsets[d] > 0)) {
					break
				}
				batch = append(batch, d)
				blobSpecs = append(blobSpecs, []any{d, r.size})
				parts = append(parts, StreamPart{Path: r.source, Offset: 0, Length: r.size})
				total += r.size
			}
			batchLen = len(batch)
			sentBytes = total
			readBytes = total
			reqFields = scope(map[string]any{"blobs": blobSpecs})
		}
		reply, err := CallParts(b, proto.Request{Op: "input.blobs", Fields: reqFields}, parts, ChunkTimeout(b, sentBytes, readBytes))
		if err != nil {
			var ref *Refused
			if errors.As(err, &ref) && ref.Code != "INPUT_INCOMPLETE" && ref.Code != "BUSY" && ref.Code != "OFFSET" && ref.Code != "DATA_HOST_TIMEOUT" {
				return err
			}
			if misses == len(delays) {
				return &Unreachable{Msg: fmt.Sprintf("%s; input upload outcome UNKNOWN; the same DATA resumes from input.have", err)}
			}
			time.Sleep(delays[misses])
			misses++
			reconcile = true
			continue
		}
		if ranged {
			have, ok := NumIntOK(reply["have"])
			if !ok || have <= off || have > br.size {
				return fmt.Errorf("fab: fabd input.blobs made no valid progress for %s (offset %d, have %v, size %d)", first, off, reply["have"], br.size)
			}
			offsets[first] = have
			if have < br.size {
				continue
			}
		}
		pending = pending[batchLen:]
	}
	return nil
}

func stringList(v any) []string {
	list, _ := v.([]any)
	out := make([]string, 0, len(list))
	for _, item := range list {
		if s, ok := item.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

func intMap(v any) map[string]int64 {
	out := map[string]int64{}
	m, _ := v.(map[string]any)
	for k, val := range m {
		out[k] = NumInt(val)
	}
	return out
}

func shipInputTar(b *Binding, project, repo, path string, followOutside bool, say func(string)) (string, error) {
	scratch, err := os.MkdirTemp("", "fabc-input-")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(scratch)
	tarPath, digest, err := StageInputFollowing(path, scratch, followOutside)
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
	check, err := CallRetrying(b, proto.Request{Op: "input.check", Fields: scope(nil)}, "")
	if err != nil {
		return "", err
	}
	if Truthy(check["held"]) {
		if say != nil {
			say("input: " + digest[:12] + " held")
		}
		return digest, nil
	}
	have, chunk := NumInt(check["have"]), NumInt(check["chunk_bytes"])
	if chunk <= 0 {
		chunk = size
	}
	delays := RetryDelays()
	misses := 0
	for {
		have = resumeAt(have, size)
		if have < 0 || (size > 0 && have >= size) || (size == 0 && have != 0) {
			return "", fmt.Errorf("fab: fabd reported invalid input offset %d (size %d)", have, size)
		}
		length := min(chunk, size-have)
		var readBytes int64
		if have+length >= size {
			readBytes = size
		}
		reply, err := CallRange(b, proto.Request{Op: "input.put", Fields: scope(map[string]any{"offset": have, "length": length})}, tarPath, have, length, ChunkTimeout(b, length, readBytes))
		if err != nil {
			var refused *Refused
			isRefused := errors.As(err, &refused)
			if isRefused && refused.Code != "OFFSET" && refused.Code != "BUSY" && refused.Code != "DATA_HOST_TIMEOUT" {
				return "", err
			}
			var un *Unreachable
			if !isRefused && !errors.As(err, &un) {
				return "", err
			}
			if misses == len(delays) {
				if isRefused {
					return "", err
				}
				return "", &Unreachable{Msg: fmt.Sprintf("%s; fabd keeps %d of %d bytes, and the same --input resumes there", err, have, size)}
			}
			time.Sleep(delays[misses])
			misses++
			check, err := CallRetrying(b, proto.Request{Op: "input.check", Fields: scope(nil)}, "")
			if err != nil {
				return "", err
			}
			if Truthy(check["held"]) {
				return digest, nil
			}
			have = NumInt(check["have"])
			continue
		}
		misses = 0
		if held, ok := reply["held"]; !ok || Truthy(held) {
			return digest, nil
		}
		nextHave, ok := NumIntOK(reply["have"])
		if !ok || nextHave <= have || nextHave > size {
			return "", fmt.Errorf("fab: fabd input.put made no valid progress (offset %d, have %v, size %d)", have, reply["have"], size)
		}
		have = nextHave
	}
}

// InputDrop calls input.drop to end one kept input on the hub and reachable nodes; dryRun asks only what that would answer.
func InputDrop(b *Binding, project, repo, sha256, host, key string, dryRun bool) (map[string]any, error) {
	if strings.TrimSpace(project) == "" {
		return nil, errors.New("fab input drop: name a project (--project P)")
	}
	if len(sha256) != 64 {
		return nil, fmt.Errorf("fab input drop: expected 64-hex sha256 digest (got %q)", sha256)
	}
	for i := 0; i < len(sha256); i++ {
		c := sha256[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f')) {
			return nil, fmt.Errorf("fab input drop: expected lowercase 64-hex sha256 digest (got %q)", sha256)
		}
	}
	if key == "" {
		key = NewKey()
	}
	fields := map[string]any{
		"project": project,
		"sha256":  sha256,
		"key":     key,
	}
	if repo != "" {
		fields["repo"] = repo
	}
	if host != "" {
		fields["host"] = host
		fields["node"] = host
	}
	if dryRun {
		delete(fields, "key")
		return Call(b, proto.Request{Op: "input.drop.preview", Fields: fields}, "", 120*time.Second)
	}
	return Call(b, proto.Request{Op: "input.drop", Fields: fields}, "", 120*time.Second)
}
