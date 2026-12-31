// Package jobroot shares the kept clients' job-index writer.
package jobroot

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"syscall"
)

const Max = 4096

type Entry struct {
	Key   string
	Value json.RawMessage
}

func recordMatches(raw json.RawMessage, root string, bound map[string]string) bool {
	var rec struct {
		Root    string            `json:"root"`
		Project string            `json:"project"`
		Repo    string            `json:"repo"`
		Bound   map[string]string `json:"bound"`
	}
	if json.Unmarshal(raw, &rec) != nil || rec.Root != root {
		return false
	}
	wantProject := bound["FABD_PROJECT"]
	wantRepo := bound["FABD_REPO"]
	gotProject := rec.Project
	if gotProject == "" {
		gotProject = rec.Bound["FABD_PROJECT"]
	}
	gotRepo := rec.Repo
	if gotRepo == "" {
		gotRepo = rec.Bound["FABD_REPO"]
	}
	if gotProject != wantProject || gotRepo != wantRepo {
		return false
	}
	for k, v := range bound {
		if k == "FABD_PROJECT" || k == "FABD_REPO" {
			continue
		}
		if rec.Bound[k] != v {
			return false
		}
	}
	for k, v := range rec.Bound {
		if k == "FABD_PROJECT" || k == "FABD_REPO" {
			continue
		}
		if bound[k] != v {
			return false
		}
	}
	return true
}

// Write is routewrap.py _write_cached_job_root: the job moves to the newest place, the oldest past the cap drop,
// and the file is replaced whole. Key order is the cache's age order, so the file is read and written in order.
func Write(path, jobID, root string, bound map[string]string) error {
	if bound == nil {
		bound = map[string]string{}
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	lock, err := os.OpenFile(path+".lock", os.O_CREATE|os.O_RDWR|syscall.O_NOFOLLOW, 0o600)
	if err != nil {
		return err
	}
	defer lock.Close()
	if err := syscall.Flock(int(lock.Fd()), syscall.LOCK_EX); err != nil {
		return err
	}
	entries := Read(path)
	kept := make([]Entry, 0, len(entries)+1)
	existingIdx := -1
	var existingVal json.RawMessage
	for i, entry := range entries {
		if entry.Key == jobID {
			existingIdx = i
			existingVal = entry.Value
			continue
		}
		kept = append(kept, entry)
	}
	// Skip full-file rewrite + fsync when jobID already maps to the same canonical (root, bound)
	// inside the newer half of the LRU window (no risk of near-term eviction).
	if existingIdx >= 0 && len(entries) <= Max && len(entries)-existingIdx <= Max/2 && recordMatches(existingVal, root, bound) {
		return nil
	}
	value, err := json.Marshal(map[string]any{"root": root, "bound": bound})
	if err != nil {
		return err
	}
	added := Entry{jobID, value}
	kept = append(kept, added)
	if len(kept) > Max {
		kept = kept[len(kept)-Max:]
	}
	return Store(path, kept, added)
}

// Replace serialises kept into a temp file, fsyncs it and swaps it in for path. Any error before
// the rename removes the temp file and returns that error.
func Replace(path string, kept []Entry) error {
	var out bytes.Buffer
	out.WriteByte('{')
	for i, entry := range kept {
		if i > 0 {
			out.WriteString(", ")
		}
		key, err := json.Marshal(entry.Key)
		if err != nil {
			return err
		}
		out.Write(key)
		out.WriteString(": ")
		out.Write(entry.Value)
	}
	out.WriteByte('}')
	tmp, err := os.CreateTemp(filepath.Dir(path), ".job-roots-")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	ok := false
	defer func() {
		if !ok {
			tmp.Close()
			os.Remove(tmpName)
		}
	}()
	if _, err := tmp.Write(out.Bytes()); err != nil {
		return err
	}
	if err := tmp.Sync(); err != nil {
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, path); err != nil {
		return err
	}
	ok = true
	return nil
}

// Read reads the cache in its key order, the appended records newest; an index file that is missing or not one
// JSON object reads as empty, as routewrap.py's writer takes it.
func Read(path string) []Entry {
	pending := Pending(path)
	return Apply(readIndex(path), pending)
}

func readIndex(path string) []Entry {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	if tok, err := dec.Token(); err != nil || tok != json.Delim('{') {
		return nil
	}
	var entries []Entry
	for dec.More() {
		tok, err := dec.Token()
		if err != nil {
			return nil
		}
		key, ok := tok.(string)
		if !ok {
			return nil
		}
		var value json.RawMessage
		if err := dec.Decode(&value); err != nil {
			return nil
		}
		entries = append(entries, Entry{key, value})
	}
	return entries
}
