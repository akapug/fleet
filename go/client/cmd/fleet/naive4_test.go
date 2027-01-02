package main

import (
	"path/filepath"
	"testing"
)

func TestParseChatReadFlagsAfterSeat(t *testing.T) {
	fields, _, _, _, _, errMsg := parseChatReadArgs([]string{"--dm", "seat-b", "--last", "3"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if fields["seat"] != "seat-b" || fields["last"] != "3" || fields["dm"] != true {
		t.Fatalf("fields = %v", fields)
	}
	fields, _, _, _, _, errMsg = parseChatReadArgs([]string{"seat-b", "--last", "3", "--full"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if fields["positional"] != "seat-b" || fields["last"] != "3" || fields["full"] != true {
		t.Fatalf("fields = %v", fields)
	}
	fields, _, _, _, _, errMsg = parseChatReadArgs([]string{"--dm=seat-c", "--limit=2"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if fields["seat"] != "seat-c" || fields["limit"] != "2" {
		t.Fatalf("fields = %v", fields)
	}
	fields, _, _, _, _, errMsg = parseChatReadArgs([]string{"--id", "abc", "--full", "--offset", "65536", "--artifact", "sha", "--reviewed-tip", "base", "--output", "recovered.txt"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if fields["id"] != "abc" || fields["full"] != true || fields["offset"] != "65536" || fields["artifact"] != "sha" || fields["reviewed-tip"] != "base" {
		t.Fatalf("fields = %v", fields)
	}
	absolute, _ := filepath.Abs("recovered.txt")
	if fields["output"] != absolute {
		t.Fatalf("output = %v, want the daemon-verified absolute path %q", fields["output"], absolute)
	}
}

func TestParseChatReadPositionalRowIDWithLeadingFlags(t *testing.T) {
	for _, tc := range []struct {
		name     string
		args     []string
		wantID   any
		wantRoom any
		wantSeat any
	}{
		{"bare row id", []string{"1a2b3c4d"}, "1a2b3c4d", nil, nil},
		{"full before row id", []string{"--full", "1a2b3c4d"}, "1a2b3c4d", nil, nil},
		{"room before row id", []string{"--room", "fleet-dev", "1a2b3c4d"}, "1a2b3c4d", "fleet-dev", nil},
		{"hex room value stays room", []string{"--room", "deadbeef"}, nil, "deadbeef", nil},
		{"dm hex stays seat", []string{"--dm", "deadbeef"}, nil, nil, "deadbeef"},
		{"row id before seat", []string{"1a2b3c4d", "--seat", "x"}, "1a2b3c4d", nil, "x"},
		{"row id before dm", []string{"1a2b3c4d", "--dm"}, "1a2b3c4d", nil, nil},
	} {
		fields, _, _, _, _, errMsg := parseChatReadArgs(tc.args)
		if errMsg != "" {
			t.Fatalf("%s: unexpected error %q", tc.name, errMsg)
		}
		if fields["id"] != tc.wantID {
			t.Fatalf("%s: id = %v, want %v (fields=%v)", tc.name, fields["id"], tc.wantID, fields)
		}
		if tc.wantID != nil && fields["positional"] != nil {
			t.Fatalf("%s: positional must be cleared when parsed as id (fields=%v)", tc.name, fields)
		}
		if fields["room"] != tc.wantRoom {
			t.Fatalf("%s: room = %v, want %v", tc.name, fields["room"], tc.wantRoom)
		}
		if fields["seat"] != tc.wantSeat {
			t.Fatalf("%s: seat = %v, want %v", tc.name, fields["seat"], tc.wantSeat)
		}
	}
}

func TestReadElsewhereRefusesMutatingChatReadFlags(t *testing.T) {
	table := &routeTable{
		Routes: map[string]string{
			"fleet chat read": routeNew,
		},
	}
	if got := table.readElsewhere("fab", []string{"chat", "read", "--room", "dev"}); got != "fleet" {
		t.Fatalf("read-only fab chat read: got %q, want fleet", got)
	}
	for _, args := range [][]string{
		{"chat", "read", "--caught-up"},
		{"chat", "read", "--deliver"},
		{"chat", "read", "--output", "/tmp/out.txt"},
		{"chat", "read", "--output=/tmp/out.txt"},
	} {
		if got := table.readElsewhere("fab", args); got != "" {
			t.Fatalf("mutating/writing %v: readElsewhere returned %q, want empty", args, got)
		}
	}
}
