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
