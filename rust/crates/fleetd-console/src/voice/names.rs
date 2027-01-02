//! A spoken name and the agent it is, also where it was heard a little wrong, and the name he hears for an agent.

use super::settings::FrontConfig;
use fleetd_chat::store::ChatStore;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Strip leading articles and trailing space-separated role words (`"the gpu AI lead"` -> `"gpu AI"`)
/// without altering hyphenated seat names like `"fleet-demohc-expert"`.
pub(crate) fn strip_spoken_seat_qualifiers(raw: &str) -> String {
    let mut s = raw.trim().trim_start_matches('@').trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let mut changed = false;
        for head in ["the ", "our ", "my "] {
            if lower.starts_with(head) && s.len() > head.len() {
                s = s[head.len()..].trim();
                changed = true;
                break;
            }
        }
        if changed {
            continue;
        }
        for tail in [" lead", " seat", " agent"] {
            if lower.ends_with(tail) && s.len() > tail.len() {
                s = s[..s.len() - tail.len()].trim();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    s.to_owned()
}

/// Whether every word of `said` belongs to one of these names, also heard a little wrong: "harbor paint" is not harbor.
pub(crate) fn is_name_of(said: &str, names: &[&str]) -> bool {
    let bare = strip_spoken_seat_qualifiers(said);
    let (key, words) = (compact_alnum(&bare), distinguishing_tokens(&bare));
    names.iter().any(|name| {
        let (own, parts) = (compact_alnum(name), distinguishing_tokens(name));
        levenshtein(&key, &own) * 4 <= own.len() || (!words.is_empty() && words.iter().all(|w| parts.iter().any(|p| token_similarity(w, p) >= 0.62)))
    })
}

/// The seats that fit the name equally well: one is a match, several are his to choose from.
pub(crate) fn seats_by_sound(requested: &str, valid_seats: &[String]) -> Vec<String> {
    let raw_req = requested.trim().trim_start_matches('@').trim();
    if raw_req.is_empty() || valid_seats.is_empty() {
        return Vec::new();
    }
    // 1. Exact case-insensitive match on raw or qualifier-stripped form.
    if let Some(exact) = valid_seats.iter().find(|s| s.eq_ignore_ascii_case(raw_req)) {
        return vec![exact.clone()];
    }
    let stripped = strip_spoken_seat_qualifiers(raw_req);
    let req = stripped.as_str();
    if req.is_empty() {
        return Vec::new();
    }
    if let Some(exact) = valid_seats.iter().find(|s| s.eq_ignore_ascii_case(req)) {
        return vec![exact.clone()];
    }
    // 2. Compact alphanumeric match (handles "LeadClaud" vs "lead-claude", "lead claude next").
    let req_compact = compact_alnum(req);
    if req_compact.len() < 3 {
        return Vec::new();
    }
    if let Some(hit) = valid_seats.iter().find(|s| compact_alnum(s) == req_compact) {
        return vec![hit.clone()];
    }
    // 3. Distinguishing-token + phonetic/edit-distance scoring.
    let req_tokens = distinguishing_tokens(req);
    if req_tokens.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(f64, &String)> = Vec::new();
    for seat in valid_seats {
        let seat_tokens = distinguishing_tokens(seat);
        if seat_tokens.is_empty() {
            continue;
        }
        let score = sound_match_score(&req_compact, &req_tokens, &compact_alnum(seat), &seat_tokens);
        if score >= 0.72 {
            scored.push((score, seat));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let best = scored.first().map_or(0.0, |(score, _)| *score);
    scored.into_iter().take_while(|(score, _)| best - score < 0.08).map(|(_, seat)| seat.clone()).collect()
}

pub(crate) fn compact_alnum(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn distinguishing_tokens(s: &str) -> Vec<String> {
    const GENERIC: &[&str] = &["fleet", "expert", "seat", "lead", "agent", "worker", "platform", "inc"];
    let mut raw: Vec<String> = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    // Split camelCase / glued tokens like "LeadClaud" -> ["lead", "claud"].
    if raw.len() == 1 {
        let mut split_camel = Vec::new();
        let mut cur = String::new();
        for ch in s.chars().filter(|c| c.is_ascii_alphanumeric()) {
            if ch.is_uppercase() && !cur.is_empty() {
                split_camel.push(cur.to_ascii_lowercase());
                cur.clear();
            }
            cur.push(ch);
        }
        if !cur.is_empty() {
            split_camel.push(cur.to_ascii_lowercase());
        }
        if split_camel.len() > 1 {
            raw = split_camel;
        }
    }
    raw.into_iter()
        .filter(|t| !GENERIC.contains(&t.as_str()))
        .collect()
}

fn sound_match_score(
    req_compact: &str,
    req_tokens: &[String],
    seat_compact: &str,
    seat_tokens: &[String],
) -> f64 {
    // Every distinguishing token of the request must find a strong match in the seat's distinguishing tokens.
    let mut sum = 0.0;
    for rt in req_tokens {
        let best_tok = seat_tokens
            .iter()
            .map(|st| token_similarity(rt, st))
            .fold(0.0_f64, f64::max);
        if best_tok < 0.62 {
            return 0.0;
        }
        sum += best_tok;
    }
    let avg = sum / (req_tokens.len() as f64);
    // Bonus when compact form is a strong prefix or close edit match (e.g., "leadclaud" vs "leadclaudenext").
    let compact_bonus = if seat_compact.starts_with(req_compact) || req_compact.starts_with(seat_compact) {
        0.10
    } else if phonetic_key(req_compact) == phonetic_key(seat_compact) {
        0.12
    } else {
        0.0
    };
    (avg + compact_bonus).min(1.0)
}

fn token_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.len() >= 4 && b.len() >= 4 && (b.ends_with(a) || a.ends_with(b) || b.starts_with(a) || a.starts_with(b)) {
        let min_l = a.len().min(b.len()) as f64;
        let max_l = a.len().max(b.len()) as f64;
        return 0.68 + 0.30 * (min_l / max_l);
    }
    let (key, shorter) = (phonetic_key(a), a.len().min(b.len()));
    if key == phonetic_key(b) && (key.len() >= 3 || key.len() == 2 && shorter >= 4) {
        return 0.85;
    }
    // One letter of a short word makes another word: "when" is not Wren, and "one" is not Neon.
    if shorter < 5 {
        return 0.0;
    }
    let dist = levenshtein(a, b);
    let max_l = a.len().max(b.len()).max(1);
    1.0 - (dist as f64 / max_l as f64)
}

/// Simple consonant-skeleton phonetic key for ASR mishearings ("claud" == "claude", "arbor" ~ "harbor").
fn phonetic_key(s: &str) -> String {
    let mut out = String::new();
    let mut prev = '\0';
    for ch in s.chars() {
        let mapped = match ch {
            'c' | 'k' | 'q' => 'k',
            'z' => 's',
            'p' | 'b' => 'b',
            't' | 'd' => 't',
            'g' | 'j' => 'g',
            'v' | 'f' => 'f',
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' | 'h' | 'w' => continue,
            other => other,
        };
        if mapped != prev {
            out.push(mapped);
            prev = mapped;
        }
    }
    out
}

pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// One everyday word that is only a part of a name ("the front", "support", "next") names no agent.
pub(super) const NAME_PARTS: &[&str] = &["front", "door", "next", "builder", "builders", "control", "mission", "support", "api", "local", "harness", "dev"];

/// Whom a spoken name means.
pub(super) enum Named {
    /// `project`: he named that, and this one leads it.
    Agent { seat: String, project: Option<String> },
    /// It fits these equally well.
    Several(Vec<String>),
    /// A project whose lead does not stand on the roster.
    NoLead(String),
    Nobody,
}

/// The agent he means by `said`: the fleet's lead, a project's by the project's own name, an agent by its name or by the sound of
/// it, else a project by its sound. An agent that is gone is none, whatever its old record says.
pub(super) fn agent_by_name(store: &ChatStore, cfg: &FrontConfig, said: &str) -> Named {
    let bare = strip_spoken_seat_qualifiers(said);
    let word = compact_alnum(&bare);
    if matches!(word.as_str(), "" | "lead" | "fleet") && !cfg.lead.is_empty() {
        return Named::Agent { seat: cfg.lead.clone(), project: None };
    }
    let (roster, _) = fleetd_chat::roster::roster_checked(store);
    let seats: Vec<String> = roster.keys().filter(|seat| !seat.eq_ignore_ascii_case(&cfg.seat)).cloned().collect();
    let projects: Vec<(String, ProjectInfo)> = discover_projects(store, &cfg.lead).into_values().filter(|p| !p.retired).map(|p| (spoken_project_name(&p.name), p)).collect();
    let leads = |(spoken, project): &(String, ProjectInfo)| match project.leads.iter().find(|lead| seats.iter().any(|seat| seat.eq_ignore_ascii_case(lead))) {
        Some(lead) => Named::Agent { seat: lead.clone(), project: Some(spoken.clone()) },
        None => Named::NoLead(spoken.clone()),
    };
    if let Some(project) = projects.iter().find(|(spoken, p)| compact_alnum(spoken) == word || compact_alnum(&p.name) == word) {
        return leads(project);
    }
    if NAME_PARTS.contains(&word.as_str()) {
        return Named::Nobody;
    }
    let spoken: Vec<String> = projects.iter().map(|(spoken, _)| spoken.clone()).collect();
    match (seats_by_sound(said, &seats).as_slice(), seats_by_sound(said, &spoken).as_slice()) {
        ([seat], _) => Named::Agent { seat: seat.clone(), project: None },
        ([], [one]) => projects.iter().find(|(spoken, _)| spoken == one).map_or(Named::Nobody, leads),
        ([], some) | (some, _) if !some.is_empty() => Named::Several(some.to_vec()),
        _ => Named::Nobody,
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectInfo {
    pub name: String,
    pub leads: Vec<String>,
    pub retired: bool,
}

/// The registered projects and their authored leads ([`crate::said::population`]); one retired or on the shelf is
/// left out of what the voice names.
pub(crate) fn discover_projects(store: &ChatStore, default_fleet_demonc: &str) -> BTreeMap<String, ProjectInfo> {
    let mut projects: BTreeMap<String, ProjectInfo> = crate::said::population(store)
        .into_iter()
        .map(|p| {
            let leads = p.lead.ok().flatten().into_iter().collect();
            (p.name.clone(), ProjectInfo { name: p.name, leads, retired: p.retired || p.shelved })
        })
        .collect();

    if !default_fleet_demonc.is_empty() && !projects.values().any(|p| !p.retired && spoken_project_name(&p.name).starts_with("fleet") && p.leads.iter().any(|l| l.eq_ignore_ascii_case(default_fleet_demonc))) {
        let info = projects
            .entry("fleet".to_owned())
            .or_insert_with(|| ProjectInfo { name: "fleet".to_owned(), ..Default::default() });
        if info.leads.is_empty() {
            info.leads.push(default_fleet_demonc.to_owned());
        }
    }

    projects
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

/// Natural spoken label for a replying seat (Fault D: never speak raw seat IDs like
/// `lead-seat-next` when the seat is a known project or fleet lead).
pub(crate) fn spoken_seat_label(store: &ChatStore, default_fleet_demonc: &str, seat: &str) -> String {
    let seat_trim = seat.trim();
    if seat_trim.is_empty() {
        return "The lead".to_owned();
    }
    if !default_fleet_demonc.is_empty() && seat_trim.eq_ignore_ascii_case(default_fleet_demonc) {
        return "The fleet lead".to_owned();
    }
    let projects = discover_projects(store, default_fleet_demonc);
    for info in projects.values().filter(|p| !p.retired) {
        let proj = spoken_project_name(&info.name);
        // A lead that is not called after its project goes by its own name: he asked for local ai claude, heard "I asked
        // the dev lead", and asked why not the agent itself.
        if info.leads.iter().any(|l| l.eq_ignore_ascii_case(seat_trim)) && seat_trim.starts_with(&proj) {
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

/// All that he may hand something to: the agents, and the projects ([`HeldNames`]) as they are registered and as they are spoken.
pub(super) fn receivers(store: &ChatStore, led: &[String]) -> Vec<String> {
    let projects = led.iter().filter_map(|one| one.split(':').next()).flat_map(|name| [name.to_owned(), spoken_project_name(name)]);
    fleetd_chat::roster::roster_checked(store).0.keys().cloned().chain(projects).collect()
}

/// The projects by name, each with its lead: the model is told them, for a microphone hears a name wrong.
#[derive(Default)]
pub(crate) struct HeldNames(Mutex<Option<(Instant, Vec<String>)>>);

impl HeldNames {
    pub(crate) fn get(&self, store: &ChatStore, lead: &str) -> Vec<String> {
        if let Some((_, names)) = self.0.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(60)) {
            return names.clone();
        }
        let projects = discover_projects(store, lead);
        let led = |p: &ProjectInfo| p.leads.first().map_or_else(|| p.name.clone(), |lead| format!("{}: {lead}", p.name));
        let names: Vec<String> = projects.values().filter(|p| !p.retired && !p.name.starts_with('.')).map(led).collect();
        // A registry that did not read leaves the fleet alone in the list: that is asked again, not held.
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = (projects.len() > 1).then(|| (Instant::now(), names.clone()));
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};


    // danger: lost-data: his words go to a project's lead in the place of the agent he named, or to an old record of one that is gone
    #[test]
    fn an_agent_is_found_by_its_own_name_and_a_project_by_the_lead_on_the_roster() {
        let root = std::env::temp_dir().join(format!("voice-agent-by-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, chat) = (root.join("_global"), root.join("_global/chat"));
        std::fs::create_dir_all(global.join("seats")).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        let seat = json!({"session": null, "sessions": [], "aliases": []});
        std::fs::write(chat.join(".roster.json"), json!({"lead-seat": seat, "cellar-claude": seat, "gpu-ai-claude": seat, "orchard-claude-next": seat, "beta-claude-next": seat, "harbor-neon": seat, "wren-codex": seat, "fleet-demomc-expert": seat, "fleet-demokd-expert": seat}).to_string()).unwrap();
        std::fs::write(global.join("seats/orchard-claude.json"), json!({"seat": "orchard-claude", "role": "lead"}).to_string()).unwrap();
        std::fs::write(global.join("registry.json"), json!({"projects": {"cellar": {"name": "cellar", "status": "active"}, "attic": {"name": "attic", "status": "active"}}}).to_string()).unwrap();
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"cellar": {"team": {"v": 1, "members": [{"seat": "cellar-claude", "family": "claude", "role": "lead"}]}}, "attic": {"team": {"v": 1, "members": [{"seat": "attic-claude", "family": "claude", "role": "lead"}]}}}}).to_string()).unwrap();
        std::fs::write(global.join("settings.json"), json!({"console.voice_front_lead": "lead-seat"}).to_string()).unwrap();
        let store = ChatStore::new(&chat, &global);
        let cfg = FrontConfig::read(&fleetd_chat::settings::Settings::new(&global));
        for (said, seat) in [("gpu-ai", "gpu-ai-claude"), ("the gpu AI lead", "gpu-ai-claude"), ("Orchard Claude", "orchard-claude-next"), ("the lead", "lead-seat"), ("the fleet lead", "lead-seat"), ("the cellar lead", "cellar-claude"), ("cellor", "cellar-claude"),
            // A name heard a little wrong is found, and a common word is none.
            ("arbor neon", "harbor-neon"), ("BetaClaud", "beta-claude-next"), ("kodex", "wren-codex"), ("gpu ai", "gpu-ai-claude")] {
            assert!(matches!(agent_by_name(&store, &cfg, said), Named::Agent { seat: found, .. } if found == seat), "{said}");
        }
        assert!(matches!(agent_by_name(&store, &cfg, "attic"), Named::NoLead(name) if name == "attic"));
        for said in ["the front", "when", "nobody-7", "fleet-demohc-expert", "ghost-404", "one", "new", "anyone", "run", "them"] {
            assert!(matches!(agent_by_name(&store, &cfg, said), Named::Nobody), "{said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: reached-people: live global registry.json projects map is skipped and the project he names has no lead
    #[test]
    fn discover_projects_reads_global_registry_projects_map_and_skips_shelf() {
        let root = std::env::temp_dir().join(format!("voice-discover-reg-{}-{}", std::process::id(), super::super::call_record::now_epoch_ms()));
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
        // A project with no lead and no seat is on the shelf, and a lead keeps one open, whatever the scan says.
        let open: Vec<&str> = projects.values().filter(|p| !p.retired).map(|p| p.name.as_str()).collect();
        assert_eq!(open, ["fleet", "mill", "project-a-platform", "project-b-inc", "project-b-support"]);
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
        assert_eq!(active, ["alpha", "new-name", "worked"], "the voice names the population Home counts");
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
        let team = json!({"team": {"v": 1, "members": [{"seat": "fleet-demonc", "family": "claude", "role": "lead"}]}});
        std::fs::write(global.join("registry-authored.json"), json!({"projects": {"fleet-dev": team}}).to_string()).unwrap();
        let g = global.clone();
        let store = ChatStore::new(g.join("chat"), g);
        let one_name = discover_projects(&store, "fleet-demonc");
        assert_eq!(one_name.keys().map(String::as_str).collect::<Vec<_>>(), ["fleet-dev"], "the lead's own registered project is the fleet: nothing asks fleet or fleet-dev");
        assert_eq!(spoken_seat_label(&store, "fleet-demonc", "fleet-demonc"), "The fleet lead");
        // The word `fleet` is never lost: where the register holds no project the word answers, the invented one stands.
        std::fs::write(global.join("registry.json"), json!({"projects": {"wren": {"name": "wren"}}}).to_string()).unwrap();
        let wren = discover_projects(&store, "fleet-demonc");
        assert_eq!(wren.keys().map(String::as_str).collect::<Vec<_>>(), ["fleet", "wren"], "{wren:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
