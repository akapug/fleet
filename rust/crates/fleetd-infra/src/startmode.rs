
/// The words setting: what an agent in `dontAsk` may do, `TOOL` for every agent and `<seat or project>=TOOL` for one.
pub const TOOLS_KEY: &str = "seat.dont_ask_tools";
/// The words setting: web origins a project's isolated `project-pages` browser server may open (`<project>=<origin>`).
pub const PROJECT_PAGES_KEY: &str = "seats.project_pages";
/// The projected MCP server name bound to a project's own pages.
pub const PROJECT_PAGES_SERVER: &str = "project-pages";
/// The explicit Playwright MCP tool rules added in `dontAsk` when the seat's project has [`PROJECT_PAGES_KEY`] entries.
/// Deliberately omits `browser_run_code_unsafe` (RCE in the server process), `browser_file_upload`, `browser_drop`,
/// `browser_evaluate`, `browser_network_request`, and any wildcard `*` so new tools added by `@latest` are never auto-allowed.
pub const PROJECT_PAGES_TOOLS: [&str; 19] = [
    "mcp__project-pages__browser_navigate",
    "mcp__project-pages__browser_navigate_back",
    "mcp__project-pages__browser_snapshot",
    "mcp__project-pages__browser_take_screenshot",
    "mcp__project-pages__browser_click",
    "mcp__project-pages__browser_type",
    "mcp__project-pages__browser_fill_form",
    "mcp__project-pages__browser_select_option",
    "mcp__project-pages__browser_press_key",
    "mcp__project-pages__browser_hover",
    "mcp__project-pages__browser_drag",
    "mcp__project-pages__browser_wait_for",
    "mcp__project-pages__browser_find",
    "mcp__project-pages__browser_resize",
    "mcp__project-pages__browser_tabs",
    "mcp__project-pages__browser_handle_dialog",
    "mcp__project-pages__browser_console_messages",
    "mcp__project-pages__browser_network_requests",
    "mcp__project-pages__browser_close",
];
/// The one mode Claude Code shows its warning page for.
pub const BYPASS: &str = "bypassPermissions";
/// The mode that has no page and no question: what no rule allows is refused.
pub const DONT_ASK: &str = "dontAsk";
/// The trait value that leaves the mode to `seat.launch_permission_mode`.
pub const FLEET: &str = "fleet";
/// The values of the trait `permission`: [`FLEET`], then each mode, the least free first.
pub const WORDS: [&str; 7] = [FLEET, "plan", "manual", "acceptEdits", DONT_ASK, "auto", BYPASS];

/// How much `mode` lets an agent do unasked, as a rank. A word not listed is Claude Code's `default`, which is `manual`.
pub fn freedom(mode: &str) -> usize {
    WORDS.iter().position(|w| *w == mode).unwrap_or(2)
}

/// A word of [`TOOLS_KEY`] as (whom it names, the tool rule). An `=` inside the rule's brackets is the rule's own.
fn split(word: &str) -> (Option<&str>, &str) {
    match word.split_once('=') {
        Some((who, tool)) if !who.contains('(') => (Some(who.trim()), tool.trim()),
        _ => (None, word.trim()),
    }
}

/// Why `word` is no word of [`TOOLS_KEY`], or None. One rule a word: Claude Code splits its list at each comma and space
/// outside brackets, so `Read,Bash` or `Bash(a) Bash (b)` would carry a bare Bash past a check of the whole word.
pub fn word_error(word: &str) -> Option<String> {
    let (who, tool) = split(word);
    if let Some(who) = who.filter(|w| !crate::seat_name::valid_name(w)) {
        return Some(format!("{who:?} is no seat or project name"));
    }
    let (name, inner) = match tool.split_once('(') {
        Some((name, rest)) => (name, rest.strip_suffix(')')),
        None => (tool, None),
    };
    let server = name.strip_prefix("mcp__").and_then(|n| n.strip_suffix("__*"));
    let plain = name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && server.unwrap_or(name).bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !plain || server == Some("") || (tool.contains('(') && inner.is_none()) || inner.is_some_and(|i| i.contains(['(', ')']) || i.chars().any(char::is_control)) {
        return Some(format!("{tool:?} is no single tool rule (`Read`, `Bash(git log *)`)"));
    }
    // Monitor runs a shell command too; one that a Bash rule allows needs no rule of its own.
    let shell = ["bash", "powershell", "monitor"].contains(&name.to_ascii_lowercase().as_str());
    (shell && inner.is_none_or(|i| i.chars().all(|c| matches!(c, '*' | ':' | ' '))))
        .then(|| format!("{tool:?} allows every command; name the commands (`Bash(git log *)`)"))
}

/// The tool rules of `words` for this seat of this project, each once; a word for it that is none refuses by name.
pub fn tools_for(words: &[String], seat: &str, project: Option<&str>) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        let (who, tool) = split(word);
        if who.is_some_and(|w| w != seat && Some(w) != project) || out.iter().any(|t| t == tool) { continue; }
        if let Some(why) = word_error(word) { return Err(format!("{TOOLS_KEY} word {word:?}: {why}")); }
        out.push(tool.to_owned());
    }
    Ok(out)
}

/// Why `word` is no word of [`PROJECT_PAGES_KEY`], or None. Shape: `<project>=http(s)://<host>[:<port|*>]`, with no
/// `*` wildcard in the host (`:*` wildcard port is accepted on non-IPv6 hosts, matching Playwright MCP's `originOrHostGlob`).
pub fn project_page_error(word: &str) -> Option<String> {
    let Some((proj, origin)) = word.split_once('=') else {
        return Some("word must be `<project>=<origin>` (e.g. shop=http://localhost:3000)".to_owned());
    };
    if !crate::seat_name::valid_name(proj) {
        return Some(format!("{proj:?} is no project name"));
    }
    let Some(rest) = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")) else {
        return Some(format!("{origin:?} must start with `http://` or `https://`"));
    };
    if rest.is_empty() || rest.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'/' | b'?' | b'#' | b'@' | b';')) {
        return Some(format!("{origin:?} is not a bare origin (`http(s)://host[:port]`)"));
    }
    let port_ok = |p: &str, wildcard_ok: bool| -> bool {
        (wildcard_ok && p == "*") || (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0))
    };
    if let Some(after_open) = rest.strip_prefix('[') {
        let Some((addr, tail)) = after_open.split_once(']') else {
            return Some(format!("{origin:?} has an unclosed IPv6 host"));
        };
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return Some(format!("{origin:?} has an invalid IPv6 host"));
        }
        if !tail.is_empty() && tail.strip_prefix(':').is_none_or(|p| !port_ok(p, false)) {
            return Some(format!("{origin:?} has an invalid port (numeric 1..65535 for IPv6)"));
        }
        return None;
    }
    let (host, port) = match rest.split_once(':') { Some((h, p)) => (h, Some(p)), None => (rest, None) };
    if host.contains('*') {
        return Some(format!("{origin:?} has a `*` wildcard in its host"));
    }
    let host_ok = !host.is_empty()
        && !host.starts_with('.') && !host.ends_with('.') && !host.starts_with('-') && !host.ends_with('-') && !host.contains("..")
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    if !host_ok {
        return Some(format!("{origin:?} has an invalid host"));
    }
    if port.is_some_and(|p| !port_ok(p, true)) {
        return Some(format!("{origin:?} has an invalid port (use 1..65535 or `*`)"));
    }
    None
}

/// The deduplicated origins of [`PROJECT_PAGES_KEY`] for `project`; any malformed word refuses by name.
pub fn project_pages_for(words: &[String], project: Option<&str>) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for word in words {
        if let Some(why) = project_page_error(word) {
            return Err(format!("{PROJECT_PAGES_KEY} word {word:?}: {why}"));
        }
        let Some((proj, origin)) = word.split_once('=') else { continue; };
        if Some(proj) == project && !out.iter().any(|o| o == origin) {
            out.push(origin.to_owned());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: refusal: a word that opens the whole shell to an agent nobody asks for a yes
    #[test]
    fn no_word_carries_a_bare_shell_and_a_seats_words_reach_it_alone() {
        for good in ["Read", "Bash(git log *)", "shop=Bash(make test *)", "Bash(env A=1 make)", "mcp__docs__*", "s-1=mcp__docs__find"] {
            assert_eq!(word_error(good), None, "{good}");
        }
        for bad in ["Bash", "Bash()", "Bash(*)", "Bash(:*)", "shop=Bash", "shop=Bash( * )", "bash", "Monitor", "Read,Bash", "Read Bash", "Bash(a) Bash (b)",
            "Bash(a),Bash", "Bash(a", "*", "mcp__*", "", "shop=", "--invalid-name", "shop=--invalid-name", "a b=Read", "=Read"] {
            assert!(word_error(bad).is_some(), "{bad}");
        }
        let words = ["Read", "shop=Write", "s=Read", "other=Bash"].map(str::to_owned);
        assert_eq!(tools_for(&words, "s", Some("shop")).unwrap(), ["Read", "Write"]);
        assert_eq!(tools_for(&words, "x", None).unwrap(), ["Read"]);
        assert!(tools_for(&words, "other", None).is_err());
        assert!(freedom("plan") < freedom("default") && freedom(DONT_ASK) < freedom(BYPASS));
    }

    // danger: refusal: seats.project_pages must refuse missing =, missing http(s):// scheme, or * in host so no wildcard opens the whole net
    #[test]
    fn project_pages_grammar_and_project_scoping() {
        for good in ["shop=http://localhost:3000", "shop=http://localhost:*", "shop=https://app.example.com", "shop=https://127.0.0.1:8443", "shop=http://[::1]:3000"] {
            assert_eq!(project_page_error(good), None, "{good}");
        }
        for bad in ["http://localhost:3000", "shop=", "=http://localhost:3000", "shop=localhost:3000", "shop=file:///etc/passwd", "shop=ftp://a.test",
            "shop=https://*", "shop=https://*.example.com", "shop=http://a*.test:3000", "shop=http://localhost:0", "shop=http://localhost:99999",
            "shop=http://localhost:80*", "shop=http://localhost:3000/path", "shop=http://localhost:3000;https://evil.test", "shop=http://[::1]:*"] {
            assert!(project_page_error(bad).is_some(), "{bad}");
        }
        let words = ["a=http://localhost:3000", "a=https://a.test", "a=http://localhost:3000", "b=https://b.test"].map(str::to_owned);
        assert_eq!(project_pages_for(&words, Some("a")).unwrap(), ["http://localhost:3000", "https://a.test"]);
        assert!(project_pages_for(&words, Some("c")).unwrap().is_empty());
        assert!(project_pages_for(&words, None).unwrap().is_empty());
        assert!(project_pages_for(&["a=https://*.test".to_owned()], Some("b")).is_err());
    }
}
