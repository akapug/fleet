

use super::val::{self, Value};

/// CPython's default int-str digit limit (`sys.get_int_max_str_digits`).
pub const INT_STR_DIGITS: usize = 4300;

/// Grammar names a catalog entry's `word_grammar` may carry.
pub(crate) const GRAMMARS: [&str; 23] = [
    "capword", "family_lanes", "plan_lanes", "outward_allowed", "job_kind", "fraction", "profile", "profile_of", "rules_of", "engine_of", "role_traits", "launch_env", "launch_flags", "dont_ask_tools", "project_pages", "lend_projects", "door_b_lead_model_roof", "door_b_timed_bounds", "door_b_card_gates", "owner_turn_pass_kind", "foreign_turn_kind", "same_address", "test_by_name",
];

pub const OWNER_TURN_PASS_KINDS: [&str; 8] = [
    "cost", "file", "git", "landing", "delete", "login", "public", "money",
];

/// What a turn that somebody outside the Fleet called for may do (`hooks.foreign_turn_allows`).
pub const FOREIGN_TURN_KINDS: [&str; 9] = [
    "read", "write", "git", "test", "chat", "tasks", "fleet", "helpers", "repl",
];

const WORD_UNTIL: [&str; 2] = ["valid_until", "until"];

fn r(s: &str) -> String {
    val::repr_py(&Value::Str(s.to_string()))
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= INT_STR_DIGITS && s.bytes().all(|c| c.is_ascii_digit())
}

fn name_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn slug_ok(s: &str) -> bool {
    (1..=160).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'%' | b'/' | b'+' | b'-'))
}

fn premise_ok(val: &str) -> bool {
    let b = val.as_bytes();
    (1..=128).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn day_shaped(b: &[u8]) -> bool {
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9].iter().all(|&k| b[k].is_ascii_digit())
}

/// A strict `YYYY-MM-DD` day that exists and has a next day (`fleetd_infra::time::parse_date`; 9999-12-31 has none).
fn word_day_ok(value: &str) -> bool {
    fleetd_infra::time::parse_date(value).is_some_and(|day| day != (9999, 12, 31))
}

fn count_head(first: &str) -> Option<&str> {
    let b = first.as_bytes();
    let start = usize::from(b.first() == Some(&b'-'));
    let end = start + b[start..].iter().take_while(|c| c.is_ascii_digit()).count();
    (end > start).then(|| &first[..end])
}

fn read_capword_why(value: &str) -> Option<String> {
    let mut parts = value.split(':');
    let first = parts.next().unwrap_or("");
    let head = count_head(first);
    if head != Some(first) || head.is_some_and(|h| h.trim_start_matches('-').len() > INT_STR_DIGITS) {
        return Some(format!("the count {} does not read as a plain N", r(first)));
    }
    let mut seen: Vec<&str> = Vec::new();
    for clause in parts {
        let Some((raw, val_s)) = clause.split_once('=').filter(|(k, _)| {
            !seen.contains(if WORD_UNTIL.contains(k) { &WORD_UNTIL[0] } else { k })
        }) else {
            return Some(format!(
                "the clause {} is not one `key=value` of valid_until, until, premise",
                r(clause)
            ));
        };
        let key = if WORD_UNTIL.contains(&raw) { WORD_UNTIL[0] } else { raw };
        seen.push(key);
        if key == "premise" {
            if !premise_ok(val_s) {
                return Some(format!("the premise {} is no canonical store id", r(val_s)));
            }
        } else if !WORD_UNTIL.contains(&key) {
            return Some(format!("the clause {} is none of valid_until, until, premise", r(clause)));
        } else if !word_day_ok(val_s) {
            return Some(format!("the expiry {} is no YYYY-MM-DD calendar day", r(val_s)));
        }
    }
    None
}

fn form(grammar: &str) -> &'static str {
    match grammar {
        "capword" => "<seat-or-family>=<N>[:valid_until=YYYY-MM-DD][:premise=<store-id>]",
        "family_lanes" => "<family>=<N>[:split=<seat>/<w>+<seat>/<w>...][:basis=<slug>][:floor=<N>][:ceiling=<N>][:override=<who>][:valid_until=YYYY-MM-DD][:premise=<store-id>]",
        "outward_allowed" => "<owner>/<repo> | push:<owner>/<repo>[@<RFC3339>] | release:<owner>/<repo>#<tag>:commit=<40-hex>:sums=<64-hex>@<RFC3339> | public:<owner>/<repo>@<RFC3339>",
        "job_kind" => "<kind>={\"<column>\":<value>,...} (e.g. timed-test={\"own_cores\":1})",
        "fraction" => "<seat, @seat, family or *>=<a number above 0 and below 1> (e.g. qwen4=0.25)",
        "profile" => "<profile>:<key>=<value> (e.g. short:compaction.carry_max_pct=27)",
        "launch_env" => "<family>:<NAME>=<VALUE> or @<seat>:<NAME>=<VALUE>",
        "launch_flags" => "<seat>=<flag> (e.g. flexy=--debug-file={seat_dir}/d-{start}.log)",
        "dont_ask_tools" => "[<seat or project>=]<one tool rule> (e.g. shop=Bash(make test *))",
        "project_pages" => "<project>=http(s)://<host>[:<port|*>], no * in host (e.g. shop=http://localhost:3000)",
        "profile_of" => "<seat, @seat, family, tier or *>=<profile> (e.g. always-on=short)",
        "rules_of" => "<seat, @seat, family, tier or *>=<record id>[#<sentence>][,...] (e.g. qwen4=1b2c3d4e,5f6a7b8c#2)",
        "engine_of" => "<seat, @seat, family, tier or *>=<model>@http://<host:port>[/v1] (e.g. qwen4=qwen4-35b@http://box:8000)",
        "role_traits" => "<role>|seat:<seat>|*=<trait>:<value>[,<trait>:<value>] (e.g. guest=goal_loop:off,reviews:off)",
        "lend_projects" => "<project>=<family>:<N> (e.g. beta=gemini:2)",
        "door_b_lead_model_roof" => "<model-pattern or *>=<N> (e.g. claude-opus=4)",
        "door_b_timed_bounds" => "<seat, family or *><=N@<unix|RFC3339> | <seat, family or *>>=N@<unix|RFC3339>",
        "door_b_card_gates" => "<family>=<budget_tokens>[:<min_helper_tokens>]@http://<host:port>[/path][,...]",
        "owner_turn_pass_kind" => "one of: cost, file, git, landing, delete, login, public, money",
        "foreign_turn_kind" => "one of: read, write, git, test, chat, tasks, fleet, helpers",
        "same_address" => fleetd_infra::same_address::FORM,
        "test_by_name" => "<ending of a file>=<command with {files}>, several as a JSON list (e.g. '[\"_spec.rb=bundle exec rspec {files}\"]')",
        _ => "<family>=<N>[:basis=<slug>]",
    }
}

fn capword_why(word: &str) -> Option<String> {
    match word.split_once('=') {
        Some((name, value)) if !name.is_empty() => read_capword_why(value),
        _ => Some("the word names no seat or family (`<name>=<N>`)".to_string()),
    }
}

fn lend_projects_why(word: &str) -> Option<String> {
    let Some((project, value)) = word.split_once('=').filter(|(p, _)| name_ok(p)) else {
        return Some("the word names no project (`<project>=<family>:<N>`)".to_string());
    };
    let _ = project;
    let Some((family, count)) = value.split_once(':') else {
        return Some(format!("{} is not `<family>:<N>`", r(value)));
    };
    if !name_ok(family) {
        return Some(format!("the family {} is invalid", r(family)));
    }
    if !digits(count) {
        return Some(format!("the helper limit {} is no plain N of 0 or more", r(count)));
    }
    None
}

fn family_lanes_why(word: &str) -> Option<String> {
    let Some((_, value)) = word.split_once('=').filter(|(f, _)| name_ok(f)) else {
        return Some("the word names no family (`<family>=<N>:split=...`)".to_string());
    };
    let mut parts = value.split(':');
    let head = parts.next().unwrap_or("");
    if !digits(head) {
        return Some(format!("the budget {} is no plain N of 0 or more", r(head)));
    }
    let (mut kept, mut seats): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
    for clause in parts {
        let (key, val_s) = clause.split_once('=').unwrap_or((clause, ""));
        match key {
            "floor" | "ceiling" if !digits(val_s) => {
                return Some(format!("the {key} {} is no plain N of 0 or more", r(val_s)));
            }
            "override" | "basis" if !slug_ok(val_s) => {
                let tail = if key == "override" { " naming who set it" } else { "" };
                return Some(format!("the {key} {} is not one whitespace- and colon-free slug{tail}", r(val_s)));
            }
            "floor" | "ceiling" | "override" | "basis" => {}
            "split" => {
                for part in val_s.split('+') {
                    match part.split_once('/') {
                        Some((seat, w)) if name_ok(seat) && digits(w) => seats.push(seat),
                        _ => return Some(format!("the split part {} is not <seat>/<weight>", r(part))),
                    }
                }
            }
            "premise" | "valid_until" | "until" => kept.push(clause),
            _ => {
                return Some(format!(
                    "the clause {} is none of split, basis, floor, ceiling, override, valid_until, premise",
                    r(clause)
                ));
            }
        }
    }
    if seats.iter().enumerate().any(|(i, s)| seats[..i].contains(s)) {
        return Some("the split names a seat twice".to_string());
    }
    let tail = std::iter::once("0").chain(kept).collect::<Vec<_>>().join(":");
    read_capword_why(&tail)
}

fn plan_lanes_why(word: &str) -> Option<String> {
    match word.split_once('=') {
        Some((name, value)) if !name.trim().is_empty() => {
            let head = value.split(':').next().unwrap_or("");
            (!digits(head)).then(|| format!("the count {} is no plain N of 0 or more", r(head)))
        }
        _ => Some("the word names no family (`<family>=<N>[:basis=<slug>]`)".to_string()),
    }
}

fn repo_part_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 100
        && s.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn repo_slug_ok(s: &str) -> bool {
    s.split_once('/')
        .is_some_and(|(o, r)| !r.contains('/') && repo_part_ok(o) && repo_part_ok(r))
}

fn tag_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.contains("..")
        && s.chars().all(|c| {
            !c.is_whitespace() && !c.is_control() && !matches!(c, '#' | '@' | ':' | '\\')
        })
}

fn rfc3339_with_offset_ok(val: &str) -> bool {
    fleetd_infra::time::UtcTimestamp::parse_rfc3339(val).is_some()
}

fn outward_allowed_why(word: &str) -> Option<String> {
    let Some((act, rest)) = word.split_once(':') else {
        if word.contains('#') || word.contains('@') || !repo_slug_ok(word) {
            return Some(format!(
                "the legacy entry {} is not one bare owner/repo slug",
                r(word)
            ));
        }
        return None;
    };
    match act {
        "push" => {
            if rest.contains('#') {
                return Some(format!("push entry {} takes no #tag", r(word)));
            }
            match rest.split_once('@') {
                None => {
                    if !repo_slug_ok(rest) {
                        return Some(format!("the repository {} is not one owner/repo slug", r(rest)));
                    }
                    None
                }
                Some((slug, end)) => {
                    if !repo_slug_ok(slug) {
                        return Some(format!("the repository {} is not one owner/repo slug", r(slug)));
                    }
                    if !rfc3339_with_offset_ok(end) {
                        return Some(format!(
                            "the end {} is not an RFC3339 timestamp with offset (e.g. 2026-12-30T13:00:00Z)",
                            r(end)
                        ));
                    }
                    None
                }
            }
        }
        "public" => {
            if rest.contains('#') {
                return Some(format!("public entry {} takes no #tag", r(word)));
            }
            let Some((slug, end)) = rest.split_once('@') else {
                return Some(format!(
                    "public entry {} is missing its mandatory @RFC3339 end with offset",
                    r(word)
                ));
            };
            if !repo_slug_ok(slug) {
                return Some(format!("the repository {} is not one owner/repo slug", r(slug)));
            }
            if !rfc3339_with_offset_ok(end) {
                return Some(format!(
                    "the end {} is not an RFC3339 timestamp with offset (e.g. 2026-12-30T13:00:00Z)",
                    r(end)
                ));
            }
            None
        }
        "release" => {
            let Some((body, end)) = rest.split_once('@') else {
                return Some(format!(
                    "release entry {} is missing its mandatory @RFC3339 end with offset",
                    r(word)
                ));
            };
            let Some((slug, after_hash)) = body.split_once('#') else {
                return Some(format!(
                    "release entry {} is missing its mandatory #TAG",
                    r(word)
                ));
            };
            if !repo_slug_ok(slug) {
                return Some(format!("the repository {} is not one owner/repo slug", r(slug)));
            }
            let parts: Vec<&str> = after_hash.split(':').collect();
            if parts.len() != 3 {
                return Some(format!(
                    "release entry {} must carry #TAG:commit=<40-hex>:sums=<64-hex>@<RFC3339>",
                    r(word)
                ));
            }
            let (tag, commit_clause, sums_clause) = (parts[0], parts[1], parts[2]);
            if !tag_ok(tag) {
                return Some(format!("the release tag {} is invalid", r(tag)));
            }
            let Some(commit) = commit_clause.strip_prefix("commit=") else {
                return Some(format!(
                    "release entry {} is missing mandatory :commit=<40-hex>",
                    r(word)
                ));
            };
            if !fleetd_infra::crypto::is_lower_hex(commit, 40) {
                return Some(format!(
                    "the release commit {} is not 40 lowercase hex chars",
                    r(commit)
                ));
            }
            let Some(sums) = sums_clause.strip_prefix("sums=") else {
                return Some(format!(
                    "release entry {} is missing mandatory :sums=<64-hex>",
                    r(word)
                ));
            };
            if !fleetd_infra::crypto::is_lower_hex(sums, 64) {
                return Some(format!(
                    "the release sums {} is not 64 lowercase hex chars",
                    r(sums)
                ));
            }
            if !rfc3339_with_offset_ok(end) {
                return Some(format!(
                    "the end {} is not an RFC3339 timestamp with offset (e.g. 2026-12-30T13:00:00Z)",
                    r(end)
                ));
            }
            None
        }
        _ => Some(format!(
            "the outward act {} is none of push, release, public",
            r(act)
        )),
    }
}

pub fn word_error(grammar: &str, word: &str) -> Option<String> {
    match grammar {
        "capword" => capword_why(word),
        "family_lanes" => family_lanes_why(word),
        "outward_allowed" => outward_allowed_why(word),
        "job_kind" => fleetd_infra::work_kinds::row(word).err(),
        "fraction" => match word.split_once('=') {
            Some((who, _)) if who.trim().trim_start_matches('@').is_empty() => Some("the word names no seat or family".to_string()),
            Some((_, value)) => fleetd_infra::scoped_words::fraction(value.trim()).is_none().then(|| format!("{} is no number above 0 and below 1", r(value))),
            None => Some("the word gives no value".to_string()),
        },
        "profile" => fleetd_infra::scoped_words::profile_row(word).err(),
        "profile_of" => match word.split_once('=') {
            Some((who, name)) if !who.trim().trim_start_matches('@').is_empty() && !name.trim().is_empty() => None,
            _ => Some("the word names no seat, family or tier, or no profile".to_string()),
        },
        "rules_of" => match word.split_once('=') {
            Some((who, ids)) if !who.trim().trim_start_matches('@').is_empty() && ids.split(',').any(|id| !id.trim().is_empty()) => None,
            _ => Some("the word names no seat, family or tier, or no record".to_string()),
        },
        "engine_of" => match word.split_once('=') {
            Some((who, _)) if who.trim().trim_start_matches('@').is_empty() => Some("the word names no seat, family or tier".to_string()),
            Some((_, engine)) => fleetd_infra::scoped_words::engine(engine.trim()).is_none().then(|| format!("{} is no <model>@http://<host:port>", r(engine))),
            None => Some("the word names no engine".to_string()),
        },
        "launch_env" => (word.split_once(':').and_then(|(_, rest)| rest.split_once('=')).map(|(name, _)| name) == Some("CLAUDE_CODE_AUTO_COMPACT_WINDOW")).then(|| {
            "a seat's compaction window is set in one place: `fleet seat window <seat> <tokens>` for a seat, and for a family a row of \
             compaction.profiles (<profile>:compaction.seat_windows=<tokens>) with <family>=<profile> in compaction.profile_of".to_string()
        }),
        "role_traits" => fleetd_infra::role_traits::row_error(word),
        "launch_flags" => fleetd_infra::launchflags::word_error(word),
        "dont_ask_tools" => fleetd_infra::startmode::word_error(word),
        "project_pages" => fleetd_infra::startmode::project_page_error(word),
        "same_address" => fleetd_infra::same_address::word_error(word),
        "lend_projects" => lend_projects_why(word),
        "test_by_name" => match word.split_once('=') {
            Some((end, _)) if end.is_empty() || end.contains(char::is_whitespace) => Some(format!("{} is no ending of a file", r(end))),
            Some((_, command)) if command.contains("{files}") => None,
            Some(_) => Some("its command does not say {files}, so it cannot run the files asked".to_string()),
            None => Some("the word gives no command".to_string()),
        },
        "door_b_lead_model_roof" => door_b_lead_model_roof_why(word),
        "door_b_timed_bounds" => door_b_timed_bounds_why(word),
        "door_b_card_gates" => door_b_card_gates_why(word),
        "owner_turn_pass_kind" => (!OWNER_TURN_PASS_KINDS.contains(&word)).then(|| {
            format!(
                "the guard kind {} is not one of {}",
                r(word),
                OWNER_TURN_PASS_KINDS.join(", ")
            )
        }),
        "foreign_turn_kind" => (!FOREIGN_TURN_KINDS.contains(&word)).then(|| {
            format!("the kind {} is not one of {}", r(word), FOREIGN_TURN_KINDS.join(", "))
        }),
        _ => plan_lanes_why(word),
    }
}

fn door_b_lead_model_roof_why(word: &str) -> Option<String> {
    let Some((pat, num_s)) = word.split_once('=') else {
        return Some("the word has no `=` (`<model-pattern or *>=<N>`)".to_string());
    };
    let pat = pat.trim();
    if pat.is_empty() || pat.chars().any(char::is_whitespace) {
        return Some(format!("the model pattern {} is empty or has whitespace", r(pat)));
    }
    let num_s = num_s.trim();
    if !digits(num_s) || num_s.parse::<u64>().is_err() {
        return Some(format!("the roof {} is no plain N of 0 or more", r(num_s)));
    }
    None
}

fn door_b_timed_bounds_why(word: &str) -> Option<String> {
    let Some((expr, until_s)) = word.split_once('@') else {
        return Some("the word has no `@<valid_until>` expiry".to_string());
    };
    let until_s = until_s.trim();
    let until_ok = until_s.parse::<f64>().is_ok_and(|t| t.is_finite() && t >= 0.0)
        || fleetd_infra::time::parse_ts_epoch(until_s).is_some();
    if !until_ok {
        return Some(format!("the expiry {} is neither a unix timestamp nor an RFC-3339 stamp", r(until_s)));
    }
    let Some((target, num_s)) = expr.split_once(">=").or_else(|| expr.split_once("<=")) else {
        return Some("the word has neither `>=` (floor) nor `<=` (roof)".to_string());
    };
    let target = target.trim();
    if target.is_empty() || (target != "*" && !name_ok(target)) {
        return Some(format!("the target {} is not a seat, family, or `*`", r(target)));
    }
    let num_s = num_s.trim();
    if !digits(num_s) || num_s.parse::<u64>().is_err() {
        return Some(format!("the bound {} is no plain N of 0 or more", r(num_s)));
    }
    None
}

fn door_b_card_gates_why(word: &str) -> Option<String> {
    let Some((family, rest)) = word.split_once('=') else {
        return Some("the word has no `=` (`<family>=<budget>@<urls>`)".to_string());
    };
    let family = family.trim();
    if !name_ok(family) {
        return Some(format!("the family {} is invalid", r(family)));
    }
    let Some((budget_part, urls_part)) = rest.split_once('@') else {
        return Some("the word has no `@<url1>,<url2>...` gate list".to_string());
    };
    let (budget_s, floor_s) = match budget_part.split_once(':') {
        Some((b, f)) => (b.trim(), Some(f.trim())),
        None => (budget_part.trim(), None),
    };
    if !digits(budget_s) || budget_s.parse::<u64>().is_err() {
        return Some(format!("the token budget {} is no plain N of 0 or more", r(budget_s)));
    }
    if let Some(f) = floor_s {
        if !digits(f) || f.parse::<u64>().is_err() {
            return Some(format!("the helper token floor {} is no plain N of 0 or more", r(f)));
        }
    }
    let urls: Vec<&str> = urls_part.split(',').map(str::trim).filter(|u| !u.is_empty()).collect();
    if urls.is_empty() {
        return Some("the word lists no gate urls".to_string());
    }
    for u in urls {
        let Some(rest) = u.strip_prefix("http://") else {
            return Some(format!("the gate url {} must start with `http://`", r(u)));
        };
        let host_port = rest.split('/').next().unwrap_or("");
        if host_port.is_empty() || !host_port.contains(':') {
            return Some(format!("the gate url {} must name `<host>:<port>`", r(u)));
        }
    }
    None
}

fn instant_end(b: &[u8], at: usize) -> Option<usize> {
    let two = |i: usize| i + 2 <= b.len() && b[i].is_ascii_digit() && b[i + 1].is_ascii_digit();
    if !(at < b.len() && b[at] == b'T' && two(at + 1)) {
        return None;
    }
    let mut mins = [at + 3, 0, 0];
    let mut n_mins = 1;
    while n_mins < 3 {
        let last = mins[n_mins - 1];
        if last < b.len() && b[last] == b':' && two(last + 1) {
            mins[n_mins] = last + 3;
            n_mins += 1;
        } else {
            break;
        }
    }
    let ends_ok = |i: usize| i == b.len() || b[i] == b':';
    for &m in mins[..n_mins].iter().rev() {
        let frac = (m < b.len() && b[m] == b'.')
            .then(|| b[m + 1..].iter().take_while(|c| c.is_ascii_digit()).count())
            .filter(|&n| n > 0)
            .map(|n| m + 1 + n);
        for f in frac.into_iter().chain(std::iter::once(m)) {
            let z = if f < b.len() && b[f] == b'Z' {
                [Some(f + 1), None, None, Some(f)]
            } else if f < b.len() && matches!(b[f], b'+' | b'-') && two(f + 1) {
                let h = f + 3;
                [
                    (h < b.len() && b[h] == b':' && two(h + 1)).then_some(h + 3),
                    two(h).then_some(h + 2),
                    Some(h),
                    Some(f),
                ]
            } else {
                [Some(f), None, None, None]
            };
            if let Some(end) = z.into_iter().flatten().find(|&i| ends_ok(i)) {
                return Some(end);
            }
        }
    }
    None
}

fn as_day(word: &str) -> Option<String> {
    let b = word.as_bytes();
    let (mut out, mut i, mut changed) = (String::new(), 0usize, false);
    while i < b.len() {
        if i == 0 || b[i - 1] == b':' {
            for head in ["valid_until=", "until="] {
                let day_at = i + head.len();
                if let Some(end) = (word[i..].starts_with(head)
                    && day_at + 10 <= b.len()
                    && day_shaped(&b[day_at..day_at + 10]))
                    .then(|| instant_end(b, day_at + 10))
                    .flatten()
                {
                    out.push_str(head);
                    out.push_str(&word[day_at..day_at + 10]);
                    i = end;
                    changed = true;
                    break;
                }
            }
        }
        if i >= b.len() {
            break;
        }
        let ch = word[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    changed.then_some(out)
}

pub fn refused_word(grammar: &str, word: &str) -> Option<String> {
    let why = word_error(grammar, word)?;
    let mut said = format!("{}: {why}; accepted: {}", r(word), form(grammar));
    if let Some(fixed) = as_day(word).filter(|f| word_error(grammar, f).is_none()) {
        said.push_str(&format!(
            "; as a day it reads: {fixed} (an instant rides --until <ISO instant>, which reverts the whole value)"
        ));
    }
    Some(said)
}

pub fn refusal(key: &str, entry: Option<&Value>, old: &Value, new: &Value) -> Option<String> {
    let grammar = entry?.get("word_grammar")?.as_str()?;
    let Value::Array(items) = new else { return None };
    let texts = |v: Option<&Value>| -> Vec<String> {
        match v {
            Some(Value::Array(xs)) => xs.iter().map(val::str_py).collect(),
            _ => Vec::new(),
        }
    };
    let standing = texts(Some(old));
    let sentinels = texts(entry.and_then(|e| e.get("default")));
    let bad: Vec<String> = items
        .iter()
        .map(val::str_py)
        .filter(|w| !standing.contains(w) && !sentinels.contains(w))
        .filter_map(|w| refused_word(grammar, &w))
        .collect();
    if bad.is_empty() {
        return None;
    }
    let noun = if bad.len() == 1 { "this word" } else { "these words" };
    Some(format!("{key}'s reader would read {noun} malformed: {}", bad.join("; ")))
}

#[cfg(test)]
mod launch_env {
    // danger: refusal: a word that stands must not lock the whole list, and a new one gets the way on.
    #[test]
    fn a_new_window_word_is_refused_with_the_way_on_and_a_standing_one_is_left() {
        let entry = super::val::loads_strict(r#"{"word_grammar":"launch_env"}"#).unwrap();
        let old = "zai:CLAUDE_CODE_AUTO_COMPACT_WINDOW=1000000";
        let list = |words: &[&str]| super::Value::Array(words.iter().map(|w| super::Value::Str((*w).to_string())).collect());
        let refusal = |new: &[&str]| super::refusal("seat.env", Some(&entry), &list(&[old]), &list(new));
        assert_eq!(refusal(&[old, "zai:CLAUDE_CODE_RETRY_WATCHDOG=1"]), None);
        let said = refusal(&["@seat-a:CLAUDE_CODE_AUTO_COMPACT_WINDOW=300000"]).unwrap();
        assert!(said.contains("fleet seat window") && said.contains("compaction.profile_of"), "{said}");
    }

    #[test]
    fn lend_projects_grammar_accepts_project_family_n_and_refuses_malformed() {
        for ok in ["beta=gemini:2", "beta=gemini-agy:1", "arc=claude:0"] {
            assert_eq!(super::refused_word("lend_projects", ok), None, "should accept {ok}");
        }
        for bad in ["beta", "beta=gemini", "beta=gemini:two", "beta=gemini:-1", "=gemini:1", "beta=:1"] {
            assert!(super::refused_word("lend_projects", bad).is_some(), "should refuse {bad}");
        }
    }

    // danger: refusal: a by-name command that cannot run the file asked ends green with nothing run.
    #[test]
    fn a_by_name_command_is_kept_whole_or_refused() {
        let shipped = super::val::loads_strict(include_str!("shipped_fab.json")).unwrap();
        let entry = shipped.get("keys").and_then(|keys| keys.get("test.by_name")).unwrap().clone();
        let spaced = matches!(entry.get("spaced"), Some(super::Value::Bool(true)));
        let typed = |value: &str| super::super::cli::parse_cli_value_marked("words", value, false, spaced);
        let said = |value: &str| super::refusal("test.by_name", Some(&entry), &super::Value::Array(vec![]), &typed(value));
        for ok in ["_spec.rb=set -e; docker run x bundle exec rspec {files}", r#"["_spec.rb=a {files}", ".test.tsx=b, c=1 {files} at {sha}"]"#] {
            assert_eq!(said(ok), None, "{ok}");
        }
        for (bad, why) in [("_spec.rb=set", "{files}"), ("_spec.rb", "no command"), ("=a {files}", "no ending"), ("-e; docker=x {files}", "no ending")] {
            let said = said(bad).expect(bad);
            assert!(said.contains(why) && said.contains("JSON list"), "{bad}: {said}");
        }
    }

    #[test]
    fn project_pages_grammar_refuses_missing_scheme_or_wildcard_host() {
        let entry = super::val::loads_strict(r#"{"word_grammar":"project_pages","default":[]}"#).unwrap();
        let list = |words: &[&str]| super::Value::Array(words.iter().map(|w| super::Value::Str((*w).to_string())).collect());
        assert_eq!(super::refusal("seats.project_pages", Some(&entry), &list(&[]), &list(&["shop=http://localhost:3000", "shop=http://localhost:*", "shop=https://app.example.test"])), None);
        for bad in ["http://localhost:3000", "shop=localhost:3000", "shop=https://*", "shop=https://*.example.test"] {
            assert!(super::refusal("seats.project_pages", Some(&entry), &list(&[]), &list(&[bad])).is_some(), "should refuse {bad}");
        }
    }
}
