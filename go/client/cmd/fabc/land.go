package main

// `fab land --tip` is gone: use `fleet land enter`.
// `fab agreement publish` stays for the signed record transport.

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const landGone = "gone: use fleet land enter"

const agreementFormat = "fab: agreement publish expects a JSON file {\"record\": \"<record text>\", \"signature\": \"<SSHSIG over the record text>\"} " +
	"where the record text is a JSON object with fields v,domain,agreement_id,version,state,project,repo,tip,tree,seats,authors,room,issued_at; " +
	"example: {\"record\": \"{\\\"v\\\":1,\\\"domain\\\":\\\"meld\\\",\\\"agreement_id\\\":\\\"ag-1\\\",\\\"version\\\":1,\\\"state\\\":\\\"AGREED\\\",\\\"project\\\":\\\"P\\\",\\\"repo\\\":\\\"R\\\",\\\"tip\\\":\\\"<40-hex>\\\",\\\"tree\\\":\\\"<40-hex>\\\",\\\"seats\\\":[\\\"seat-a\\\",\\\"seat-b\\\"],\\\"authors\\\":[\\\"seat-a\\\"],\\\"room\\\":\\\"meld-x\\\",\\\"issued_at\\\":\\\"2026-11-06T00:00:00Z\\\"}\", \"signature\": \"<SSHSIG>\"}"

func landHelp() string { return landGone }

func cmdLand(_ []string) int {
	fmt.Fprintln(os.Stderr, landGone)
	return fabd.ExitRefused
}

// cmdAgreement is `fab agreement publish --file F`: the signed record fleetd's
// meld returned, as {"record":..,"signature":..}.
func cmdAgreement(argv []string) int {
	if len(argv) == 0 || argv[0] != "publish" {
		return die("usage: fab agreement publish --file FILE [--project P --fabd-repo R]")
	}
	argv = argv[1:]
	values := map[string]string{}
	var err error
	for _, name := range []string{"--client-root", "--file", "--project", "--fabd-repo", "--repo-id"} {
		var value string
		if value, _, argv, err = take(argv, name); err != nil {
			return die(err.Error())
		}
		values[name] = value
	}
	if values["--file"] == "" || len(argv) > 0 {
		return die("usage: fab agreement publish --file FILE [--project P --fabd-repo R]")
	}
	binding, err := fabd.Bind(values["--client-root"])
	if err != nil {
		return die(err.Error())
	}
	body, err := os.ReadFile(values["--file"])
	if err != nil {
		return die(err.Error() + "\n" + agreementFormat)
	}
	var doc struct {
		Record    string `json:"record"`
		Signature string `json:"signature"`
	}
	if err := json.Unmarshal(body, &doc); err != nil {
		return die("fab: " + values["--file"] + " is not a signed record: " + err.Error() + "\n" + agreementFormat)
	}
	if strings.TrimSpace(doc.Record) == "" || strings.TrimSpace(doc.Signature) == "" {
		return die("fab: " + values["--file"] + " lacks a non-empty \"record\" or \"signature\"\n" + agreementFormat)
	}
	project, repoID := values["--project"], values["--fabd-repo"]
	if repoID == "" {
		repoID = values["--repo-id"]
	}
	if project == "" {
		project = binding.Project
	}
	if repoID == "" {
		repoID = binding.Repo
	}
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "agreement.publish", Fields: map[string]any{
		"project": project, "repo": repoID, "record": doc.Record, "signature": doc.Signature,
	}}, "")
	if err != nil {
		return classifyJobErr(err)
	}
	dumpCompact(map[string]any{"state": reply["state"], "tip": reply["tip"], "agreement_ref": reply["agreement_ref"], "replayed": reply["replayed"]})
	return 0
}
