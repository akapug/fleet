package sock

import (
	"encoding/json"
	"fmt"
	"io"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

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
		// A page arrives on its own connection, so its bytes are counted here: the answer of a list is all of it,
		// whatever connection each page came on (Answered).
		c.answered += next.answered
		next.Close()
	}
}
