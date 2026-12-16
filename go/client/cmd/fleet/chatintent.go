package main

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"
)

// chatIntentWindow is how long a logical post keeps its row id for a rerun of the same command. A rerun inside it reuses the id, and
// both fronts dedupe a seat's own row by id (fleetd/chatread/post.py _commit_append, rust fleetd-chat chain::commit_append), so the
// row is stored at most once however many times the caller reruns a post that timed out or said NOT STORED after it had stored.
const chatIntentWindow = 30 * time.Minute

var chatRowID = regexp.MustCompile(`^[0-9a-f]{12}$`)

// chatIntentDir is where a logical post's row id waits for its rerun: the user's runtime dir (tmpfs, gone at reboot, which is
// well past the window), else the user's cache dir.
func chatIntentDir() string {
	if dir := os.Getenv("XDG_RUNTIME_DIR"); dir != "" {
		return filepath.Join(dir, "fleet-chat-intents")
	}
	if dir, err := os.UserCacheDir(); err == nil {
		return filepath.Join(dir, "fleet", "chat-intents")
	}
	return ""
}

// chatIntentDigest names one logical post: every input that decides which row a prepare builds and where it goes. Two runs that
// agree on all of them are the same post; any word, the body, the room, the cwd (the home room), the key or the session apart is
// another post.
func chatIntentDigest(verb string, args []string, body *string, keyPath, sockPath string) string {
	cwd, _ := os.Getwd()
	if abs, err := filepath.Abs(keyPath); err == nil && keyPath != "" {
		keyPath = abs
	}
	parts := []any{"fleet-chat-intent/1", verb, args, body, keyPath, sockPath, os.Getenv("FLEET_CHAT_ROOM"), cwd, chatSession()}
	raw, _ := json.Marshal(parts)
	sum := sha256.Sum256(raw)
	return hex.EncodeToString(sum[:16])
}

// chatIntent is one logical post's row id, kept on disk until a front confirms the row stored.
type chatIntent struct {
	path  string
	id    string
	rerun bool // the id came from an earlier run of this same post that never saw its row confirmed
}

// chatIntentFor returns the row id this post carries: the id an earlier unconfirmed run of the same post minted, inside the window,
// or a fresh one it records for the next rerun. The error is only why the record could not be kept; the id is good either way.
func chatIntentFor(digest string) (chatIntent, error) {
	fresh := func() (string, error) {
		b := make([]byte, 6)
		if _, err := rand.Read(b); err != nil {
			return "", err
		}
		return hex.EncodeToString(b), nil
	}
	id, err := fresh()
	if err != nil {
		return chatIntent{}, err
	}
	dir := chatIntentDir()
	if dir == "" {
		return chatIntent{id: id}, errors.New("no runtime or cache directory")
	}
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return chatIntent{id: id}, err
	}
	chatIntentPrune(dir, time.Now())
	path := filepath.Join(dir, digest)
	for try := 0; try < 2; try++ {
		if got, ok := chatIntentRead(path); ok {
			return chatIntent{path: path, id: got, rerun: true}, nil
		}
		// Written whole beside the record, then linked in: a concurrent run of the same post finds the record complete or not at
		// all, and of two that race exactly one link wins and the other reads the winner's id.
		tmp, err := os.CreateTemp(dir, ".tmp-")
		if err != nil {
			return chatIntent{id: id}, err
		}
		_, werr := tmp.WriteString(id)
		cerr := tmp.Close()
		if werr == nil {
			werr = cerr
		}
		if werr == nil {
			werr = os.Link(tmp.Name(), path)
		}
		os.Remove(tmp.Name())
		if werr == nil {
			return chatIntent{path: path, id: id}, nil
		}
		if !errors.Is(werr, os.ErrExist) {
			return chatIntent{id: id}, werr
		}
		if _, ok := chatIntentRead(path); !ok {
			os.Remove(path) // a stale record past the window: this run is a new post
		}
	}
	return chatIntent{id: id}, errors.New("the record kept changing under this run")
}

// chatIntentRead is the id a record holds when it is well formed and inside the window.
func chatIntentRead(path string) (string, bool) {
	st, err := os.Stat(path)
	if err != nil || time.Since(st.ModTime()) > chatIntentWindow {
		return "", false
	}
	raw, err := os.ReadFile(path)
	id := strings.TrimSpace(string(raw))
	if err != nil || !chatRowID.MatchString(id) {
		return "", false
	}
	return id, true
}

// chatIntentPrune removes records past the window, so the directory holds at most the posts of one window.
func chatIntentPrune(dir string, now time.Time) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	for _, e := range entries {
		if info, err := e.Info(); err == nil && now.Sub(info.ModTime()) > chatIntentWindow {
			os.Remove(filepath.Join(dir, e.Name()))
		}
	}
}

// stored ends the intent once a front confirms the row: a later identical post is a new post, never swallowed as a rerun.
func (c chatIntent) stored() {
	if c.path != "" {
		os.Remove(c.path)
	}
}
