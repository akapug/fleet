package sock

import (
	"encoding/json"
	"fmt"
	"io"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// CallPaged is Call for a list route that may answer past one frame (PROTOCOL.md "Pages", fleetd/pager.py). The request
// says it follows pages; an answer that fits one page comes back as it is and nothing is written. A bigger one arrives in
// pages: each is written to out as it arrives, the next is asked for on a new connection with the same key, and what
// returns is the answer itself with its streamed member emptied (fleetd's "rest"), so the caller reads it as it reads a
// whole answer and prints nothing twice. Once a page is written a failure is no miss, since the caller must not run the
// verb elsewhere and print it again: it comes back as a refusal, page_unread, that says the output above is incomplete.
func (c *Client) CallPaged(req proto.Request, timeout time.Duration, out io.Writer) (proto.Response, error) {
	fields := make(map[string]any, len(req.Fields)+1)
	for name, value := range req.Fields {
		fields[name] = value
	}
	fields["pages"] = true
	req.Fields = fields
	resp, err := c.Call(req, timeout)
	written := false
	unread := func(why error) (proto.Response, error) {
		if !written {
			return proto.Response{}, why
		}
		return proto.Response{Error: "page_unread", Detail: "the pages above were printed and the next one did not " +
			"arrive (" + why.Error() + "): the output above is incomplete; run the command again"}, nil
	}
	for {
		if err != nil {
			return unread(err)
		}
		if !resp.OK {
			return resp, nil
		}
		var page struct {
			Page *string         `json:"page"`
			Next json.RawMessage `json:"next_cursor"`
			Rest json.RawMessage `json:"rest"`
		}
		if json.Unmarshal(resp.Data, &page) != nil || page.Page == nil || page.Next == nil {
			return resp, nil // a whole answer
		}
		if _, err := io.WriteString(out, *page.Page); err != nil {
			return unread(err)
		}
		written = true
		var cursor *string
		if err := json.Unmarshal(page.Next, &cursor); err != nil {
			return unread(fmt.Errorf("next_cursor: %w", err))
		}
		if cursor == nil {
			if len(page.Rest) == 0 {
				return unread(fmt.Errorf("the last page carried no rest of the answer"))
			}
			return proto.Response{OK: true, Data: page.Rest}, nil
		}
		next, dialErr := dial(c.path, timeout, c.key)
		if dialErr != nil {
			return unread(dialErr)
		}
		resp, err = next.Call(proto.Request{Op: "page.next", Fields: map[string]any{"cursor": *cursor}}, timeout)
		next.Close()
	}
}
