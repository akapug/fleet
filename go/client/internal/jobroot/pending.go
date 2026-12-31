package jobroot


import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"io/fs"
	"os"
	"syscall"
	"time"
)

// FoldEvery is how old the index may grow before a write folds the appended records into it.
var FoldEvery = time.Minute

const pendingMaxBytes = 256 << 10

type pendingLine struct {
	Job   string          `json:"job"`
	Value json.RawMessage `json:"rec"`
}

// Pending reads the appended records, oldest first. A line a cut left half written is passed over.
func Pending(path string) []Entry {
	f, err := os.OpenFile(path+".add", os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return nil
	}
	defer f.Close()
	if st, err := f.Stat(); err != nil || !st.Mode().IsRegular() {
		return nil
	}
	data, err := io.ReadAll(io.LimitReader(f, 4*pendingMaxBytes))
	if err != nil {
		return nil
	}
	var out []Entry
	for _, line := range bytes.Split(data, []byte("\n")) {
		var rec pendingLine
		if json.Unmarshal(line, &rec) == nil && rec.Job != "" && len(rec.Value) > 0 {
			out = append(out, Entry{rec.Job, rec.Value})
		}
	}
	return out
}

// Apply moves each pending record to the newest place of base, the oldest past Max dropping.
func Apply(base, pending []Entry) []Entry {
	if len(pending) == 0 {
		return base
	}
	last := make(map[string]int, len(pending))
	for i, e := range pending {
		last[e.Key] = i
	}
	out := make([]Entry, 0, len(base)+len(last))
	for _, e := range base {
		if _, moved := last[e.Key]; !moved {
			out = append(out, e)
		}
	}
	for i, e := range pending {
		if last[e.Key] == i {
			out = append(out, e)
		}
	}
	if len(out) > Max {
		out = out[len(out)-Max:]
	}
	return out
}

// Store records added, the newest of kept (the whole index as it now reads). The caller holds path+".lock".
func Store(path string, kept []Entry, added Entry) error {
	index, err := os.Stat(path)
	if err != nil && !errors.Is(err, fs.ErrNotExist) {
		return err
	}
	var size int64
	if st, err := os.Lstat(path + ".add"); err == nil {
		size = st.Size()
	}
	if index == nil || time.Since(index.ModTime()) >= FoldEvery || size >= pendingMaxBytes {
		if err := Replace(path, kept); err != nil {
			return err
		}
		// A cut here leaves lines the index already holds; applying them again changes nothing.
		if err := os.Remove(path + ".add"); err != nil && !errors.Is(err, fs.ErrNotExist) {
			return err
		}
		return nil
	}
	line, err := json.Marshal(pendingLine{added.Key, added.Value})
	if err != nil {
		return err
	}
	f, err := os.OpenFile(path+".add", os.O_CREATE|os.O_RDWR|os.O_APPEND|syscall.O_NOFOLLOW, 0o600)
	if err != nil {
		return err
	}
	// A line cut short has no newline: end it, so this one does not join it.
	tail := []byte{'\n'}
	if size > 0 {
		if _, err := f.ReadAt(tail, size-1); err != nil {
			f.Close()
			return err
		}
	}
	if tail[0] != '\n' {
		line = append([]byte{'\n'}, line...)
	}
	_, err = f.Write(append(line, '\n'))
	return errors.Join(err, f.Close())
}
