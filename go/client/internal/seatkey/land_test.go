package seatkey

import (
	"crypto/ed25519"
	"encoding/hex"
	"encoding/json"
	"strings"
	"testing"
)

func landBody(t *testing.T, public string, alter func(map[string]any)) []byte {
	t.Helper()
	actor := map[string]any{"public_key_hex": public, "principal_id": "p", "project_id": "project", "repo_id": "repo",
		"session_id": "session", "incarnation_id": "inc", "seat_id": "seat", "name": "actor-a", "domain_id": "domain"}
	doc := map[string]any{"v": 1, "purpose": "intent", "actor": actor, "push": map[string]any{
		"tip": "1111111111111111111111111111111111111111", "old": nil, "seat": "actor-a", "at": 1,
		"remote": "origin", "branch": "main", "via": "plain push", "identity": map[string]any{"seat": "actor-a"},
		"cost": map[string]any{"wall_s": 1.25, "verdict": map[string]any{"exit": 0, "said": "PASS"}},
	}}
	if alter != nil {
		alter(doc)
	}
	raw, err := json.Marshal(doc)
	if err != nil {
		t.Fatal(err)
	}
	return append([]byte("fleet-land-intent/1\n"), raw...)
}

// landrow.identity always freezes `family` and adds `field_sources` when a fallback filled a hole: the signer must
// take that real grammar, or every land of every family is custody UNKNOWN.
func TestLandIntentSignsFrozenFamilyAndFieldSources(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	for name, identity := range map[string]map[string]any{
		"family only":   {"seat": "actor-a", "family": "codex"},
		"absent family": {"seat": "actor-a", "family": nil},
		"launch record": {"seat": "actor-a", "family": "codex", "field_sources": map[string]any{"model": "launch-record"}},
		"proxy config":  {"seat": "actor-a", "family": "kimi", "field_sources": map[string]any{"provider": "proxy-config", "model": "proxy-config", "plan": "proxy-config"}},
	} {
		t.Run(name, func(t *testing.T) {
			body := landBody(t, key.Public, func(doc map[string]any) { doc["push"].(map[string]any)["identity"] = identity })
			if _, err := key.SignLandIntent(body); err != nil {
				t.Fatal("signer refused the identity landrow.identity really freezes:", err)
			}
		})
	}
}

func TestLandIntentRejectsInvalidFrozenMetadata(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	for field, invalid := range map[string][]any{
		"family":        {"", "bad family", strings.Repeat("x", 65), true, 123, []any{}, map[string]any{}},
		"field_sources": {nil, map[string]any{"model": []any{}}, map[string]any{"model": map[string]any{}}, map[string]any{"model": nil}},
	} {
		for _, value := range invalid {
			t.Run(field, func(t *testing.T) {
				body := landBody(t, key.Public, func(doc map[string]any) {
					doc["push"].(map[string]any)["identity"].(map[string]any)[field] = value
				})
				if _, err := key.SignLandIntent(body); err == nil {
					t.Fatalf("signer accepted invalid %s=%#v", field, value)
				}
			})
		}
	}
}

func TestLandIntentIsAClosedSeparateKeyBoundPurpose(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	body := landBody(t, key.Public, nil)
	sigHex, err := key.SignLandIntent(body)
	if err != nil {
		t.Fatal(err)
	}
	sig, _ := hex.DecodeString(sigHex)
	public, _ := hex.DecodeString(key.Public)
	if !ed25519.Verify(public, body, sig) {
		t.Fatal("signed bytes do not verify")
	}
	if _, err := key.SignRow(body); err == nil {
		t.Fatal("chat accepted land bytes")
	}
	for name, bad := range map[string][]byte{
		"chat":          []byte("arc-chat-row/1\n{}"),
		"proof":         []byte("fleetd-seat-auth/1\x00domain\x00challenge"),
		"other seat":    landBody(t, "2222222222222222222222222222222222222222222222222222222222222222", nil),
		"other purpose": landBody(t, key.Public, func(doc map[string]any) { doc["purpose"] = "settled" }),
		"extra field":   landBody(t, key.Public, func(doc map[string]any) { doc["payload"] = "arbitrary" }),
		"extra cost": landBody(t, key.Public, func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"].(map[string]any)["payload"] = "arbitrary"
		}),
		"rejected": landBody(t, key.Public, func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"].(map[string]any)["verdict"] = map[string]any{"exit": 1}
		}),
		"missing final verdict": landBody(t, key.Public, func(doc map[string]any) { delete(doc["push"].(map[string]any), "cost") }),
		"seat mismatch":         landBody(t, key.Public, func(doc map[string]any) { doc["push"].(map[string]any)["seat"] = "observer-b" }),
		"empty field sources": landBody(t, key.Public, func(doc map[string]any) {
			doc["push"].(map[string]any)["identity"].(map[string]any)["field_sources"] = map[string]any{}
		}),
		"unknown field source": landBody(t, key.Public, func(doc map[string]any) {
			doc["push"].(map[string]any)["identity"].(map[string]any)["field_sources"] = map[string]any{"model": "guessed"}
		}),
		"field source for seat": landBody(t, key.Public, func(doc map[string]any) {
			doc["push"].(map[string]any)["identity"].(map[string]any)["field_sources"] = map[string]any{"seat": "proxy-config"}
		}),
		"trailing document": append(append([]byte{}, body...), []byte("{}")...),
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := key.SignLandIntent(bad); err == nil {
				t.Fatal("signer accepted invalid purpose or intent")
			}
		})
	}
}
