package seatkey

import (
	"bytes"
	"encoding/json"
	"errors"
	"math"
)

// The named telemetry pushtests.RUN and DECISION freeze. These are actor claims,
// never a grant or evidence that a remote accepted a push. Unknown fields still
// refuse, including inside prior counter rows (which contain only prior hashes).
//
// LAND-ROW-CAP: a land row over the canonical ledger bound (64 KiB) is now STORED
// TRUNCATED rather than refused, because the biggest lands are the ones the meter
// most needs (land/landrow.py _bounded, setting land.row.list_keep). The field it
// trims is `prior`; the count it leaves behind is `prior_of`, named here because
// this grammar is closed and a count it does not name would refuse the signature.
type landZeroRun struct {
	Case   *string `json:"case"`
	Answer *string `json:"answer"`
	Why    *string `json:"why"`
	// pushtests.unchecked preserves an earlier red in retry counters; custody._zero_run accepts this optional string.
	RedBefore landText `json:"red_before"`
}

func (z *landZeroRun) UnmarshalJSON(raw []byte) error {
	type plain landZeroRun
	var value plain
	if err := closedLandValue(raw, &value); err != nil {
		return err
	}
	if value.Case == nil || value.Answer == nil || value.Why == nil {
		return errors.New("incomplete land zero-run answer")
	}
	*z = landZeroRun(value)
	return nil
}

type landBool bool

func (b *landBool) UnmarshalJSON(raw []byte) error {
	var value bool
	if err := closedLandValue(raw, &value); err != nil {
		return err
	}
	*b = landBool(value)
	return nil
}

type landStrings []string

func (s *landStrings) UnmarshalJSON(raw []byte) error {
	var values []json.RawMessage
	if err := closedLandValue(raw, &values); err != nil {
		return err
	}
	for _, item := range values {
		var value string
		if err := closedLandValue(item, &value); err != nil {
			return err
		}
		*s = append(*s, value)
	}
	return nil
}

// Retry metadata is optional historically, but explicit values stay closed and typed.
type landText string

func (s *landText) UnmarshalJSON(raw []byte) error {
	var value string
	if err := closedLandValue(raw, &value); err != nil {
		return err
	}
	*s = landText(value)
	return nil
}

type landRerunBy map[string]int

func (r *landRerunBy) UnmarshalJSON(raw []byte) error {
	var values map[string]json.RawMessage
	if err := closedLandValue(raw, &values); err != nil {
		return err
	}
	counts := make(landRerunBy)
	for name, rawCount := range values {
		// land.pushhook.pushtests.rerun_class, including its merge fallback.
		switch name {
		case "whole", "untested", "pair", "kept red", "selector moved", "merge":
		default:
			return errors.New("unknown land rerun class")
		}
		var count int
		if err := closedLandValue(rawCount, &count); err != nil || count < 0 {
			return errors.New("invalid land rerun class count")
		}
		counts[name] = count
	}
	*r = counts
	return nil
}

type landPairScope string

func (s *landPairScope) UnmarshalJSON(raw []byte) error {
	var value string
	if err := closedLandValue(raw, &value); err != nil {
		return err
	}
	switch value {
	case "full", "edges", "off":
		*s = landPairScope(value)
		return nil
	default:
		return errors.New("invalid land pair scope")
	}
}

type landKeeperAuditsBy string

func (s *landKeeperAuditsBy) UnmarshalJSON(raw []byte) error {
	var value string
	if err := closedLandValue(raw, &value); err != nil {
		return err
	}
	switch value {
	case "keeper", "landed":
		*s = landKeeperAuditsBy(value)
		return nil
	default:
		return errors.New("invalid land keeper audit proof")
	}
}

type landKeeperCount int

func (c *landKeeperCount) UnmarshalJSON(raw []byte) error {
	var value int
	if err := closedLandValue(raw, &value); err != nil || value < 0 {
		return errors.New("invalid land keeper count")
	}
	*c = landKeeperCount(value)
	return nil
}

type landAuditSeconds float64

func (s *landAuditSeconds) UnmarshalJSON(raw []byte) error {
	var value float64
	if err := closedLandValue(raw, &value); err != nil || value < 0 || math.IsInf(value, 0) || math.IsNaN(value) {
		return errors.New("invalid land audit time")
	}
	*s = landAuditSeconds(value)
	return nil
}

type landCounter struct {
	V                       *float64           `json:"v"`
	At                      *float64           `json:"at"`
	Entry                   *string            `json:"entry"`
	Head                    *string            `json:"head"`
	Base                    *string            `json:"base"`
	Ref                     *string            `json:"ref"`
	RC                      *float64           `json:"rc"`
	Said                    *string            `json:"said"`
	Why                     *string            `json:"why"`
	RungS                   *float64           `json:"rung_s"`
	Job                     landBool           `json:"job"`
	CleanMerge              landBool           `json:"clean_merge"`
	Modules                 *float64           `json:"modules"`
	Prior                   landStrings        `json:"prior"`
	// PriorOf is the count `land/landrow.py _bounded` adds beside a capped `prior` (see LAND-ROW-CAP below).
	PriorOf                 landKeeperCount    `json:"prior_of"`
	JobIDs                  landStrings        `json:"job_ids"`
	QueueS                  *float64           `json:"queue_s"`
	RunS                    *float64           `json:"run_s"`
	Outcome                 *string            `json:"outcome"`
	StoodOn                 *string            `json:"stood_on"`
	StoodHead               *string            `json:"stood_head"`
	Rerun                   *float64           `json:"rerun"`
	Selected                *float64           `json:"selected"`
	RerunBy                 landRerunBy        `json:"rerun_by"`
	RerunMode               landText           `json:"rerun_mode"`
	Moved                   landText           `json:"moved"`
	PairScope               landPairScope      `json:"pair_scope"`
	KeeperAudits            landKeeperCount    `json:"keeper_audits"`
	KeeperAuditsBy          landKeeperAuditsBy `json:"keeper_audits_by"`
	KeeperRedRecheckSkipped landKeeperCount    `json:"keeper_red_recheck_skipped"`
	AuditCones              landKeeperCount    `json:"audit_cones"`
	AuditConeS              landAuditSeconds   `json:"audit_cone_s"`
	Reason                  *string            `json:"reason"`
	Detail                  *string            `json:"detail"`
	Native                  *string            `json:"native"`
	ZeroRun                 landZeroRun        `json:"zero_run"`
}

type landPriors []landPrior

func (p *landPriors) UnmarshalJSON(raw []byte) error {
	var values []landPrior
	if err := closedLandValue(raw, &values); err != nil {
		return err
	}
	*p = values
	return nil
}

type landPrior struct{}

func (p *landPrior) UnmarshalJSON(raw []byte) error {
	if len(raw) > 0 && raw[0] == '"' {
		var historical string
		return json.Unmarshal(raw, &historical)
	}
	var counter landCounter
	if err := closedLandValue(raw, &counter); err != nil {
		return err
	}
	return nil
}

func closedLandValue(raw []byte, into any) error {
	if len(raw) == 0 || bytes.Equal(bytes.TrimSpace(raw), []byte("null")) {
		return errors.New("missing land metadata value")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	return decoder.Decode(into)
}

type landCost struct {
	Modules *int `json:"modules"`
	// The tree-audit cone cache's skipped count, written by the all-audit-hit rung (land/pushhook/pushtests.py RUN.update;
	// land/custody.py names the same one). The module cone cache's cone_selected/cone_eligible/cone_hits/cone_s are gone
	// with that cache (task/12364), and DisallowUnknownFields refuses a row that still carries them.
	AuditConeHits landKeeperCount `json:"audit_cone_hits"`
	TestS         *float64        `json:"test_s"`
	WallS         *float64        `json:"wall_s"`
	CPUS          *float64        `json:"cpu_s"`
	Reused        json.RawMessage `json:"reused"`
	Jobs          json.RawMessage `json:"jobs"`
	FixDoor       json.RawMessage `json:"fix_door"`
	Verdict       struct {
		Exit                    *int               `json:"exit"`
		Said                    *string            `json:"said"`
		Why                     string             `json:"why"`
		Native                  string             `json:"native"`
		Entry                   string             `json:"entry"`
		Began                   float64            `json:"began"`
		Top                     string             `json:"top"`
		Head                    string             `json:"head"`
		Base                    string             `json:"base"`
		Ref                     string             `json:"ref"`
		Asked                   landBool           `json:"asked"`
		ReuseOn                 landBool           `json:"reuse_on"`
		CleanMerge              landBool           `json:"clean_merge"`
		StoodOn                 string             `json:"stood_on"`
		StoodHead               string             `json:"stood_head"`
		Rerun                   int                `json:"rerun"`
		Selected                int                `json:"selected"`
		RerunBy                 landRerunBy        `json:"rerun_by"`
		RerunMode               landText           `json:"rerun_mode"`
		Moved                   landText           `json:"moved"`
		PairScope               landPairScope      `json:"pair_scope"`
		KeeperAudits            landKeeperCount    `json:"keeper_audits"`
		KeeperAuditsBy          landKeeperAuditsBy `json:"keeper_audits_by"`
		KeeperRedRecheckSkipped landKeeperCount    `json:"keeper_red_recheck_skipped"`
		AuditCones              landKeeperCount    `json:"audit_cones"`
		AuditConeS              landAuditSeconds   `json:"audit_cone_s"`
		TreeReuse               landBool           `json:"tree_reuse"`
		Fallback                landStrings        `json:"fallback"`
		SlowLeft                landStrings        `json:"slow_left"`
		Left                    landStrings        `json:"left"`
		Misses                  landStrings        `json:"misses"`
		Prior                   landPriors         `json:"prior"`
		// PriorOf is the count `land/landrow.py _bounded` adds beside `prior` when it keeps only the first
		// `land.row.list_keep` entries: a capped row is STORED, never refused, so this closed grammar must name the count
		// or every capped land reads as an unsigned row. See LAND-ROW-CAP below.
		PriorOf landKeeperCount `json:"prior_of"`
		ZeroRun landZeroRun     `json:"zero_run"`
	} `json:"verdict"`
}

func (c landCost) valid() bool {
	if len(c.Reused) != 0 {
		var reused bool
		if closedLandValue(c.Reused, &reused) != nil {
			return false
		}
	}
	if len(c.Jobs) != 0 {
		var jobs []struct {
			Job    json.RawMessage `json:"job"`
			QueueS *float64        `json:"queue_s"`
			RunS   *float64        `json:"run_s"`
		}
		if closedLandValue(c.Jobs, &jobs) != nil {
			return false
		}
		for _, job := range jobs {
			var name *string
			if len(job.Job) == 0 || json.Unmarshal(job.Job, &name) != nil || job.QueueS == nil || job.RunS == nil ||
				*job.QueueS < 0 || *job.RunS < 0 {
				return false
			}
		}
	}
	if len(c.FixDoor) != 0 {
		var fix struct {
			RequestedIDs   landStrings `json:"requested_ids"`
			IDs            landStrings `json:"ids"`
			Gone           landStrings `json:"gone"`
			Touched        landStrings `json:"touched"`
			AuditsReported landStrings `json:"audits_reported"`
			AuditsSkipped  landStrings `json:"audits_skipped"`
			Still          landStrings `json:"still"`
			Reported       landStrings `json:"reported"`
		}
		if closedLandValue(c.FixDoor, &fix) != nil {
			return false
		}
	}
	return true
}
