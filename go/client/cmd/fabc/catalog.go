package main

// The catalog's two pure overlay checks, moved from fab/lanesuite.py and
// fab/landqueue.py. These validate input, never change a setting or a grant.
import (
	_ "embed"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"regexp"
	"sort"
	"strings"
)

const catalogUsage = "usage: fab catalog check-section <lane_suite|wip_cap> [--json] (section object as JSON on stdin)\n"

var catalogHost = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$`)

//go:embed catalog-policy.json
var catalogPolicy []byte

func catalogErrors(section string, body any) []string {
	fields, ok := body.(map[string]any)
	if !ok {
		return []string{section + " is not an object"}
	}
	var policy map[string]map[string][2]int
	if err := json.Unmarshal(catalogPolicy, &policy); err != nil {
		panic(err)
	}
	bounds := policy[section]
	keys, accepted := []string{}, []string{}
	for key := range fields {
		keys = append(keys, key)
	}
	for key := range bounds {
		accepted = append(accepted, key)
	}
	if section == "lane_suite" {
		accepted = append(accepted, "required", "hosts")
	}
	sort.Strings(keys)
	sort.Strings(accepted)
	out := []string{}
	for _, key := range keys {
		value := fields[key]
		switch {
		case section == "lane_suite" && key == "required":
			if _, ok := value.(bool); !ok {
				out = append(out, fmt.Sprintf("lane_suite.required = %s is not true or false", catalogRepr(value)))
			}
		case section == "lane_suite" && key == "hosts":
			hosts, ok := value.([]any)
			for _, host := range hosts {
				name, valid := host.(string)
				ok = ok && valid && catalogHost.MatchString(name)
			}
			if !ok {
				out = append(out, fmt.Sprintf("lane_suite.hosts = %s is not a list of plain host names", catalogRepr(value)))
			}
		default:
			limits, known := bounds[key]
			number, numeric := value.(json.Number)
			integer, err := number.Int64()
			if !known {
				out = append(out, fmt.Sprintf("%s.%s is not an overlay key (accepted: %s)", section, key, strings.Join(accepted, ", ")))
			} else if !numeric || err != nil || integer < int64(limits[0]) || integer > int64(limits[1]) {
				wording := "is outside its bounds %d..%d"
				if section == "wip_cap" {
					wording = "is not an integer in %d..%d"
				}
				out = append(out, fmt.Sprintf("%s.%s = %s "+wording, section, key, catalogRepr(value), limits[0], limits[1]))
			}
		}
	}
	return out
}

func catalogRepr(v any) string {
	switch v := v.(type) {
	case nil:
		return "None"
	case bool:
		if v {
			return "True"
		}
		return "False"
	case string:
		return fmt.Sprintf("'%s'", strings.ReplaceAll(v, "'", `\'`))
	case []any:
		words := []string{}
		for _, item := range v {
			words = append(words, catalogRepr(item))
		}
		return "[" + strings.Join(words, ", ") + "]"
	default:
		raw, _ := json.Marshal(v)
		return string(raw)
	}
}

func cmdCatalog(argv []string) int {
	if len(argv) < 2 || argv[0] != "check-section" || (argv[1] != "lane_suite" && argv[1] != "wip_cap") || len(argv) > 3 || len(argv) == 3 && argv[2] != "--json" {
		return die(strings.TrimSpace(catalogUsage))
	}
	decoder := json.NewDecoder(os.Stdin)
	decoder.UseNumber()
	var body any
	if err := decoder.Decode(&body); err != nil {
		return die("fab catalog check-section: stdin is no JSON (" + err.Error() + ")")
	}
	var extra any
	if err := decoder.Decode(&extra); err != io.EOF {
		return die("fab catalog check-section: stdin is no JSON (trailing content)")
	}
	errors := catalogErrors(argv[1], body)
	if len(argv) == 3 {
		raw, _ := json.Marshal(map[string]any{"errors": errors})
		fmt.Println(string(raw))
	} else if len(errors) == 0 {
		fmt.Println("fab catalog: " + argv[1] + " validates")
	} else {
		for _, why := range errors {
			fmt.Println(why)
		}
	}
	return 0
}
