package fabd

import (
	"strings"
	"testing"
)

func TestFormatSameAddressPair(t *testing.T) {
	t.Run("normalizes valid repository pairs", func(t *testing.T) {
		cases := []struct {
			name    string
			oldRepo string
			newRepo string
			want    string
		}{
			{
				name:    "mixed case host owner repo",
				oldRepo: "github.com/OldOrg/OldRepo",
				newRepo: "github.com/NewOrg/NewRepo",
				want:    "github.com/oldorg/oldrepo=github.com/neworg/newrepo",
			},
			{
				name:    "strips https scheme and .git suffix",
				oldRepo: "https://github.com/OldOrg/OldRepo.git",
				newRepo: "https://github.com/NewOrg/NewRepo.git",
				want:    "github.com/oldorg/oldrepo=github.com/neworg/newrepo",
			},
			{
				name:    "trims surrounding whitespace and trailing slash",
				oldRepo: "  https://GitHub.com/OldOrg/OldRepo/  ",
				newRepo: "  github.com/NewOrg/NewRepo.git  ",
				want:    "github.com/oldorg/oldrepo=github.com/neworg/newrepo",
			},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				got, err := FormatSameAddressPair(tc.oldRepo, tc.newRepo)
				if err != nil {
					t.Fatalf("FormatSameAddressPair(%q, %q) unexpected error: %v", tc.oldRepo, tc.newRepo, err)
				}
				if got != tc.want {
					t.Fatalf("FormatSameAddressPair(%q, %q) = %q, want %q", tc.oldRepo, tc.newRepo, got, tc.want)
				}
				parsed := sameAddressOf([]string{got})
				parts := strings.SplitN(got, "=", 2)
				if parsed.First(parts[1]) != parts[0] {
					t.Fatalf("sameAddressOf(%q).First(%q) = %q, want %q", got, parts[1], parsed.First(parts[1]), parts[0])
				}
			})
		}
	})

	t.Run("rejects invalid inputs", func(t *testing.T) {
		cases := []struct {
			name    string
			oldRepo string
			newRepo string
		}{
			{
				name:    "empty old address",
				oldRepo: "",
				newRepo: "github.com/neworg/newrepo",
			},
			{
				name:    "empty new address",
				oldRepo: "github.com/oldorg/oldrepo",
				newRepo: "",
			},
			{
				name:    "missing repo name",
				oldRepo: "github.com/oldorg",
				newRepo: "github.com/neworg/newrepo",
			},
			{
				name:    "empty host",
				oldRepo: "https:///oldorg/oldrepo",
				newRepo: "github.com/neworg/newrepo",
			},
			{
				name:    "empty owner segment",
				oldRepo: "github.com//oldrepo",
				newRepo: "github.com/neworg/newrepo",
			},
			{
				name:    "embedded credentials in old address",
				oldRepo: "https://user@example.invalid/oldorg/oldrepo",
				newRepo: "github.com/neworg/newrepo",
			},
			{
				name:    "embedded credentials in new address",
				oldRepo: "github.com/oldorg/oldrepo",
				newRepo: "https://token:secret@example.invalid/neworg/newrepo.git",
			},
			{
				name:    "identical normalized addresses",
				oldRepo: "https://github.com/SameOrg/SameRepo.git",
				newRepo: "github.com/sameorg/samerepo",
			},
		}

		for _, tc := range cases {
			t.Run(tc.name, func(t *testing.T) {
				got, err := FormatSameAddressPair(tc.oldRepo, tc.newRepo)
				if err == nil {
					t.Fatalf("FormatSameAddressPair(%q, %q) = %q, want error", tc.oldRepo, tc.newRepo, got)
				}
				if strings.TrimSpace(err.Error()) == "" {
					t.Fatalf("FormatSameAddressPair(%q, %q) returned empty error message", tc.oldRepo, tc.newRepo)
				}
			})
		}
	})
}
