package fabclient

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
)

const (
	jobIndexMax      = 4096
	jobIndexMaxBytes = 16 << 20
)

func checkRegularFile(st os.FileInfo, path string, maxBytes int64) error {
	if !st.Mode().IsRegular() {
		return fmt.Errorf("%s: not a regular file", path)
	}
	if maxBytes >= 0 && st.Size() > maxBytes {
		return fmt.Errorf("%s: exceeds %d bytes", path, maxBytes)
	}
	return nil
}

func readRegularBounded(path string, maxBytes int64) ([]byte, error) {
	st, err := os.Stat(path)
	if err != nil {
		return nil, err
	}
	if err := checkRegularFile(st, path, maxBytes); err != nil {
		return nil, err
	}
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	if fst, err := f.Stat(); err != nil {
		return nil, err
	} else if err := checkRegularFile(fst, path, -1); err != nil {
		return nil, err
	}
	data, err := io.ReadAll(io.LimitReader(f, maxBytes+1))
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > maxBytes {
		return nil, fmt.Errorf("%s: exceeds %d bytes", path, maxBytes)
	}
	return data, nil
}

// JobRootRecord is one persisted job_id -> client_root mapping in <fab_home>/_global/.state/job-roots.json.
type JobRootRecord struct {
	Root    string            `json:"root"`
	Project string            `json:"project,omitempty"`
	Repo    string            `json:"repo,omitempty"`
	Bound   map[string]string `json:"bound,omitempty"`
}

// FabHome follows fleetd-infra's fabhome::fab_home_in. Only the default
// fleet uses its sibling .fab; a sandbox keeps its own spelling.
func FabHome() (string, error) {
	home := os.Getenv("HOME")
	absolute := func(path string) (string, error) {
		if home != "" && (path == "~" || strings.HasPrefix(path, "~/")) {
			path = filepath.Join(home, path[1:])
		}
		return filepath.Abs(path)
	}
	if pin := os.Getenv("FAB_HOME"); pin != "" {
		return absolute(pin)
	}
	// A set but empty FLEET_HOME masks MELD_HOME.
	named, ok := os.LookupEnv("FLEET_HOME")
	if !ok {
		named = os.Getenv("MELD_HOME")
	}
	if named != "" {
		fleet, err := absolute(named)
		if err != nil || home == "" {
			return fleet, err
		}
		root, err := filepath.Abs(filepath.Join(home, ".fleet"))
		if err != nil {
			return "", err
		}
		if fleet != root {
			a, ea := filepath.EvalSymlinks(fleet)
			b, eb := filepath.EvalSymlinks(root)
			if ea != nil || eb != nil || a != b {
				return fleet, nil
			}
		}
	}
	if home == "" {
		return "", errors.New("no fab home: set FAB_HOME, FLEET_HOME, MELD_HOME or HOME")
	}
	return filepath.Abs(filepath.Join(home, ".fab"))
}

// JobIndexPath returns <fab_home>/_global/.state/job-roots.json.
func JobIndexPath() (string, error) {
	home, err := FabHome()
	if err != nil {
		return "", err
	}
	return jobIndexAt(home), nil
}

// jobIndexAt is the one job-roots index under fabHome: the submit path and the front's job-id resolver
// (RouteState.RootHolding) read and write this same file through recordJobRootAt and lookupJobRootAt.
func jobIndexAt(fabHome string) string {
	return filepath.Join(fabHome, "_global", ".state", "job-roots.json")
}

type orderedIndexEntry struct {
	key   string
	value json.RawMessage
}

// RecordJobRoot atomically persists jobID -> (root, project, repo) in the shared job-roots index
// under an exclusive flock, so subsequent `fab job get` / `tail` / `wait` / `log` calls resolve
// any root directly in O(1) without polling a bounded subset of enrolled roots.
func RecordJobRoot(jobID, root, project, repo string) error {
	if root == "" {
		root = os.Getenv("FABD_CLIENT_ROOT")
	}
	if jobID == "" || root == "" {
		return nil
	}
	idxPath, err := JobIndexPath()
	if err != nil {
		return err
	}
	return recordJobRootAt(idxPath, jobID, root, project, repo)
}

func jobRecordMatches(existing JobRootRecord, absRoot, project, repo string) bool {
	return existing.Root == absRoot && existing.Project == project && existing.Repo == repo
}

func recordJobRootAt(idxPath, jobID, root, project, repo string) error {
	if jobID == "" || root == "" {
		return nil
	}
	if strings.ContainsAny(jobID, "\r\n\x00") {
		return fmt.Errorf("fab: invalid job id %q", jobID)
	}
	absRoot, err := filepath.Abs(root)
	if err != nil {
		return err
	}
	dir := filepath.Dir(idxPath)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	lockFile, err := os.OpenFile(idxPath+".lock", os.O_CREATE|os.O_RDWR|syscall.O_NOFOLLOW, 0o600)
	if err != nil {
		return err
	}
	defer lockFile.Close()
	if err := syscall.Flock(int(lockFile.Fd()), syscall.LOCK_EX); err != nil {
		return err
	}
	defer func() { _ = syscall.Flock(int(lockFile.Fd()), syscall.LOCK_UN) }()

	entries := readOrderedJobIndex(idxPath)
	kept := make([]orderedIndexEntry, 0, len(entries)+1)
	existingIdx := -1
	var existingRec JobRootRecord
	for i, e := range entries {
		if e.key == jobID {
			if dec, ok := decodeJobRecord(e.value); ok {
				existingIdx = i
				existingRec = dec
			}
			continue
		}
		kept = append(kept, e)
	}
	// Skip full-file rewrite + fsync when jobID is already recorded with the same
	// canonical (root, project, repo) and sits in the newer half of the LRU window
	// (no risk of near-term eviction).
	if existingIdx >= 0 && len(entries) <= jobIndexMax && len(entries)-existingIdx <= jobIndexMax/2 && jobRecordMatches(existingRec, absRoot, project, repo) {
		return nil
	}
	rec := JobRootRecord{Root: absRoot, Project: project, Repo: repo}
	if project != "" || repo != "" {
		rec.Bound = map[string]string{}
		if project != "" {
			rec.Bound["FABD_PROJECT"] = project
		}
		if repo != "" {
			rec.Bound["FABD_REPO"] = repo
		}
	}
	val, err := json.Marshal(rec)
	if err != nil {
		return err
	}
	kept = append(kept, orderedIndexEntry{key: jobID, value: val})
	if len(kept) > jobIndexMax {
		kept = kept[len(kept)-jobIndexMax:]
	}

	var buf bytes.Buffer
	buf.WriteByte('{')
	for i, e := range kept {
		if i > 0 {
			buf.WriteString(", ")
		}
		k, err := json.Marshal(e.key)
		if err != nil {
			return err
		}
		buf.Write(k)
		buf.WriteString(": ")
		buf.Write(e.value)
	}
	buf.WriteByte('}')

	tmp, err := os.CreateTemp(dir, ".job-roots-")
	if err != nil {
		return err
	}
	tmpName, ok := tmp.Name(), false
	defer func() {
		if !ok {
			_ = tmp.Close()
			_ = os.Remove(tmpName)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		return err
	}
	if _, err := tmp.Write(buf.Bytes()); err != nil {
		return err
	}
	if err := tmp.Sync(); err != nil {
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, idxPath); err != nil {
		return err
	}
	ok = true
	return nil
}

func decodeJobRecord(raw json.RawMessage) (JobRootRecord, bool) {
	var rec JobRootRecord
	if err := json.Unmarshal(raw, &rec); err != nil || rec.Root == "" || !filepath.IsAbs(rec.Root) {
		return JobRootRecord{}, false
	}
	if rec.Project == "" {
		rec.Project = rec.Bound["FABD_PROJECT"]
	}
	if rec.Repo == "" {
		rec.Repo = rec.Bound["FABD_REPO"]
	}
	return rec, true
}

// LookupJobRoot looks up jobID in the persistent job-roots index.
func LookupJobRoot(jobID string) (JobRootRecord, bool) {
	idxPath, err := JobIndexPath()
	if err != nil {
		return JobRootRecord{}, false
	}
	return lookupJobRootAt(idxPath, jobID)
}

func lookupJobRootFreshAt(idxPath, jobID string) (JobRootRecord, bool, bool) {
	if jobID == "" || strings.ContainsAny(jobID, "\r\n\x00") {
		return JobRootRecord{}, false, false
	}
	entries := readOrderedJobIndex(idxPath)
	for i, e := range slices.Backward(entries) {
		if e.key != jobID {
			continue
		}
		rec, ok := decodeJobRecord(e.value)
		if !ok {
			return JobRootRecord{}, false, false
		}
		fresh := len(entries) <= jobIndexMax && len(entries)-i <= jobIndexMax/2
		return rec, true, fresh
	}
	return JobRootRecord{}, false, false
}

func lookupJobRootAt(idxPath, jobID string) (JobRootRecord, bool) {
	if jobID == "" || strings.ContainsAny(jobID, "\r\n\x00") {
		return JobRootRecord{}, false
	}
	data, err := readRegularBounded(idxPath, jobIndexMaxBytes)
	if err != nil {
		return JobRootRecord{}, false
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	var table map[string]json.RawMessage
	if err := dec.Decode(&table); err != nil || table == nil {
		return JobRootRecord{}, false
	}
	if _, err := dec.Token(); err != io.EOF {
		return JobRootRecord{}, false
	}
	raw, ok := table[jobID]
	if !ok {
		return JobRootRecord{}, false
	}
	return decodeJobRecord(raw)
}

func validProjectSegment(project string) bool {
	return project != "" && project != "." && project != ".." && project != "_global" && !strings.ContainsAny(project, "/\\\x00")
}

func bindWithProject(root, project string) (*Binding, error) {
	b, err := Bind(root)
	if err != nil {
		return nil, err
	}
	if project != "" {
		b.Project = project
	}
	return b, nil
}

// BindRecordedJobRoot opens an indexed job's enrolled root, not the current call's socket,
// credential selector, or scope overrides. The caller keeps its own binding for any new submit.
func BindRecordedJobRoot(rec JobRootRecord) (*Binding, error) {
	if !filepath.IsAbs(rec.Root) || (rec.Project != "" && !validProjectSegment(rec.Project)) {
		return nil, fmt.Errorf("fab: invalid recorded job root or project")
	}
	b, err := bind(rec.Root, func(string) string { return "" })
	if err != nil {
		return nil, err
	}
	b.Project, b.Repo = firstNonEmpty(rec.Project, b.Project), firstNonEmpty(rec.Repo, b.Repo)
	return b, nil
}

// BindForJob resolves the client binding for a job read (`fab job get|wait|log|cancel|tail`):
//  1. Explicit `--client-root` wins.
//  2. Persistent atomic `job -> root` index (O(1), never bounded by an 8-root poll cap).
//     When `--project` is given, only an index entry matching that project is used.
//  3. When `--project` is given, narrow directly to `<fab_home>/<project>/fabd-client`.
//  4. Fall back to `Bind("")` (`FABD_CLIENT_ROOT` / `FABD_SOCKET` + `FABD_TOKEN_FILE`).
func BindForJob(clientRoot, project, jobID string) (*Binding, error) {
	if project != "" && !validProjectSegment(project) {
		return nil, fmt.Errorf("fab: invalid project name %q", project)
	}
	if clientRoot != "" {
		return bindWithProject(clientRoot, project)
	}
	if jobID != "" {
		if rec, ok := LookupJobRoot(jobID); ok && (project == "" || rec.Project == "" || rec.Project == project) {
			if b, err := bindWithProject(rec.Root, firstNonEmpty(project, rec.Project)); err == nil {
				if rec.Repo != "" {
					b.Repo = rec.Repo
				}
				return b, nil
			}
		}
	}
	if project != "" {
		if home, err := FabHome(); err == nil {
			projRoot := filepath.Join(home, project, "fabd-client")
			if _, statErr := os.Stat(filepath.Join(projRoot, "fabd-client.json")); statErr == nil {
				return bindWithProject(projRoot, project)
			}
		}
	}
	return bindWithProject("", project)
}

func readOrderedJobIndex(path string) []orderedIndexEntry {
	data, err := readRegularBounded(path, jobIndexMaxBytes)
	if err != nil {
		return nil
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	if tok, err := dec.Token(); err != nil || tok != json.Delim('{') {
		return nil
	}
	var entries []orderedIndexEntry
	for dec.More() {
		kTok, err := dec.Token()
		key, ok := kTok.(string)
		if err != nil || !ok {
			return nil
		}
		var val json.RawMessage
		if err := dec.Decode(&val); err != nil {
			return nil
		}
		if _, ok := decodeJobRecord(val); ok {
			entries = append(entries, orderedIndexEntry{key: key, value: val})
		}
	}
	if endTok, err := dec.Token(); err != nil || endTok != json.Delim('}') {
		return nil
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil
	}
	return entries
}
