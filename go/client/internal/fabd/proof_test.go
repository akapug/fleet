package fabd

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestBindLocalIdentityPrecedence(t *testing.T) {
	for _, k := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_CLIENT_ROOT", "FABD_PROJECT", "FABD_REPO"} {
		t.Setenv(k, "")
	}
	root := t.TempDir()
	write := func(conf map[string]any) {
		t.Helper()
		data, err := json.Marshal(conf)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), data, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	conf := map[string]any{"socket": "conf.sock", "identity": "id", "project": "p", "repo": "r"}
	write(conf)
	t.Setenv("FABD_CLIENT_ROOT", root)
	b, err := Bind("")
	if err != nil || b.Identity != filepath.Join(root, "id") || b.Token != nil || b.Gateway != nil || b.Project != "p" || b.Repo != "r" {
		t.Fatalf("relative local binding: binding=%+v err=%v", b, err)
	}
	absolute := filepath.Join(t.TempDir(), "identity")
	conf["identity"] = absolute
	write(conf)
	t.Setenv("FABD_SOCKET", "env.sock")
	t.Setenv("FABD_PROJECT", "env-project")
	t.Setenv("FABD_REPO", "env-repo")
	b, err = Bind(root)
	if err != nil || b.Identity != absolute || b.Socket != "env.sock" || b.Project != "env-project" || b.Repo != "env-repo" {
		t.Fatalf("absolute/env binding: binding=%+v err=%v", b, err)
	}
	if err := os.WriteFile(filepath.Join(root, "token"), []byte("synthetic-token\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	conf["token_file"] = "token"
	write(conf)
	b, err = Bind(root)
	if err != nil || b.Identity != "" || b.Token == nil || *b.Token != "synthetic-token" {
		t.Fatalf("file token must win over identity: err=%v", err)
	}
	t.Setenv("FABD_TOKEN_FILE", "missing-token")
	if _, err := Bind(root); err == nil {
		t.Fatal("unreadable explicit token silently fell back to a key")
	}
}

func TestBindGatewayStillWinsWithoutSocket(t *testing.T) {
	for _, k := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_CLIENT_ROOT", "FABD_PROJECT", "FABD_REPO"} {
		t.Setenv(k, "")
	}
	root := t.TempDir()
	conf := `{"identity":"local-key","gateway":{"host":"host","port":22,"user":"user","identity":"gateway-key","known_hosts":"hosts"}}`
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), []byte(conf), 0o600); err != nil {
		t.Fatal(err)
	}
	b, err := Bind(root)
	if err != nil || b.Gateway == nil || b.Identity != "" || b.Token != nil || b.Gateway.Identity != filepath.Join(root, "gateway-key") {
		t.Fatalf("gateway precedence: binding=%+v err=%v", b, err)
	}
}

func TestProvedRequestDoesNotMutateOrUseFleetdAuth(t *testing.T) {
	fields := map[string]any{"project": "p", "repo": "r"}
	request := proto.Request{Op: "job.list", Fields: fields}
	proof := &socketProof{PublicKey: "public", Signature: "signature"}
	body, err := json.Marshal(provedRequest{Request: request, Auth: proof})
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(body, &doc); err != nil {
		t.Fatal(err)
	}
	want := map[string]any{"op": "job.list", "project": "p", "repo": "r",
		"auth": map[string]any{"public_key": "public", "signature": "signature"}}
	if !reflect.DeepEqual(doc, want) || request.Auth != nil || len(fields) != 2 {
		t.Fatalf("wrong proof frame or mutated request: %s", body)
	}
	fields["auth"] = "caller override"
	if _, err := json.Marshal(provedRequest{Request: request, Auth: proof}); err == nil {
		t.Fatal("protocol-owned auth accepted through Fields")
	}
}

func TestProofMissingChallengeFailsBeforeKeyAccess(t *testing.T) {
	for _, ack := range []map[string]any{
		{}, {"domain_id": "d"}, {"challenge": "c"},
		{"domain_id": "d", "challenge": 1}, {"domain_id": "d", "challenge": "bad\x00challenge"},
	} {
		_, err := prove("must-not-read", ack, time.Second)
		var ref *Refused
		if !errors.As(err, &ref) || ref.Code != "UNAUTHENTICATED" {
			t.Fatalf("missing/invalid challenge must explicitly refuse: %v", err)
		}
		if ref.Detail != "local key proof needs domain_id and challenge in hello" {
			t.Fatalf("challenge not checked first: %v", err)
		}
	}
}
