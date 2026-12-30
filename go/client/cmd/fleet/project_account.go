package main

import (
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"slices"
	"strings"
	"syscall"
)

// asksProjectKey is the question for the key that a command takes on stdin, empty for one that takes none: `fleet projects
// account NAME --api-key --apply` a Claude API key, `fleet room join HOME-URL PROJECT` the key of the room. At a terminal it
// is asked for without showing it.
func asksProjectKey(words []string) string {
	switch {
	case len(words) < 3 || asksHelp(words[2:]):
	case words[0] == "projects" && words[1] == "account" && slices.Contains(words[2:], "--api-key") && slices.Contains(words[2:], "--apply"):
		return "The project's Claude API key (it is not shown): "
	case words[0] == "room" && words[1] == "join" && slices.ContainsFunc(words[2:], func(w string) bool { return strings.HasPrefix(w, "callers=") }):
		// This program does not know what is joined, so the words fit a first join and a later one.
		return "The key that the owner of the room gave you (it is not shown; if the project is in this room already, press Enter and the key it has stays): "
	case words[0] == "room" && words[1] == "join":
		return "The key that the owner of the room gave you (it is not shown): "
	}
	return ""
}

// strayRoomKey says that `fleet room join` carries more than an address, a project, the short names key=NAME and room=ROOM, and
// the ids of callers=ID[,ID], so that one of its words may be the key. The server knows which words are right; this one only holds back what could be a key.
func strayRoomKey(words []string) bool {
	if len(words) < 2 || words[0] != "room" || words[1] != "join" || asksHelp(words[2:]) {
		return false
	}
	seen := map[string]bool{}
	for _, word := range words[2:] {
		name, value, given := strings.Cut(word, "=")
		kind, long := "project", len(word) > 48
		switch {
		case strings.Contains(word, "://"):
			kind, long = "url", false
		case given && (name == "key" || name == "room"):
			kind, long = name, len(value) > 32 && name == "key" || len(value) > 80
		case given && name == "callers":
			kind, long = name, slices.ContainsFunc(strings.Split(value, ","), func(id string) bool { return len(id) > 48 || strings.HasPrefix(id, "sk-") })
		case given || strings.HasPrefix(word, "-") || strings.HasPrefix(word, "sk-"):
			return true
		}
		if long || seen[kind] {
			return true
		}
		seen[kind] = true
	}
	return false
}

const strayRoomKeyNote = "fleet room join: say only the address of the home and the project, who there may call its agents as callers=ID[,ID], and where the usual ones do not fit key=NAME (at most 32 signs) and room=ROOM. A key is never an argument, since the words of a command stand in your shell's history and in the list of processes. Nothing was sent. If one of these was the key, ask for a new one; then: fleet room join HOME-URL PROJECT, which asks for it"

// strayProjectKey says that `fleet projects account ... --api-key` carries more than the project's name, which may be the key
// itself. It is refused here, unsent and unshown.
func strayProjectKey(words []string) bool {
	if len(words) < 2 || words[0] != "projects" || words[1] != "account" || asksHelp(words[2:]) {
		return false
	}
	names, asked := 0, false
	for _, word := range words[2:] {
		switch {
		case word == "--api-key":
			asked = true
		case strings.HasPrefix(word, "--api-key="):
			return true
		case word == "--apply":
		case strings.HasPrefix(word, "sk-"):
			names += 2
		default:
			names++
		}
	}
	return asked && names > 1
}

const strayProjectKeyNote = "fleet projects account: a key is never an argument, since the words of a command stand in your shell's history and in the list of processes. Nothing was sent. If that was a key, make a new one; then: fleet projects account NAME --api-key --apply, which asks for it"

// askHidden asks for one line at the terminal and does not show what is typed. The terminal is put back however this ends.
func askHidden(ask string) (string, error) {
	stty := func(word string) error {
		cmd := exec.Command("stty", word)
		cmd.Stdin = os.Stdin
		return cmd.Run()
	}
	stops := make(chan os.Signal, 1)
	signal.Notify(stops, syscall.SIGINT, syscall.SIGTERM, syscall.SIGHUP)
	defer signal.Stop(stops)
	if err := stty("-echo"); err != nil {
		return "", errors.New("this terminal does not hide what is typed; pipe the key in instead")
	}
	defer func() { _ = stty("echo"); fmt.Fprintln(os.Stderr) }()
	fmt.Fprint(os.Stderr, ask)
	type line struct {
		text string
		err  error
	}
	read := make(chan line, 1)
	go func() { text, err := readLine(os.Stdin); read <- line{text, err} }()
	select {
	case got := <-read:
		return got.text, got.err
	case <-stops:
		return "", errors.New("stopped; nothing was sent")
	}
}

// readLine reads to the first newline and no byte further.
func readLine(from io.Reader) (string, error) {
	var text []byte
	one := make([]byte, 1)
	for {
		n, err := from.Read(one)
		if n == 1 && one[0] == '\n' {
			return string(text), nil
		}
		text = append(text, one[:n]...)
		if errors.Is(err, io.EOF) {
			return string(text), nil
		}
		if err != nil {
			return "", err
		}
	}
}
