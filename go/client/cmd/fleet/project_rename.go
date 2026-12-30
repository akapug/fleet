package main

import (
	"errors"
	"fmt"
	"os"
	"slices"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const renameAtFabUsage = "usage: fleet projects rename OLD NEW --at-fab [--apply]"

func renameAtFab(release string, args []string) int {
	apply := slices.Contains(args, "--apply")
	words := slices.DeleteFunc(slices.Clone(args), func(w string) bool { return w == "--apply" || w == "--at-fab" })
	if len(words) != 2 || !slices.Contains(args, "--at-fab") || !fabd.IsValidProjectAtom(words[0]) || !fabd.IsValidProjectAtom(words[1]) {
		fmt.Fprintln(os.Stderr, renameAtFabUsage)
		return 2
	}
	was, name := words[0], words[1]
	if !apply {
		fmt.Printf("would ask fabd to rename the project %s to %s: its id, grants and jobs stay, and %s goes on answering; --apply asks\n", was, name, was)
		return 0
	}
	root := os.Getenv("FABD_CLIENT_ROOT")
	if root == "" {
		root = settingsRoot(release)
	}
	binding, err := fabd.Bind(root)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleet projects rename: this call binds no fabd (%v); nothing was sent\n", err)
		return fabd.ExitRefused
	}
	reply, err := fabd.Call(binding, proto.Request{Op: "project.rename", Fields: map[string]any{"project": was, "name": name}}, "", fabd.OnboardTimeout)
	var refused *fabd.Refused
	var already *fabd.Unchanged
	var gone *fabd.Unreachable
	switch {
	case errors.As(err, &already):
		fmt.Println(already.Line)
	case errors.As(err, &refused):
		fmt.Fprintf(os.Stderr, "fleet projects rename: fabd REFUSED %v; nothing changed\n", refused)
		return fabd.ExitRefused
	case errors.As(err, &gone) && !gone.Unsent:
		fmt.Fprintf(os.Stderr, "fleet projects rename: no answer from fabd (%s); whether it renamed is UNKNOWN: ask again, a second ask changes nothing\n", gone.Msg)
		return fabd.ExitUnknown
	case err != nil:
		fmt.Fprintf(os.Stderr, "fleet projects rename: fabd was not asked (%v); nothing changed\n", err)
		return fabd.ExitUnknown
	case reply["renamed"] == false:
		fmt.Printf("fabd calls the project %s already\n", name)
	default:
		fmt.Printf("fabd renamed the project %s to %s (%v)\n", was, name, reply["project"])
	}
	return 0
}
