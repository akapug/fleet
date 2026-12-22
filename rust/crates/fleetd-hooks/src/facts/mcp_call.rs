//! An MCP server's tool call, read from the call's payload: `mcp__<server>__<tool>` with the server tool's own
//! arguments in `tool_input` (Claude Code's MCP naming; `fleetd_seats::mcpuse::server_of` parses the same name).
//!
//! A server's schema is its own, so nothing here names one server:
//! - [`named_path`] is the file a call names, by any of the keys servers use for one ([`PATH_KEYS`], in that order).
//!   The rule (`rules/file_write.ts`) reads the written text and any runner body from `tool_input` itself.
//!
//! Measured on this hub's local assistant server (`tools/list` over stdio, its `pa_write help`):
//! `mcp__<server>__pa_write` takes `action` (help/create_file/edit_file/apply_patch), `path`, `content`, `old_string`,
//! `new_string`, `patch`, `grant_write_tool`, `workdir`. A `create_file` names `path` + `content`; an `edit_file`
//! `path` + `old_string` + `new_string`; an `apply_patch` `path` + `patch`. Its `pa_run` takes the code to run.

use serde_json::Value;

/// Every MCP tool's name starts with this (Claude Code's `mcp__<server>__<tool>`).
pub const PREFIX: &str = "mcp__";

/// The keys a server names a file by, most specific first: Claude's own `file_path`/`notebook_path`, then the
/// spellings MCP servers use (`path` is the local server's, the filesystem server's is `path` too, others `file`).
pub const PATH_KEYS: &[&str] = &[
    "file_path",
    "notebook_path",
    "filePath",
    "target_file",
    "filename",
    "path",
    "file",
];

/// The file an MCP call names: the first of [`PATH_KEYS`] holding a non-empty string.
pub fn named_path(input: &Value) -> Option<String> {
    PATH_KEYS.iter().find_map(|key| {
        input
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
    })
}
