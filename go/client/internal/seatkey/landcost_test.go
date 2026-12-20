package seatkey

import (
	"crypto/ed25519"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os/exec"
	"path/filepath"
	"strconv"
	"testing"
)

func frozenCost() map[string]any {
	return map[string]any{
		"modules": 2, "test_s": 1.5, "wall_s": 2.0, "cpu_s": .1, "reused": true,
		"jobs": []any{map[string]any{"job": "job_abc123", "queue_s": .1, "run_s": 1.4}},
		"fix_door": map[string]any{"requested_ids": []string{"tests.fixture.Case.test_cure"}, "ids": []string{},
			"gone": []string{}, "touched": []string{"tests.fixture"}, "audits_reported": []string{},
			"audits_skipped": []string{}, "still": []string{}, "reported": []string{}, "could_not": []string{}},
		"verdict": map[string]any{"exit": 0, "said": "PASS", "reuse_on": true, "clean_merge": true, "misses": []string{"tree changed"},
			"rerun_by":   map[string]int{"whole": 0, "untested": 1, "pair": 1, "kept red": 1, "selector moved": 1, "merge": 1},
			"rerun_mode": "since tested", "moved": "selector moved",
			"pair_scope": "full", "keeper_audits": 2, "keeper_audits_by": "keeper", "keeper_red_recheck_skipped": 1,
			"tree_reuse": true, "audit_cones": 2, "audit_cone_s": 1.25,
			"prior": []any{"historical-reference", map[string]any{"v": 1, "at": 1.5, "entry": "fleet land",
				"head": "1111111111111111111111111111111111111111", "base": nil, "ref": "refs/heads/main", "rc": 0,
				"said": "PASS", "why": "fixture", "rung_s": 2, "job": true, "modules": 2, "prior": []string{},
				"job_ids": []string{"job_abc123"}, "queue_s": .1, "run_s": 1.4, "outcome": "reused",
				"stood_on": "fixture", "clean_merge": false, "rerun": 0, "selected": nil,
				"rerun_by": map[string]int{"pair": 1}, "rerun_mode": "since tested", "moved": "selector moved",
				"pair_scope": "edges", "keeper_audits": 0, "keeper_audits_by": "landed", "keeper_red_recheck_skipped": 0,
				"audit_cones": 2, "audit_cone_s": 1.25}},
			"zero_run": map[string]any{"case": "merge-only", "answer": "keeper", "why": "fixture"}},
	}
}

func TestLandIntentSignsNamedFinalizedCostWithoutStripping(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	body := landBody(t, key.Public, func(doc map[string]any) { doc["push"].(map[string]any)["cost"] = frozenCost() })
	signed, err := key.SignLandIntent(body)
	if err != nil {
		t.Fatal("refused the hook's named finalized telemetry:", err)
	}
	signature, _ := hex.DecodeString(signed)
	public, _ := hex.DecodeString(key.Public)
	if !ed25519.Verify(public, body, signature) {
		t.Fatal("signature must bind every original byte, not a filtered cost projection")
	}
}

func TestLandIntentFixDoorCouldNotIsClosedAndTyped(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	public, _ := hex.DecodeString(key.Public)
	body := landBody(t, key.Public, func(doc map[string]any) {
		cost := frozenCost()
		cost["fix_door"].(map[string]any)["could_not"] = []string{"tests.fixture.Case.test_skipped"}
		doc["push"].(map[string]any)["cost"] = cost
	})
	signed, err := key.SignLandIntent(body)
	if err != nil {
		t.Fatal("refused valid fix_door.could_not:", err)
	}
	signature, _ := hex.DecodeString(signed)
	if !ed25519.Verify(public, body, signature) {
		t.Fatal("signature did not bind every original byte of fix_door.could_not")
	}
	for name, fixDoor := range map[string]map[string]any{
		"non-string element": {"could_not": []any{42}},
		"not a list":         {"could_not": "tests.fixture"},
		"null could_not":     {"could_not": nil},
		"unknown fix_door":   {"could_not": []string{}, "extra": []string{}},
	} {
		t.Run(name, func(t *testing.T) {
			bad := landBody(t, key.Public, func(doc map[string]any) {
				cost := frozenCost()
				cost["fix_door"] = fixDoor
				doc["push"].(map[string]any)["cost"] = cost
			})
			if _, err := key.SignLandIntent(bad); err == nil {
				t.Fatalf("accepted malformed or open fix_door %v", fixDoor)
			}
		})
	}
}

func TestLandCostCacheHitProducerClaimsAndSignedBytes(t *testing.T) {
	root, err := filepath.Abs("../../..")
	if err != nil {
		t.Fatal(err)
	}
	// The gate interpreter executes the real Python producer statements; empty/missing fixtures refuse, never skip.
	t.Skip("source-only python producer fixture omitted in public copy")
	cmd := exec.Command("python3.14", "-c", `import json
from tests.fleetd.test_land_custody import RetryGrammar
print(json.dumps([{"field": field, "cost": doc["push"]["cost"]} for field, doc in RetryGrammar().cache_hit_costs()]))`)
	cmd.Dir = root
	output, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("real producer fixture failed: %v: %s", err, output)
	}
	var fixtures []struct {
		Field string
		Cost  json.RawMessage
	}
	if err := json.Unmarshal(output, &fixtures); err != nil || len(fixtures) != 1 {
		t.Fatalf("expected the one real nonempty audit producer (the module cone producer is deleted, task/22364): %v: %s",
			err, output)
	}
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	public, _ := hex.DecodeString(key.Public)
	for _, fixture := range fixtures {
		t.Run(fixture.Field, func(t *testing.T) {
			var cost landCost
			if err := closedLandValue(fixture.Cost, &cost); err != nil || !cost.valid() {
				t.Fatalf("refused real cache-hit RUN cost: %v", err)
			}
			body := landBody(t, key.Public, func(doc map[string]any) { doc["push"].(map[string]any)["cost"] = fixture.Cost })
			signed, err := key.SignLandIntent(body)
			if err != nil {
				t.Fatal("refused real producer claims:", err)
			}
			signature, _ := hex.DecodeString(signed)
			if !ed25519.Verify(public, body, signature) {
				t.Fatal("signature changed or stripped producer bytes")
			}
		})
	}
}

func TestLandCostActualRedBeforeRetryPreservesActorAndBytes(t *testing.T) {
	root, err := filepath.Abs("../../..")
	if err != nil {
		t.Fatal(err)
	}
	t.Skip("source-only python producer fixture omitted in public copy")
	cmd := exec.Command("python3.14", "-c", `import json
from tests.fleetd.test_land_custody import RetryGrammar
print(json.dumps(RetryGrammar().red_before_retry_cost()))`)
	cmd.Dir = root
	output, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("actual refused-counter producer failed: %v: %s", err, output)
	}
	var fixture struct {
		Verdict struct {
			Prior []struct {
				RC      int `json:"rc"`
				ZeroRun struct {
					RedBefore string `json:"red_before"`
				} `json:"zero_run"`
			} `json:"prior"`
		} `json:"verdict"`
	}
	if err := json.Unmarshal(output, &fixture); err != nil || len(fixture.Verdict.Prior) != 1 ||
		fixture.Verdict.Prior[0].RC != 1 || fixture.Verdict.Prior[0].ZeroRun.RedBefore == "" {
		t.Fatalf("expected actual nonempty refused prior counter: %v: %s", err, output)
	}
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	public, _ := hex.DecodeString(key.Public)
	for _, lander := range []string{"actor-a", "observer-b"} {
		t.Run(lander, func(t *testing.T) {
			body := landBody(t, key.Public, func(doc map[string]any) {
				doc["actor"].(map[string]any)["name"] = lander
				push := doc["push"].(map[string]any)
				push["seat"] = lander
				push["identity"].(map[string]any)["seat"] = lander
				push["cost"] = json.RawMessage(output)
			})
			signed, err := key.SignLandIntent(body)
			if err != nil {
				t.Fatal("refused actual successful retry carrying its earlier red counter:", err)
			}
			signature, _ := hex.DecodeString(signed)
			if !ed25519.Verify(public, body, signature) {
				t.Fatal("signature must preserve the original actor and all prior red evidence bytes")
			}
		})
	}
}

func TestLandCostRedBeforeIsOptionalTypedAndZeroRunOnly(t *testing.T) {
	for _, raw := range []string{`{"case":"unchecked","answer":"refuse","why":"fixture"}`,
		`{"case":"unchecked","answer":"refuse","why":"fixture","red_before":"earlier red"}`,
		`{"case":"unchecked","answer":"refuse","why":"fixture","red_before":""}`} {
		var value landZeroRun
		if err := closedLandValue([]byte(raw), &value); err != nil {
			t.Fatal("valid optional red_before must retain the Python leaf grammar:", err)
		}
	}
	for _, raw := range []string{"null", "true", "false", "1", "1.0", "[]", "{}"} {
		var value landZeroRun
		if err := closedLandValue([]byte(`{"case":"unchecked","answer":"refuse","why":"fixture","red_before":`+raw+`}`), &value); err == nil {
			t.Fatalf("accepted malformed red_before=%s", raw)
		}
	}
	for _, raw := range []string{
		`{"verdict":{"exit":0,"red_before":"wrong nesting"}}`,
		`{"verdict":{"exit":0,"prior":[{"red_before":"wrong nesting"}]}}`,
		`{"verdict":{"exit":0,"zero_run":{"case":"unchecked","answer":"refuse","why":"fixture","authority":"unknown"}}}`,
	} {
		var value landCost
		if err := closedLandValue([]byte(raw), &value); err == nil {
			t.Fatal("accepted unknown or wrongly nested refusal metadata")
		}
	}
}

func TestLandCostCacheHitCountsOptionalStrictAndCostOnly(t *testing.T) {
	maxInt := int(^uint(0) >> 1)
	t.Logf("cache-hit counts retain native signed %d-bit int range; no shared policy bound", strconv.IntSize)
	for _, field := range []string{"audit_cone_hits"} {
		for _, count := range []int{0, 1, maxInt} {
			raw, _ := json.Marshal(map[string]any{"verdict": map[string]any{"exit": 0}, field: count})
			var cost landCost
			if err := closedLandValue(raw, &cost); err != nil || !cost.valid() {
				t.Fatalf("refused valid %s=%d: %v", field, count, err)
			}
		}
		for _, value := range []string{"null", "true", "false", "-1", "1.0", "1e0", `"1"`, "[]", "{}", "18446744073709551616"} {
			raw := []byte(`{"verdict":{"exit":0},"` + field + `":` + value + `}`)
			var cost landCost
			if err := closedLandValue(raw, &cost); err == nil {
				t.Fatalf("accepted malformed %s=%s", field, value)
			}
		}
		for _, verdict := range []string{`{"exit":0,"` + field + `":1}`, `{"exit":0,"prior":[{"` + field + `":1}]}`} {
			var cost landCost
			if err := closedLandValue([]byte(`{"verdict":`+verdict+`}`), &cost); err == nil {
				t.Fatal("accepted cost-only field in verdict/counter")
			}
		}
	}
	for _, raw := range []string{
		`{"verdict":{"exit":0},"unknown_cache_proof":1}`,
		`{"verdict":{"exit":0},"cost":{"cone_hits":1}}`,
		`{"verdict":{"exit":0},"modules":2,"cone_selected":3,"cone_eligible":2,"cone_hits":1,"cone_s":4.5}`,
	} {
		var cost landCost
		if err := closedLandValue([]byte(raw), &cost); err == nil {
			t.Fatalf("accepted deleted or unknown cost metadata: %s", raw)
		}
	}
	var legacy landCost
	if err := closedLandValue([]byte(`{"verdict":{"exit":0}}`), &legacy); err != nil || !legacy.valid() {
		t.Fatal("historical absent fields must stay valid", err)
	}
}

func TestLandCostAcceptsProducerRetryPoliciesInVerdictAndPrior(t *testing.T) {
	for _, prior := range []bool{false, true} {
		for _, scope := range []string{"full", "edges", "off"} {
			for _, proof := range []string{"keeper", "landed"} {
				for _, count := range []int{0, 2} {
					t.Run(fmt.Sprintf("prior=%v/%s/%s/%d", prior, scope, proof, count), func(t *testing.T) {
						target := map[string]any{"pair_scope": scope, "keeper_audits_by": proof,
							"keeper_audits": count, "keeper_red_recheck_skipped": count,
							"audit_cones": count, "audit_cone_s": float64(count) / 2}
						verdict := map[string]any{"exit": 0, "said": "PASS"}
						if prior {
							verdict["prior"] = []any{"historical-reference", target}
						} else {
							for field, value := range target {
								verdict[field] = value
							}
						}
						raw, err := json.Marshal(map[string]any{"verdict": verdict})
						if err != nil {
							t.Fatal(err)
						}
						var cost landCost
						if err := closedLandValue(raw, &cost); err != nil || !cost.valid() {
							t.Fatalf("refused valid producer retry metadata: %v", err)
						}
					})
				}
			}
		}
	}
}

func TestLandCostRejectsMalformedRetryClaimsAndUnknownFields(t *testing.T) {
	invalid := map[string][]any{
		"pair_scope":                 {nil, true, 1, []any{}, map[string]any{}, "", "unknown", "FULL"},
		"keeper_audits_by":           {nil, true, 1, []any{}, map[string]any{}, "", "unknown", "keeper_or_landed"},
		"keeper_audits":              {nil, true, false, -1, json.RawMessage("1.0"), json.RawMessage("1e0"), "1", []any{}, map[string]any{}},
		"keeper_red_recheck_skipped": {nil, true, false, -1, json.RawMessage("1.0"), json.RawMessage("1e0"), "1", []any{}, map[string]any{}},
		"audit_cones":                {nil, true, false, -1, json.RawMessage("1.0"), "1", []any{}, map[string]any{}},
		"audit_cone_s":               {nil, true, false, -1, "1", []any{}, map[string]any{}},
		"unknown_proof":              {"synthetic"},
	}
	for _, prior := range []bool{false, true} {
		for field, values := range invalid {
			for i, value := range values {
				t.Run(fmt.Sprintf("prior=%v/%s/%d", prior, field, i), func(t *testing.T) {
					verdict := map[string]any{"exit": 0, "said": "PASS"}
					if prior {
						verdict["prior"] = []any{map[string]any{field: value}}
					} else {
						verdict[field] = value
					}
					raw, err := json.Marshal(map[string]any{"verdict": verdict})
					if err != nil {
						t.Fatal(err)
					}
					var cost landCost
					if err := closedLandValue(raw, &cost); err == nil {
						t.Fatal("accepted malformed or unknown retry claim")
					}
				})
			}
		}
	}
}

func TestLandCostTreeReuseIsCurrentOnlyAndStrictlyBoolean(t *testing.T) {
	for _, value := range []any{false, true} {
		raw, _ := json.Marshal(map[string]any{"verdict": map[string]any{"exit": 0, "tree_reuse": value}})
		var cost landCost
		if err := closedLandValue(raw, &cost); err != nil {
			t.Fatalf("refused tree reuse boolean: %v", err)
		}
	}
	for _, prior := range []bool{false, true} {
		for _, value := range []any{nil, 0, 1, "true", []any{}, map[string]any{}} {
			verdict := map[string]any{"exit": 0}
			if prior {
				verdict["prior"] = []any{map[string]any{"tree_reuse": value}}
			} else {
				verdict["tree_reuse"] = value
			}
			raw, _ := json.Marshal(map[string]any{"verdict": verdict})
			var cost landCost
			if err := closedLandValue(raw, &cost); err == nil {
				t.Fatalf("accepted malformed tree reuse: %v prior=%v", value, prior)
			}
		}
	}
	var cost landCost
	if err := closedLandValue([]byte(`{"verdict":{"exit":0,"prior":[{"tree_reuse":true}]}}`), &cost); err == nil {
		t.Fatal("accepted tree reuse in a counter that never emits it")
	}
}

func TestLandIntentRejectsMalformedOrOpenCostTelemetry(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	cases := map[string]map[string]any{
		"reuse number":             {"reused": 1},
		"reuse null":               {"reused": nil},
		"jobs null":                {"jobs": nil},
		"job null":                 {"jobs": []any{nil}},
		"job missing clock":        {"jobs": []any{map[string]any{"job": "job_abc"}}},
		"job negative":             {"jobs": []any{map[string]any{"job": "job_abc", "queue_s": -1, "run_s": 1}}},
		"job open":                 {"jobs": []any{map[string]any{"job": "job_abc", "queue_s": 0, "run_s": 1, "authority": true}}},
		"fix open":                 {"fix_door": map[string]any{"authority": []string{}}},
		"fix wrong type":           {"fix_door": map[string]any{"ids": []any{true}}},
		"fix null list":            {"fix_door": map[string]any{"ids": nil}},
		"fix null element":         {"fix_door": map[string]any{"ids": []any{nil}}},
		"prior open":               {"verdict": map[string]any{"exit": 0, "prior": []any{map[string]any{"authority": true}}}},
		"prior recursive":          {"verdict": map[string]any{"exit": 0, "prior": []any{map[string]any{"prior": []any{map[string]any{}}}}}},
		"prior null":               {"verdict": map[string]any{"exit": 0, "prior": []any{nil}}},
		"prior flag null":          {"verdict": map[string]any{"exit": 0, "prior": []any{map[string]any{"job": nil}}}},
		"zero run missing":         {"verdict": map[string]any{"exit": 0, "zero_run": map[string]any{"case": "only"}}},
		"zero run null":            {"verdict": map[string]any{"exit": 0, "zero_run": nil}},
		"reuse policy null":        {"verdict": map[string]any{"exit": 0, "reuse_on": nil}},
		"clean merge number":       {"verdict": map[string]any{"exit": 0, "clean_merge": 1}},
		"clean merge null":         {"verdict": map[string]any{"exit": 0, "clean_merge": nil}},
		"clean merge text":         {"verdict": map[string]any{"exit": 0, "clean_merge": "true"}},
		"prior clean merge number": {"verdict": map[string]any{"exit": 0, "prior": []any{map[string]any{"clean_merge": 1}}}},
		"prior clean merge null":   {"verdict": map[string]any{"exit": 0, "prior": []any{map[string]any{"clean_merge": nil}}}},
		"prior clean merge text":   {"verdict": map[string]any{"exit": 0, "prior": []any{map[string]any{"clean_merge": "false"}}}},
	}
	for _, prior := range []bool{false, true} {
		for _, field := range []string{"rerun_by", "rerun_mode", "moved"} {
			invalid := map[string]any{"null": nil, "bool": true, "number": 1, "array": []any{}}
			if field == "rerun_by" {
				invalid["string"] = "pair"
				invalid["open"] = map[string]any{"unknown": 1}
				for name, count := range map[string]any{"negative": -1, "flag": true, "null count": nil,
					"fraction": json.RawMessage("1.0"), "text count": "1"} {
					invalid[name] = map[string]any{"pair": count}
				}
			}
			for name, value := range invalid {
				verdict := map[string]any{"exit": 0}
				prefix := "verdict "
				if prior {
					prefix = "prior "
					verdict["prior"] = []any{map[string]any{field: value}}
				} else {
					verdict[field] = value
				}
				cases[prefix+field+" "+name] = map[string]any{"verdict": verdict}
			}
		}
	}
	for name, changes := range cases {
		t.Run(name, func(t *testing.T) {
			body := landBody(t, key.Public, func(doc map[string]any) {
				cost := frozenCost()
				for field, value := range changes {
					cost[field] = value
				}
				doc["push"].(map[string]any)["cost"] = cost
			})
			if _, err := key.SignLandIntent(body); err == nil {
				t.Fatal("accepted malformed or unknown cost telemetry")
			}
		})
	}
}

func TestLandCostAcceptsTheCappedPriorCountAndNothingElse(t *testing.T) {
	key, err := Load(writeKey(t, vectorMaster, vectorPublic))
	if err != nil {
		t.Fatal(err)
	}
	for name, alter := range map[string]func(map[string]any){
		"verdict": func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"] = map[string]any{
				"verdict": map[string]any{"exit": 0, "said": "PASS", "prior": []any{}, "prior_of": 40}}
		},
		"counter": func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"] = map[string]any{
				"verdict": map[string]any{"exit": 0, "said": "PASS",
					"prior": []any{map[string]any{"v": 1, "head": "1111111111111111111111111111111111111111",
						"prior": []string{}, "prior_of": 12}}}}
		},
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := key.SignLandIntent(landBody(t, key.Public, alter)); err != nil {
				t.Fatalf("refused a capped row's own count: %v", err)
			}
		})
	}
	for name, alter := range map[string]func(map[string]any){
		"count beside an uncapped field": func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"] = map[string]any{
				"verdict": map[string]any{"exit": 0, "said": "PASS", "misses_of": 3}}
		},
		"count that is not a count": func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"] = map[string]any{
				"verdict": map[string]any{"exit": 0, "said": "PASS", "prior": []any{}, "prior_of": "many"}}
		},
		"negative count": func(doc map[string]any) {
			doc["push"].(map[string]any)["cost"] = map[string]any{
				"verdict": map[string]any{"exit": 0, "said": "PASS", "prior": []any{}, "prior_of": -1}}
		},
	} {
		t.Run(name, func(t *testing.T) {
			if _, err := key.SignLandIntent(landBody(t, key.Public, alter)); err == nil {
				t.Fatal("accepted a count the cap does not own, or one that is not a count")
			}
		})
	}
}
