package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
	"strings"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

const (
	agreementUsage        = "usage: fab agreement publish --file FILE [--client-root DIR] [--project P] [--fabd-repo R]"
	agreementFormat       = "fab: agreement publish expects a JSON file {\"record\": \"<record text>\", \"signature\": \"<SSHSIG over the record text>\"}"
	maxAgreementFileBytes = 1 << 20
)

func readAgreementFile(path string) ([]byte, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	body, err := io.ReadAll(io.LimitReader(f, maxAgreementFileBytes+1))
	if err != nil {
		return nil, err
	}
	if int64(len(body)) > maxAgreementFileBytes {
		return nil, fmt.Errorf("fab: %s exceeds maximum size (%d bytes)", path, maxAgreementFileBytes)
	}
	return body, nil
}

// cmdAgreement is `fab agreement publish --file FILE` (gen3 client/cmd/fabc/land.go cmdAgreement):
// forwards the signed {"record", "signature"} document verbatim to fabd's agreement.publish op.
func cmdAgreement(args []string) int {
	if len(args) == 0 {
		fmt.Fprintln(os.Stderr, agreementUsage)
		return 1
	}
	if isHelpWord(args[0]) {
		fmt.Println(agreementUsage)
		return 0
	}
	if args[0] != "publish" {
		fmt.Fprintln(os.Stderr, agreementUsage)
		return 1
	}
	var clientRoot, filePath, project, repoID string
	if done, code := parseCLIFlags(args[1:], cliFlagSpec{
		usage:        agreementUsage,
		unknownUsage: true,
		strs: map[string]*string{
			"--client-root": &clientRoot,
			"--file":        &filePath,
			"--project":     &project,
			"--fabd-repo":   &repoID,
			"--repo-id":     &repoID,
		},
	}); done {
		return code
	}
	if filePath == "" {
		fmt.Fprintln(os.Stderr, agreementUsage)
		return 1
	}
	body, err := readAgreementFile(filePath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n%s\n", err, agreementFormat)
		return 1
	}
	var doc struct {
		Record    string `json:"record"`
		Signature string `json:"signature"`
	}
	if err := json.Unmarshal(body, &doc); err != nil {
		fmt.Fprintf(os.Stderr, "fab: %s is not a signed record: %v\n%s\n", filePath, err, agreementFormat)
		return 1
	}
	if strings.TrimSpace(doc.Record) == "" || strings.TrimSpace(doc.Signature) == "" {
		fmt.Fprintf(os.Stderr, "fab: %s lacks a non-empty \"record\" or \"signature\"\n%s\n", filePath, agreementFormat)
		return 1
	}
	b, err := fabclient.Bind(clientRoot)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%v\n", err)
		return 1
	}
	if project == "" {
		project = b.Project
	}
	if repoID == "" {
		repoID = b.Repo
	}
	reply, err := fabclient.CallRetrying(b, fabclient.Request{
		Op: "agreement.publish",
		Fields: map[string]any{
			"project":   project,
			"repo":      repoID,
			"record":    doc.Record,
			"signature": doc.Signature,
		},
	}, "")
	if err != nil {
		return exitForErr(err)
	}
	return printJSON(map[string]any{
		"state":         reply["state"],
		"tip":           reply["tip"],
		"agreement_ref": reply["agreement_ref"],
		"replayed":      reply["replayed"],
	})
}
