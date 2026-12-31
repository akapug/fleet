package main

// A terminal can hand a seat action to the owner's page, not prove who is at
// the terminal. Only the page's existing browser-confirmed POST changes state.

import (
	"encoding/json"
	"fmt"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/commandhelp"
)

const doorUsage = "usage: fleet door\nPrints a private sign-in link for the owner's browser. Keep this link private."

func ownerSeatUsage(action string) string {
	if action == "rest" {
		return "usage: fleet seat rest SEAT --because TEXT [--until T [--wall]] [--owner-page]\n" +
			"       fleet seat rest SEAT --end [--owner-page]\n" +
			"       fleet seat rest SEAT --ends TEXT   (needs a seat key; what ends it, e.g. --ends \"when the review lands\")\n" +
			"  --wall: the seat walled; at T the wall door resumes it with a first line once its pool's meter no longer reads it spent (seats.wall_rest_resume)\n" +
			"Without a seat key, prints a link to the owner's confirmation page; nothing changes in the terminal. " +
			"--owner-page requests that page even with a seat key. Without it, a keyed caller keeps the existing seat-rest route."
	}
	return "usage: fleet seat " + action + " SEAT --owner-page\n" +
		"Prints a link to the owner's confirmation page; nothing changes in the terminal. " +
		"Without --owner-page, the existing " + action + " route is unchanged."
}

// ownerSeatPageFlag skips option values and literal words: a reason containing
// --owner-page is not a request to change routes.
func ownerSeatPageFlag(args []string) bool {
	for i := 0; i < len(args); i++ {
		name, _, joined := strings.Cut(args[i], "=")
		switch name {
		case "--":
			return false
		case "--owner-page":
			return true
		case "--because", "--until":
			if !joined {
				i++
			}
		}
	}
	return false
}

func ownerSeatHandoff(product string, args []string, table *routeTable) routeOutcome {
	if product == "fleet" && len(args) > 0 && args[0] == "door" {
		if len(args) == 2 && rootHelp(args[1:]) {
			fmt.Println(doorUsage)
			return routeOutcome{served: true}
		}
		if len(args) != 1 {
			fmt.Fprintln(os.Stderr, "usage: fleet door")
			return routeOutcome{served: true, exit: 2}
		}
		link, err := ownerDoorURL(table)
		if err != nil {
			fmt.Fprintln(os.Stderr, "fleet door: "+err.Error())
			return routeOutcome{served: true, exit: 2}
		}
		fmt.Printf("Open this private sign-in link in your browser:\n%s\n", link)
		return routeOutcome{served: true}
	}
	if product != "fleet" || len(args) < 2 || args[0] != "seat" {
		return routeOutcome{}
	}
	action := args[1]
	if action != "rest" && action != "resume" && action != "relaunch" {
		return routeOutcome{}
	}
	explicit := ownerSeatPageFlag(args[2:])
	if action == "rest" && len(args) == 3 && rootHelp(args[2:]) {
		fmt.Print(commandhelp.Render(ownerSeatUsage(action) + "\n"))
		return routeOutcome{served: true}
	}
	if !explicit && (action != "rest" || chatKeyPath("") != "") {
		return routeOutcome{}
	}
	refuse := func(why string) routeOutcome {
		fmt.Fprintf(os.Stderr, "fleet seat %s: %s; nothing changed\n", action, why)
		return routeOutcome{served: true, exit: 2}
	}
	seat, because, until, end := "", "", "", false
	literal := false
	for i := 2; i < len(args); i++ {
		word := args[i]
		if !literal {
			name, value, joined := strings.Cut(word, "=")
			switch name {
			case "--":
				literal = true
				continue
			case "--help", "-h":
				fmt.Print(commandhelp.Render(ownerSeatUsage(action) + "\n"))
				return routeOutcome{served: true}
			case "--owner-page", "--end":
				if joined || name == "--end" && action != "rest" {
					return refuse("unsupported option; " + ownerSeatUsage(action))
				}
				end = end || name == "--end"
				continue
			case "--wall":
				// The owner's page walls nothing (its Rest press reads no wall), so a wall asked here
				// would be silently dropped. Name the form that works: a seat key, whose CLI route
				// passes --wall to fleetd, where the wall door holds the seat (seats.wall_rest_resume).
				if action != "rest" {
					return refuse("unsupported option; " + ownerSeatUsage(action))
				}
				return refuse("--wall is taken by the seat-rest route, not the owner's page: run it with a seat key (fleet seat rest SEAT --because TEXT --until T --wall), which passes it to fleetd where the wall door holds the seat")
			case "--because", "--until":
				if action != "rest" {
					return refuse("unsupported option; " + ownerSeatUsage(action))
				}
				if !joined {
					if i+1 >= len(args) {
						return refuse(name + " needs a value")
					}
					i++
					value = args[i]
				}
				if name == "--because" {
					because = value
				} else {
					until = value
				}
				continue
			}
			if strings.HasPrefix(word, "-") {
				return refuse("unsupported option; " + ownerSeatUsage(action))
			}
		}
		if seat != "" {
			return refuse("name exactly one seat")
		}
		seat = word
	}
	if strings.TrimSpace(seat) == "" {
		return refuse("name a seat; " + ownerSeatUsage(action))
	}
	if action == "rest" && !end && strings.TrimSpace(because) == "" {
		return refuse("--because is required")
	}
	if end && (because != "" || until != "") {
		return refuse("--end takes neither --because nor --until")
	}
	if end {
		action = "end-rest"
	}
	query := url.Values{"seat": {seat}, "action": {action}}
	if because != "" {
		query.Set("because", because)
	}
	if until != "" {
		query.Set("until", until)
	}
	link, err := ownerSeatURL(table, query)
	if err != nil {
		advice := "; open the console's Seats page"
		if strings.Contains(err.Error(), "no console is served") {
			advice = ""
		}
		return refuse("owner page address unavailable: " + err.Error() + advice)
	}
	fmt.Printf("Nothing changed. Open this link in the owner's browser and confirm %s for %s:\n%s\n", action, seat, link)
	return routeOutcome{served: true}
}

// The published owner door belongs to the selected fleet socket's estate.
func ownerWebStatePath(table *routeTable) (string, error) {
	socket := os.Getenv("FLEETD_SOCK")
	if socket == "" {
		front, err := table.frontSocket()
		if err != nil {
			return "", err
		}
		socket = front
	}
	return filepath.Join(filepath.Dir(socket), "ownerweb.json"), nil
}

// Seat handoffs contain no token and make no HTTP request or browser launch.
func ownerSeatURL(table *routeTable, query url.Values) (string, error) {
	path, err := ownerWebStatePath(table)
	if err != nil {
		return "", err
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return "", fmt.Errorf("ownerweb.json did not read")
	}
	var address struct {
		Port             int    `json:"port"`
		Host             string `json:"host"`
		ConsoleBindError string `json:"console_bind_error"`
	}
	if json.Unmarshal(raw, &address) != nil || address.Port < 1 || address.Port > 65535 {
		return "", fmt.Errorf("ownerweb.json names no valid port")
	}
	if address.ConsoleBindError != "" {
		return "", consoleNotServed(address.ConsoleBindError)
	}
	link := url.URL{Scheme: "http", Host: net.JoinHostPort(ownerLoopbackHost(address.Host), strconv.Itoa(address.Port)), Path: "/", RawQuery: query.Encode()}
	return link.String(), nil
}

// The bootstrap token proves access to the private estate files, not which same-UID process read them.
func ownerDoorURL(table *routeTable) (string, error) {
	path, err := ownerWebStatePath(table)
	if err != nil {
		return "", err
	}
	info, err := os.Lstat(path)
	if os.IsNotExist(err) {
		return "", fmt.Errorf("there is no owner's door: with console.enabled=false fleetd opens none; else start fleetd")
	}
	if err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0o077 != 0 {
		return "", fmt.Errorf("ownerweb.json must be a private regular file; start the owner's door")
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return "", fmt.Errorf("ownerweb.json did not read")
	}
	var address struct {
		Port  int    `json:"port"`
		Host  string `json:"host"`
		Token string `json:"bootstrap_token"`
		ConsoleBindError string `json:"console_bind_error"`
	}
	if json.Unmarshal(raw, &address) != nil || address.Port < 1 || address.Port > 65535 || address.Token == "" {
		return "", fmt.Errorf("ownerweb.json has no sign-in address; restart the owner's door")
	}
	if address.ConsoleBindError != "" {
		return "", consoleNotServed(address.ConsoleBindError)
	}
	link := url.URL{Scheme: "http", Host: net.JoinHostPort(ownerLoopbackHost(address.Host), strconv.Itoa(address.Port)), Path: "/auth", RawQuery: url.Values{"token": {address.Token}}.Encode()}
	return link.String(), nil
}

// The one answer for both links to a console nobody serves. Another port cures only a taken port; any other bind
// failure (an address this host does not hold) would fail the same way on every port.
func consoleNotServed(why string) error {
	if !strings.HasSuffix(why, " is taken") {
		return fmt.Errorf("%s; no console is served. Check settings web.bind and console.port, then start fleetd again", why)
	}
	return fmt.Errorf("%s; no console is served. Change the port and start fleetd again:\nfleet settings set console.port %d --because %q",
		why, freeConsolePort(), why)
}

// A free loopback port for the settings line, the way the release walks pick one (scripts/public-release-walk).
// The kernel answers with a port nothing holds; the probe closing before the write is the same trade those walks take.
func freeConsolePort() int {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 7434
	}
	defer ln.Close()
	return ln.Addr().(*net.TCPAddr).Port
}

// Only a validated .localhost name or a loopback literal may carry a browser handoff.
func ownerLoopbackHost(host string) string {
	if host == "::1" {
		return host
	}
	if name := consoleLocalName(host); name != "" {
		return name
	}
	return "127.0.0.1"
}
