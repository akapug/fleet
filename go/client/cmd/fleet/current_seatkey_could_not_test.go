package main

import (
	"crypto/ed25519"
	"encoding/hex"
	"encoding/json"
	"testing"

	"github.com/akapug/fleet/client/internal/seatkey"
)

func TestCurrentSeatkeySignLandIntentFixDoorCouldNot(t *testing.T) {
	key, err := seatkey.Load(writeSeatKey(t))
	if err != nil {
		t.Fatal(err)
	}
	makeBody := func(fixDoor map[string]any) []byte {
		t.Helper()
		doc := map[string]any{
			"v": 1, "purpose": "intent",
			"actor": map[string]any{
				"public_key_hex": key.Public, "principal_id": "p", "project_id": "project", "repo_id": "repo",
				"session_id": "session", "incarnation_id": "inc", "seat_id": "seat", "name": "actor-a", "domain_id": "domain",
			},
			"push": map[string]any{
				"tip": "1111111111111111111111111111111111111111", "old": nil, "seat": "actor-a", "at": 1,
				"remote": "origin", "branch": "main", "via": "plain push",
				"identity": map[string]any{"seat": "actor-a"},
				"cost": map[string]any{
					"wall_s":   1.25,
					"fix_door": fixDoor,
					"verdict":  map[string]any{"exit": 0, "said": "PASS"},
				},
			},
		}
		raw, err := json.Marshal(doc)
		if err != nil {
			t.Fatal(err)
		}
		return append([]byte("fleet-land-intent/1\n"), raw...)
	}

	validBody := makeBody(map[string]any{
		"requested_ids": []string{"tests.fixture.Case.test_cure"}, "ids": []string{},
		"gone": []string{}, "touched": []string{"tests.fixture"}, "audits_reported": []string{},
		"audits_skipped": []string{}, "still": []string{}, "reported": []string{},
		"could_not": []string{"tests.fixture.Case.test_unrunnable"},
	})
	signed, err := key.SignLandIntent(validBody)
	if err != nil {
		t.Fatalf("SignLandIntent refused fix_door.could_not: %v", err)
	}
	pub, _ := hex.DecodeString(key.Public)
	sig, _ := hex.DecodeString(signed)
	if !ed25519.Verify(pub, validBody, sig) {
		t.Fatal("signature did not verify over the exact signed intent bytes")
	}

	for _, badFix := range []map[string]any{
		{"could_not": []any{42}},
		{"could_not": []string{}, "unexpected": []string{}},
	} {
		if _, err := key.SignLandIntent(makeBody(badFix)); err == nil {
			t.Fatalf("SignLandIntent accepted invalid fix_door %v", badFix)
		}
	}
}
