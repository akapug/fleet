package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
)

// jobRootsCacheMax is fabd/routewrap.py _JOB_ROOT_CACHE_MAX: the job-roots cache keeps this many jobs, oldest dropped
// first (tests/fabd/test_routewrap.py holds the two equal).
const jobRootsCacheMax = 2048

// rememberJobRoot is fabd/client.py remember_job_root: it records the client root and binding a job was submitted
// through in the front's job-roots cache (<fab home>/_global/.state/job-roots.json, fabd/routewrap.py root_holding), so
// a later read of the job asks that binding first. fabd's job.get is project-scoped, and a box root shared by hundreds of
// projects is otherwise searched binding by binding, capped by routewrap.job_root_bound_max (task/12228). Best-effort:
// nothing here ever fails a submit.
func rememberJobRoot(jobID, root string, binding *fabd.Binding) {
	if root == "" {
		root = os.Getenv("FABD_CLIENT_ROOT")
	}
	if root == "" || jobID == "" {
		return
	}
	abs, err := filepath.Abs(root)
	if err != nil {
		return
	}
	bound := map[string]string{}
	if os.Getenv("FABD_PROJECT") != "" && binding != nil && binding.Project != "" && binding.Repo != "" {
		bound = map[string]string{"FABD_PROJECT": binding.Project, "FABD_REPO": binding.Repo}
	}
	state, err := envhome.FabStateDir()
	if err != nil {
		return
	}
	_ = writeJobRoot(filepath.Join(state, "job-roots.json"), jobID, abs, bound)
}

type jobRootEntry struct {
	key   string
	value json.RawMessage
}

// writeJobRoot is routewrap.py _write_cached_job_root: the job moves to the newest place, the oldest past the cap drop,
// and the file is replaced whole. Key order is the cache's age order, so the file is read and written in order.
func writeJobRoot(path, jobID, root string, bound map[string]string) error {
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	entries := readJobRoots(path)
	kept := entries[:0]
	for _, entry := range entries {
		if entry.key != jobID {
			kept = append(kept, entry)
		}
	}
	value, err := json.Marshal(map[string]any{"root": root, "bound": bound})
	if err != nil {
		return err
	}
	kept = append(kept, jobRootEntry{jobID, value})
	if len(kept) > jobRootsCacheMax {
		kept = kept[len(kept)-jobRootsCacheMax:]
	}
	var out bytes.Buffer
	out.WriteByte('{')
	for i, entry := range kept {
		if i > 0 {
			out.WriteString(", ")
		}
		key, err := json.Marshal(entry.key)
		if err != nil {
			return err
		}
		out.Write(key)
		out.WriteString(": ")
		out.Write(entry.value)
	}
	out.WriteByte('}')
	tmp, err := os.CreateTemp(filepath.Dir(path), ".job-roots-")
	if err != nil {
		return err
	}
	if _, err := tmp.Write(out.Bytes()); err != nil {
		tmp.Close()
		os.Remove(tmp.Name())
		return err
	}
	if err := tmp.Close(); err != nil {
		os.Remove(tmp.Name())
		return err
	}
	if err := os.Rename(tmp.Name(), path); err != nil {
		os.Remove(tmp.Name())
		return err
	}
	return nil
}

// readJobRoots reads the cache in its key order; a file that is missing or not one JSON object reads as empty, as
// routewrap.py's writer takes it.
func readJobRoots(path string) []jobRootEntry {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	if tok, err := dec.Token(); err != nil || tok != json.Delim('{') {
		return nil
	}
	var entries []jobRootEntry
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
		entries = append(entries, jobRootEntry{key, value})
	}
	return entries
}
