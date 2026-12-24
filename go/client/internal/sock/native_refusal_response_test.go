package sock

import (
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestNativeResponsePredicatesMatchCodeDetailPredicates(t *testing.T) {
	codes := []string{
		"",
		"op_not_native",
		"hook_unavailable",
		"identity_snapshot_unconfirmed",
		"identity_snapshot_stale",
		"authentication_required",
		"authentication_failed",
		"internal_error",
	}
	for code := range nativeUndecidedIdentity {
		codes = append(codes, code)
	}
	details := []string{
		"",
		"not_moved:door.store_cold",
		"front_unready:starting",
		"saturated: queue full",
		"slow: backpressure",
		"other",
	}
	for _, code := range codes {
		for _, detail := range details {
			resp := proto.Response{Error: code, Detail: detail}
			if got, want := IsNativeZeroSideEffectResponse(resp), IsNativeZeroSideEffectRefusal(code, detail); got != want {
				t.Errorf("IsNativeZeroSideEffectResponse(%q,%q)=%v, want %v", code, detail, got, want)
			}
			if got, want := IsFrontUnreadyResponse(resp), IsFrontUnready(code, detail); got != want {
				t.Errorf("IsFrontUnreadyResponse(%q,%q)=%v, want %v", code, detail, got, want)
			}
			if got, want := IsNativeDeferralResponse(resp), IsNativeDeferral(code, detail); got != want {
				t.Errorf("IsNativeDeferralResponse(%q,%q)=%v, want %v", code, detail, got, want)
			}
		}
	}
}
