//! The registered projects, and which of them a spoken name means.

use super::asked_time::without_span;
use super::names::compact_alnum;
use super::parser::{LookCmd, LookKind};
use fleetd_chat::store::ChatStore;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Whether `name` is the project he means by `target`: one spoken name can stand for several registered ones ("fleet" for
/// the one that lands and the one its agents belong to), and so can one lead.
pub(super) fn same_project(projects: &BTreeMap<String, ProjectInfo>, target: &str, name: &str) -> bool {
    let leads = |p: &str| projects.get(p).map(|i| i.leads.as_slice()).unwrap_or_default();
    name.eq_ignore_ascii_case(target)
        || spoken_project_name(name).eq_ignore_ascii_case(&spoken_project_name(target))
        || leads(target).iter().any(|l| leads(name).contains(l))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectInfo {
    pub name: String,
    pub leads: Vec<String>,
    pub retired: bool,
}

/// Outcome of matching a spoken project name against active registered projects (Fault A & H).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProjectMatch {
    All,
    Found(String),
    Ambiguous(Vec<String>),
    Maybe(String),
    Unknown(String),
}

impl ProjectMatch {
    pub(crate) fn clarification(&self) -> Option<String> {
        match self {
            Self::All | Self::Found(_) => None,
            Self::Ambiguous(hits) => Some(format!("Did you mean {}?", join_or_spoken(hits))),
            Self::Maybe(one) => Some(format!("Did you mean {}?", spoken_project_name(one))),
            Self::Unknown(q) => Some(format!("I do not know a project named {q}.")),
        }
    }
}

/// A look at a project nobody has, by a name that speaks of him or his decisions, asks what waits for him.
pub(crate) fn means_what_waits(store: &ChatStore, lead_seat: &str, cmd: &LookCmd) -> bool {
    const OF_HIM: &[&str] = &["owner", "owners", "owner's", "decide", "decision", "decisions"];
    matches!(cmd.kind, LookKind::Landed | LookKind::Lead | LookKind::Agents)
        && cmd.arg.to_ascii_lowercase().split_whitespace().any(|w| OF_HIM.contains(&w))
        && resolve_project_name(&discover_projects(store, lead_seat), &cmd.arg).is_err()
}

/// The names of the active projects, both kinds from one read.
#[derive(Default)]
pub(crate) struct ActiveNames {
    /// Registered and spoken: what his words are matched against (`classify_pass_policy`).
    pub receivers: Vec<String>,
    /// Spoken, sorted, each once: the model is told them at the head of the prompt (Fault A: without internal suffixes).
    pub spoken: Vec<String>,
}

impl ActiveNames {
    fn of(projects: &BTreeMap<String, ProjectInfo>) -> Self {
        let (mut names, mut seen) = (Self::default(), BTreeSet::new());
        for p in projects.values().filter(|p| !p.retired && !p.name.starts_with('.')) {
            names.receivers.push(p.name.clone());
            let spoken = spoken_project_name(&p.name);
            if !spoken.eq_ignore_ascii_case(&p.name) {
                names.receivers.push(spoken.clone());
            }
            if !spoken.is_empty() && seen.insert(spoken.to_ascii_lowercase()) {
                names.spoken.push(spoken);
            }
        }
        names.spoken.sort_by_key(|s| s.to_ascii_lowercase());
        names
    }
}

pub(crate) fn active_project_spoken_names(store: &ChatStore, default_fleet_demolc: &str) -> Vec<String> {
    ActiveNames::of(&discover_projects(store, default_fleet_demolc)).spoken
}

/// The names as they were read when he began to speak.
#[derive(Default)]
pub(crate) struct HeldNames(Mutex<Option<(Instant, String, Arc<ActiveNames>)>>);

impl HeldNames {
    /// A sentence of his is seldom longer, and a project registered since is known after it.
    const FOR: Duration = Duration::from_secs(60);

    /// Read now: he begins to speak. No lock is held meanwhile, so his turn never waits for this read.
    pub(crate) fn read(&self, store: &ChatStore, lead: &str) -> Arc<ActiveNames> {
        let (at, projects) = (Instant::now(), discover_projects(store, lead));
        let names = Arc::new(ActiveNames::of(&projects));
        // A registry that did not read leaves the fleet alone in the list: that is asked again, not held.
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = (projects.len() > 1).then(|| (at, lead.to_owned(), Arc::clone(&names)));
        names
    }

    pub(crate) fn get(&self, store: &ChatStore, lead: &str) -> Arc<ActiveNames> {
        let held = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(at, of, _)| at.elapsed() < Self::FOR && of == lead).map(|(.., names)| Arc::clone(names));
        held.unwrap_or_else(|| self.read(store, lead))
    }
}

/// Natural spoken label for a replying seat (Fault D: never speak raw seat IDs like
/// `lead-seat-next` when the seat is a known project or fleet lead).
pub(crate) fn spoken_seat_label(store: &ChatStore, default_fleet_demolc: &str, seat: &str) -> String {
    let seat_trim = seat.trim();
    if seat_trim.is_empty() {
        return "The lead".to_owned();
    }
    if !default_fleet_demolc.is_empty() && seat_trim.eq_ignore_ascii_case(default_fleet_demolc) {
        return "The fleet lead".to_owned();
    }
    let projects = discover_projects(store, default_fleet_demolc);
    for info in projects.values().filter(|p| !p.retired) {
        if info.leads.iter().any(|l| l.eq_ignore_ascii_case(seat_trim)) {
            let proj = spoken_project_name(&info.name);
            if proj.eq_ignore_ascii_case("fleet") {
                return "The fleet lead".to_owned();
            }
            return format!("The {proj} lead");
        }
    }
    // "fleet-lander-expert": the lander expert, as he calls him.
    if let Some(part) = seat_trim.strip_suffix("-expert") {
        return format!("The {} expert", part.strip_prefix("fleet-").unwrap_or(part).replace('-', " "));
    }
    seat_trim.replace('-', " ")
}

/// The registered projects and their authored leads ([`crate::said::population`]); one retired or on the shelf is
/// left out of what the voice names.
pub(crate) fn discover_projects(store: &ChatStore, default_fleet_demolc: &str) -> BTreeMap<String, ProjectInfo> {
    let mut projects: BTreeMap<String, ProjectInfo> = crate::said::population(store)
        .into_iter()
        .map(|p| {
            let leads = p.lead.ok().flatten().into_iter().collect();
            (p.name.clone(), ProjectInfo { name: p.name, leads, retired: p.retired || p.shelved })
        })
        .collect();

    if !default_fleet_demolc.is_empty() && !fleet_word_answers_his_project(&projects, default_fleet_demolc) {
        let info = projects
            .entry("fleet".to_owned())
            .or_insert_with(|| ProjectInfo { name: "fleet".to_owned(), ..Default::default() });
        if info.leads.is_empty() {
            info.leads.push(default_fleet_demolc.to_owned());
        }
    }

    projects
}

fn fleet_word_answers_his_project(projects: &BTreeMap<String, ProjectInfo>, lead: &str) -> bool {
    match match_project_name(projects, "fleet") {
        ProjectMatch::Found(name) => projects
            .get(&name)
            .is_some_and(|p| !p.retired && p.leads.iter().any(|l| l.eq_ignore_ascii_case(lead))),
        _ => false,
    }
}

/// Human-spoken display name for a project ID (Contract §0g: never speak internal suffixes like
/// `-platform`, `-inc`, `-repo`, or `-gen<N>` aloud; `resolve_project_name` maps spoken names back).
pub(crate) fn spoken_project_name(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some((stem, tail)) = s.rsplit_once("-gen") {
        if !stem.is_empty() && !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            s = stem;
        }
    }
    for suffix in ["-platform", "-inc", "-repo"] {
        if let Some(stem) = s.strip_suffix(suffix) {
            if !stem.is_empty() {
                s = stem;
                break;
            }
        }
    }
    s.to_owned()
}

/// Match `raw` against active registered projects by exact name, spoken name, distinguishing word,
/// prefix, or sound (Fault A & H). Unsure between two -> `Ambiguous`; common word 1 edit from a
/// real name (e.g. `"when"` vs `"wren"`) -> `Maybe` so the voice asks `"Did you mean ...?"`.
pub(crate) fn match_project_name(
    projects: &BTreeMap<String, ProjectInfo>,
    raw: &str,
) -> ProjectMatch {
    let q = strip_project_qualifiers(raw);
    if q.is_empty()
        || q.eq_ignore_ascii_case("all")
        || q.eq_ignore_ascii_case("every")
        || q.eq_ignore_ascii_case("everything")
        || q.eq_ignore_ascii_case("all projects")
    {
        return ProjectMatch::All;
    }
    let active: Vec<&str> = projects
        .values()
        .filter(|p| !p.retired && !p.name.starts_with('.'))
        .map(|p| p.name.as_str())
        .collect();
    let q_lower = q.to_ascii_lowercase();
    let q_compact = compact_alnum(&q_lower);
    if q_compact.is_empty() {
        return ProjectMatch::All;
    }

    // 1. Exact case-insensitive match on full registry key.
    if let Some(hit) = active.iter().find(|p| p.eq_ignore_ascii_case(&q_lower)) {
        return ProjectMatch::Found((*hit).to_owned());
    }

    // 2. Exact compact match on full key OR spoken display name ("ProjectA" -> "project-a-platform",
    //    "project-b" -> "project-b-inc" even when "project-b-support" is also active!).
    let spoken_exact: Vec<String> = active
        .iter()
        .filter(|p| {
            compact_alnum(p) == q_compact || compact_alnum(&spoken_project_name(p)) == q_compact
        })
        .map(|p| (*p).to_owned())
        .collect();
    if spoken_exact.len() == 1 {
        return ProjectMatch::Found(spoken_exact[0].clone());
    }
    if spoken_exact.len() > 1 {
        return ProjectMatch::Ambiguous(spoken_exact.into_iter().take(3).collect());
    }

    let common = is_common_word(&q_compact);

    // 3. Distinguishing word or prefix match against active projects.
    let word_hits: Vec<String> = active
        .iter()
        .filter(|p| {
            let words = project_distinguishing_words(p);
            words.iter().any(|w| {
                *w == q_compact
                    || (!common && q_compact.len() >= 3 && (w.starts_with(&q_compact) || q_compact.starts_with(w.as_str()) && w.len() >= 4))
            }) || (!common
                && q_compact.len() >= 3
                && (compact_alnum(p).starts_with(&q_compact)
                    || p.to_ascii_lowercase().starts_with(&format!("{q_lower}-"))))
        })
        .map(|p| (*p).to_owned())
        .collect();
    if word_hits.len() == 1 {
        return ProjectMatch::Found(word_hits[0].clone());
    }
    if word_hits.len() >= 2 && word_hits.len() <= 3 {
        return ProjectMatch::Ambiguous(word_hits);
    }

    // 4. Unique substring match (only for non-common words of len >= 3).
    if !common && q_compact.len() >= 3 {
        let sub_hits: Vec<String> = active
            .iter()
            .filter(|p| compact_alnum(p).contains(&q_compact))
            .map(|p| (*p).to_owned())
            .collect();
        if sub_hits.len() == 1 {
            return ProjectMatch::Found(sub_hits[0].clone());
        }
        if sub_hits.len() >= 2 && sub_hits.len() <= 3 {
            return ProjectMatch::Ambiguous(sub_hits);
        }
    }

    // 5. Phonetic / sound / edit-distance match against active projects.
    let q_sound = sound_key(&q_compact);
    let mut exact_sound_or_close: Vec<String> = Vec::new();
    let mut maybe_hits: Vec<String> = Vec::new();
    for p in &active {
        let candidates = project_match_keys(p);
        let best_dist = candidates
            .iter()
            .map(|c| edit_distance(&q_compact, c))
            .min()
            .unwrap_or(usize::MAX);
        let sound_hit = q_compact.len() >= 4
            && !q_sound.is_empty()
            && candidates.iter().any(|c| c.len() >= 4 && sound_key(c) == q_sound);
        if common {
            // Fault H: common English word ("when") NEVER auto-matches a project/name ("wren"),
            // only asks "Did you mean wren?" when 1 edit from a short real name.
            if best_dist == 1 && candidates.iter().any(|c| edit_distance(&q_compact, c) == 1 && c.len() >= 3) {
                maybe_hits.push((*p).to_owned());
            }
            continue;
        }
        let max_close = if q_compact.len() >= 7 { 2 } else { 1 };
        if (q_compact.len() >= 4 && (best_dist <= max_close || sound_hit))
            || (q_compact.len() == 3 && best_dist == 1 && sound_hit)
        {
            exact_sound_or_close.push((*p).to_owned());
        } else if q_compact.len() >= 5 && best_dist == 2 {
            maybe_hits.push((*p).to_owned());
        }
    }
    if exact_sound_or_close.len() == 1 {
        return ProjectMatch::Found(exact_sound_or_close[0].clone());
    }
    if exact_sound_or_close.len() >= 2 && exact_sound_or_close.len() <= 3 {
        return ProjectMatch::Ambiguous(exact_sound_or_close);
    }
    if maybe_hits.len() == 1 {
        return ProjectMatch::Maybe(maybe_hits[0].clone());
    }
    if maybe_hits.len() >= 2 && maybe_hits.len() <= 3 {
        return ProjectMatch::Ambiguous(maybe_hits);
    }

    ProjectMatch::Unknown(q)
}

/// Compatibility wrapper returning `Ok(None)` for All, `Ok(Some(id))` for Found, or `Err(spoken_clarification)`.
pub(crate) fn resolve_project_name(
    projects: &BTreeMap<String, ProjectInfo>,
    raw: &str,
) -> Result<Option<String>, String> {
    let mut found = match_project_name(projects, raw);
    let mut said = raw.to_owned();
    if !matches!(found, ProjectMatch::All | ProjectMatch::Found(_)) && without_span(raw) != raw.trim() {
        said = without_span(raw);
        found = match_project_name(projects, &said);
    }
    match found {
        ProjectMatch::All => Ok(None),
        ProjectMatch::Found(id) => Ok(Some(id)),
        other => Err(other.clarification().unwrap_or_else(|| format!("I do not know a project named {said}."))),
    }
}

/// Suggest a `"Did you mean <seat>?"` hint when a misheard common word or near-miss (like `"when"`
/// for `"wren"`) did not exact-match an active seat (Fault H).
pub(crate) fn suggest_seat_by_sound(requested: &str, valid_seats: &[String]) -> Option<String> {
    let q = strip_project_qualifiers(requested);
    let q_compact = compact_alnum(&q);
    if q_compact.len() < 3 {
        return None;
    }
    let mut hits: Vec<String> = Vec::new();
    for seat in valid_seats {
        let keys = project_match_keys(seat);
        let dist = keys.iter().map(|k| edit_distance(&q_compact, k)).min().unwrap_or(usize::MAX);
        if dist == 1 {
            hits.push(seat.clone());
        }
    }
    if hits.len() == 1 {
        Some(format!("Did you mean {}?", hits[0]))
    } else if hits.len() >= 2 && hits.len() <= 3 {
        Some(format!("Did you mean {}?", hits.join(" or ")))
    } else {
        None
    }
}

/// Whether `raw` is just a project's own name: then the project is meant, also where one agent alone carries that word.
pub(super) fn is_project_name(projects: &BTreeMap<String, ProjectInfo>, raw: &str) -> bool {
    let said = compact_alnum(&strip_project_qualifiers(raw));
    projects.values().any(|p| !p.retired && (compact_alnum(&p.name) == said || compact_alnum(&spoken_project_name(&p.name)) == said))
}

fn strip_project_qualifiers(raw: &str) -> String {
    let mut s = raw.trim().trim_start_matches('@').trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("the ").map(|_| &s[4..]) {
            s = rest.trim();
            continue;
        }
        let mut trimmed = false;
        for tail in [" lead", " project", " team", " repo"] {
            if lower.ends_with(tail) && s.len() > tail.len() {
                s = s[..s.len() - tail.len()].trim();
                trimmed = true;
                break;
            }
        }
        if !trimmed {
            break;
        }
    }
    s.to_owned()
}

fn project_distinguishing_words(name: &str) -> Vec<String> {
    const GENERIC: &[&str] = &[
        "platform", "inc", "repo", "app", "dev", "service", "services", "core", "cli", "web",
        "api", "mobile", "support", "gate", "lead", "seat", "expert", "worker",
    ];
    spoken_project_name(name)
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|w| w.len() >= 3 && !GENERIC.contains(&w.as_str()))
        .collect()
}

fn project_match_keys(name: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let spoken = compact_alnum(&spoken_project_name(name));
    if !spoken.is_empty() {
        keys.push(spoken);
    }
    let full = compact_alnum(name);
    if !full.is_empty() && !keys.contains(&full) {
        keys.push(full);
    }
    for w in project_distinguishing_words(name) {
        if !keys.contains(&w) {
            keys.push(w);
        }
    }
    keys
}

/// For each of `names`, whether `text` names it; a word two of them share names neither.
pub(crate) fn named_in_text(names: &[&str], text: &str) -> Vec<bool> {
    let norm = crate::voice::text::normalize_sentence(text);
    let words: Vec<&str> = norm.split_whitespace().collect();
    // A name of several words is one key: "local ai" is `localai`.
    let said: std::collections::HashSet<String> = (1..=3).flat_map(|n| words.windows(n).map(|run| run.concat())).collect();
    let keys: Vec<Vec<String>> = names.iter().map(|name| project_match_keys(name)).collect();
    let own = |i: usize, key: &String| {
        *key == compact_alnum(&spoken_project_name(names[i])) || *key == compact_alnum(names[i]) || keys.iter().filter(|k| k.contains(key)).count() == 1
    };
    (0..names.len()).map(|i| keys[i].iter().any(|key| said.contains(key) && own(i, key))).collect()
}

fn join_or_spoken(names: &[String]) -> String {
    let spoken: Vec<String> = names.iter().map(|n| spoken_project_name(n)).collect();
    match spoken.as_slice() {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} or {b}"),
        _ => format!("{}, or {}", spoken[..spoken.len() - 1].join(", "), spoken[spoken.len() - 1]),
    }
}

fn sound_key(word: &str) -> String {
    let bytes: Vec<char> = word.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    let Some(&first) = bytes.first() else {
        return String::new();
    };
    let mut out = String::new();
    out.push(first);
    let mut prev = first;
    for &c in &bytes[1..] {
        let mapped = match c {
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'h' | 'w' => continue,
            'p' | 'b' | 'f' | 'v' => 'b',
            'c' | 'k' | 'q' | 'g' | 'j' | 's' | 'x' | 'z' => 's',
            'd' | 't' => 't',
            'm' | 'n' => 'n',
            other => other,
        };
        if mapped != prev {
            out.push(mapped);
            prev = mapped;
        }
    }
    out
}

fn edit_distance(a: &str, b: &str) -> usize {
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    if av.is_empty() {
        return bv.len();
    }
    if bv.is_empty() {
        return av.len();
    }
    let mut prev: Vec<usize> = (0..=bv.len()).collect();
    let mut curr = vec![0usize; bv.len() + 1];
    for (i, &ca) in av.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bv.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bv.len()]
}

fn is_common_word(w: &str) -> bool {
    matches!(
        w,
        "when" | "what" | "where" | "who" | "why" | "how" | "which" | "whose"
            | "the" | "this" | "that" | "these" | "those" | "there" | "their" | "then" | "them" | "they"
            | "with" | "from" | "into" | "about" | "some" | "more" | "just" | "very" | "good" | "done"
            | "back" | "next" | "last" | "open" | "work" | "time" | "make" | "sure" | "lead" | "team"
            | "call" | "line" | "voice" | "check" | "lander" | "release" | "status" | "accounts"
            | "gemini" | "claude" | "codex" | "today" | "tonight" | "right" | "now" | "here"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::call_record::now_epoch_ms;
    use serde_json::{json, Value};

    // danger: reached-people: active projects in registry.json are reported unknown or misheard words wake the wrong lead
    #[test]
    fn resolve_project_name_matches_short_aliases_sound_and_clarifies_ambiguous_or_common() {
        let mut projects = BTreeMap::new();
        for name in [
            "fleet",
            "project-a-platform",
            "project-b-inc",
            "project-b-support",
            "alpha-api",
            "alpha-web",
            "wren",
        ] {
            projects.insert(name.to_owned(), ProjectInfo { name: name.to_owned(), ..Default::default() });
        }
        assert_eq!(resolve_project_name(&projects, "all").unwrap(), None);
        assert_eq!(resolve_project_name(&projects, "project-a").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "ProjectA").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "the project-a lead").unwrap().as_deref(), Some("project-a-platform"));
        // Spoken exact match picks project-b-inc even when project-b-support is also active.
        assert_eq!(resolve_project_name(&projects, "project-b").unwrap().as_deref(), Some("project-b-inc"));
        // Ambiguous prefix asks "Did you mean ...?".
        assert_eq!(
            match_project_name(&projects, "alpha"),
            ProjectMatch::Ambiguous(vec!["alpha-api".into(), "alpha-web".into()])
        );
        // Common word 1 edit from "wren" never auto-resolves; asks "Did you mean wren?".
        assert_eq!(match_project_name(&projects, "when"), ProjectMatch::Maybe("wren".into()));
        assert_eq!(
            match_project_name(&projects, "when").clarification().as_deref(),
            Some("Did you mean wren?")
        );
        assert!(resolve_project_name(&projects, "nonexistent-proj").is_err());
    }

    // danger: reached-people: live global registry.json projects map is skipped so spoken project names fail lookup
    #[test]
    fn discover_projects_reads_global_registry_projects_map_and_skips_shelf() {
        let root = std::env::temp_dir().join(format!("voice-discover-reg-{}-{}", std::process::id(), now_epoch_ms()));
        let global = root.join("_global");
        let chat_dir = global.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({
                "version": 1,
                "projects": {
                    "project-a-platform": {"name": "project-a-platform", "status": "active"},
                    "project-b-inc": {"name": "project-b-inc", "status": "active"},
                    "project-b-support": {"name": "project-b-support", "status": "active"},
                    "old-app": {"name": "old-app", "status": "active"},
                    "mill": {"name": "mill", "status": "shelf"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let team = json!({"v": 1, "members": [{"seat": "mill-lead", "family": "claude", "role": "lead"}]});
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"mill": {"team": team}}}).to_string()).unwrap();
        std::fs::create_dir_all(global.join("seats")).unwrap();
        for project in ["project-a-platform", "project-b-inc", "project-b-support"] {
            std::fs::write(global.join(format!("seats/{project}-builder.json")), json!({"seat": format!("{project}-builder"), "project": project}).to_string()).unwrap();
        }
        let store = ChatStore::new(&chat_dir, &global);
        let projects = discover_projects(&store, "lead-seat");
        assert_eq!(resolve_project_name(&projects, "ProjectA").unwrap().as_deref(), Some("project-a-platform"));
        assert_eq!(resolve_project_name(&projects, "project-b").unwrap().as_deref(), Some("project-b-inc"));
        assert!(resolve_project_name(&projects, "old-app").is_err(), "a project with no lead and no seat is on the shelf, whatever the scan says");
        assert_eq!(resolve_project_name(&projects, "mill").unwrap().as_deref(), Some("mill"), "a lead keeps it open, whatever the scan says");
        let _ = std::fs::remove_dir_all(&root);

        // One population for every surface: another state root, a launch tree that stood still, a renamed
        // project and a lead the authored layer changed.
        let root = root.with_extension("one");
        let global = root.join("_global");
        let state = root.join("other-state");
        std::fs::create_dir_all(&global).unwrap();
        let rec = |name: &str| json!({"name": name, "path": root.join(name)});
        std::fs::write(global.join("registry.json"), json!({"projects": {"alpha": rec("alpha"), "new-name": rec("new-name"), "worked": rec("worked"), "gone": rec("gone")}}).to_string()).unwrap();
        let led = |seat: &str| json!({"team": {"v": 1, "members": [{"seat": seat, "family": "claude", "role": "lead"}]}});
        let mut gone = led("gone-lead");
        gone["retired"] = json!(true);
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"alpha": led("new-lead"), "new-name": led("name-lead"), "gone": gone}}).to_string()).unwrap();
        for (tree, seat, project) in [(&global, "old-lead", "old-name"), (&state, "old-lead", "alpha"), (&state, "builder", "worked")] {
            std::fs::create_dir_all(tree.join("seats")).unwrap();
            let role = if seat == "old-lead" { "lead" } else { "builder" };
            std::fs::write(tree.join(format!("seats/{seat}.json")), json!({"seat": seat, "project": project, "role": role}).to_string()).unwrap();
        }
        let voice = discover_projects(&ChatStore::new(root.join("chat"), &state).with_settings_root(&global), "");
        let active: Vec<&str> = voice.values().filter(|p| !p.retired).map(|p| p.name.as_str()).collect();
        let settings = crate::ConsoleSettings::default();
        let console = crate::BackingStore::new(&state, crate::ReadLimits::from_settings(&settings)).with_global_root(&global);
        let rows: Vec<Value> = ["alpha", "new-name", "worked", "gone"].iter().map(|n| { let mut r = rec(n); r["project"] = json!(n); r }).collect();
        let home = crate::projects::home_counts(&console, &json!({"rows": rows}));
        let auth = fleetd_store::registry_read::read_layer(&global.join("registry-authored.json")).unwrap();
        let reg = fleetd_store::registry_read::merge(&fleetd_store::registry_read::read_layer(&global.join("registry.json")).unwrap(), &auth).unwrap();
        let said = crate::said::list(&reg, &auth, &state, &global, 24.0).unwrap();
        assert_eq!(home["total"], 3, "{home}");
        assert_eq!(active, ["alpha", "new-name", "worked"], "voice lookups name the population Home counts");
        assert_eq!(said.leadless, ["worked"], "the lead words ask the same seats");
        assert_eq!(voice["alpha"].leads, ["new-lead"], "the authored team says who leads");
        let _ = std::fs::remove_dir_all(&root);

        let root = root.with_extension("one-name");
        let global = root.join("_global");
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(global.join("chat")).unwrap();
        std::fs::write(
            global.join("registry.json"),
            json!({"projects": {"fleet-dev": {"name": "fleet-dev", "path": root.join("fleet-dev")}}}).to_string(),
        )
        .unwrap();
        let team = json!({"team": {"v": 1, "members": [{"seat": "fleet-demolc", "family": "claude", "role": "lead"}]}});
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"fleet-dev": team}}).to_string()).unwrap();
        let g = global.clone();
        let store = ChatStore::new(g.join("chat"), g);
        let one_name = discover_projects(&store, "fleet-demolc");
        assert_eq!(
            resolve_project_name(&one_name, "fleet").unwrap().as_deref(),
            Some("fleet-dev"),
            "the lead's own registered project is the fleet: nothing asks fleet or fleet-dev"
        );
        assert_eq!(resolve_project_name(&one_name, "fleet dev").unwrap().as_deref(), Some("fleet-dev"));
        assert_eq!(spoken_seat_label(&store, "fleet-demolc", "fleet-demolc"), "The fleet lead");
        // The word `fleet` is never lost: where the register holds no project the word answers, the invented one stands.
        std::fs::write(global.join("registry.json"), json!({"projects": {"wren": {"name": "wren"}}}).to_string()).unwrap();
        let wren = discover_projects(&store, "fleet-demolc");
        assert_eq!(wren.keys().map(String::as_str).collect::<Vec<_>>(), ["fleet", "wren"], "{wren:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

// danger: false-green: "what landed on fleet" is answered with nothing, for the landings stand under the project's longer name
    #[test]
    fn one_spoken_name_finds_every_project_it_stands_for() {
        let project = |name: &str, leads: &[&str]| {
            (name.to_owned(), ProjectInfo { name: name.to_owned(), leads: leads.iter().map(|l| (*l).to_owned()).collect(), retired: false })
        };
        let projects = BTreeMap::from([
            project("alpha", &["alpha-lead"]), project("alpha-platform", &[]), project("alpha-next", &["alpha-lead"]), project("beta", &[]), project("gamma", &[]),
        ]);
        for name in ["alpha", "alpha-platform", "alpha-next"] {
            assert!(same_project(&projects, "alpha", name), "{name}");
        }
        assert!(!same_project(&projects, "alpha", "beta") && !same_project(&projects, "beta", "gamma"));
        let one_team = BTreeMap::from([project("fleet-dev", &["fleet-demolc"])]);
        assert!(same_project(&one_team, "fleet-dev", "fleet-dev"));
        assert!(!same_project(&one_team, "fleet-dev", "fleet"), "one name of the team is not another");
    }
}
