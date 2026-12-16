package main

import (
	"crypto/ed25519"
	"encoding/hex"
	"encoding/json"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/seatkey"
)

func TestLandPreparationDoesNotRoundDistinctIntegerClaimsTogether(t *testing.T) {
	key, err := seatkey.Load(writeSeatKey(t))
	if err != nil {
		t.Fatal(err)
	}
	push := `{"tip":"1111111111111111111111111111111111111111","old":null,"remote":"origin","branch":"main","seat":"actor-a","via":"plain push","at":100.25,"identity":{"seat":"actor-a"},"cost":{"modules":9007199254740993,"verdict":{"exit":0}}}`
	document := `{"v":1,"purpose":"intent","actor":{"public_key_hex":"` + key.Public + `","principal_id":"p","project_id":"project","repo_id":"repo","session_id":"session","incarnation_id":"inc","seat_id":"seat","name":"actor-a","domain_id":"domain"},"push":` + push + `}`
	prepared := func(doc, signed string) json.RawMessage {
		raw, err := json.Marshal(map[string]any{"document": json.RawMessage(doc), "sign_hex": hex.EncodeToString([]byte("fleet-land-intent/1\n" + signed))})
		if err != nil {
			t.Fatal(err)
		}
		return raw
	}
	signed, err := signPreparedLand(key, prepared(document, document), json.RawMessage(push))
	if err != nil {
		t.Fatal("unchanged nonempty intent refused:", err)
	}
	public, err := hex.DecodeString(key.Public)
	if err != nil {
		t.Fatal(err)
	}
	signature, err := hex.DecodeString(signed["signature"].(string))
	if err != nil || !ed25519.Verify(public, []byte("fleet-land-intent/1\n"+document), signature) {
		t.Fatal("signature did not verify against the exact nonempty large-integer intent:", err)
	}
	changed := strings.Replace(document, "9007199254740993", "9007199254740992", 1)
	for _, tc := range []struct {
		name, document, body, requested string
	}{
		{"changed requested integer", changed, changed, push},
		{"changed signing-body integer", document, changed, push},
		{"changed fractional claim", strings.Replace(document, "100.25", "100.2500000000000000001", 1), strings.Replace(document, "100.25", "100.2500000000000000001", 1), push},
		{"trailing request value", document, document, push + " {}"},
		{"trailing signing-body value", document, document + " {}", push},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := signPreparedLand(key, prepared(tc.document, tc.body), json.RawMessage(tc.requested)); err == nil {
				t.Fatal("changed or invalid finalized intent was signed")
			}
		})
	}
}
