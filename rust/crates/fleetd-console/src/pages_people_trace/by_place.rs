
use super::*;
use crate::nodes_page::is_down;

struct NodeInfo<'a> {
    host: &'a str,
    also: &'a str,
    state: &'a str,
    is_local: bool,
    free_cores: Option<f64>,
    budget_cores: Option<f64>,
    running_jobs: Option<u64>,
    load: Option<f64>,
    threads: Option<f64>,
    ram_free_gb: Option<f64>,
    ram_total_gb: Option<f64>,
    gpu_count: usize,
    gpu_max_busy: Option<f64>,
    holds: usize,
    has_probe_error: bool,
}

impl<'a> NodeInfo<'a> {
    fn from_value(v: &'a Value) -> Self {
        let host = v["host"].as_str().map(str::trim).unwrap_or("");
        let also = v["also"].as_str().map(str::trim).unwrap_or("");
        let state = v["state"].as_str().map(str::trim).unwrap_or("");
        let is_local = v["executor"].as_str() == Some("local") || host.eq_ignore_ascii_case("local");
        let num = |x: &Value| x.as_f64().or_else(|| x.as_str().and_then(|s| s.parse().ok())).filter(|f| f.is_finite());
        let free_cores = num(&v["free"]["cores"]);
        let budget_cores = num(&v["budget_cores"]).filter(|b| *b > 0.0);
        let running_jobs = v["running"]["jobs"].as_u64().or_else(|| num(&v["running"]["jobs"]).map(|f| f.max(0.0).round() as u64));
        let load = num(&v["probe"]["load"]);
        let threads = num(&v["online_cpus"]).or_else(|| num(&v["threads"])).filter(|t| *t > 0.0);
        let ram_free_gb = num(&v["ram"]["free_gb"]);
        let ram_total_gb = num(&v["ram"]["total_gb"]).filter(|t| *t > 0.0);
        let gpus = v["gpu_cards"].as_array().map_or(&[][..], Vec::as_slice);
        let gpu_max_busy = gpus.iter().filter_map(|c| num(&c["busy_pct"])).reduce(f64::max);
        let holds = v["holds"].as_array().map_or(0, Vec::len);
        let has_probe_error = v["probe_error"].as_str().is_some_and(|s| !s.trim().is_empty());
        Self {
            host,
            also,
            state,
            is_local,
            free_cores,
            budget_cores,
            running_jobs,
            load,
            threads,
            ram_free_gb,
            ram_total_gb,
            gpu_count: gpus.len(),
            gpu_max_busy,
            holds,
            has_probe_error,
        }
    }

    fn down(&self) -> bool {
        !self.state.is_empty() && is_down(self.state)
    }

    fn matches_name(&self, name: &str) -> bool {
        fn short(s: &str) -> &str {
            s.split('.').next().unwrap_or(s)
        }
        let needle = name.trim();
        if needle.is_empty() {
            return false;
        }
        [self.host, self.also].iter().any(|cand| {
            !cand.is_empty()
                && (cand.eq_ignore_ascii_case(needle) || short(cand).eq_ignore_ascii_case(short(needle)))
        })
    }
}

struct House<'a> {
    name: String,
    node_anchor: Option<&'a str>,
    is_hub: bool,
    node: Option<NodeInfo<'a>>,
    seats: Vec<&'a AgentRow<'a>>,
}

impl<'a> House<'a> {
    fn trouble_count(&self) -> usize {
        self.seats.iter().filter(|r| is_trouble_seat(r)).count()
    }

    fn active_count(&self) -> usize {
        self.seats.iter().filter(|r| r.active_now() || r.restarts()).count()
    }

    fn quiet_count(&self) -> usize {
        self.seats.iter().filter(|r| is_quiet_seat(r)).count()
    }

    fn machine_trouble(&self) -> bool {
        self.node.as_ref().is_some_and(|n| n.down() || n.has_probe_error)
    }

    /// Worst / quietest houses come first:
    /// 0 = down/error machine or has a troubled/silent agent,
    /// 1 = all agents living here have gone quiet,
    /// 2 = active house (more quiet agents first, then hub, then name),
    /// 3 = empty healthy box (busier build boxes first, then name).
    fn sort_key(&self) -> (u8, usize, usize, bool, String) {
        let trouble = self.trouble_count();
        let active = self.active_count();
        let quiet = self.quiet_count();
        let rank = if self.machine_trouble() || trouble > 0 {
            0
        } else if !self.seats.is_empty() && active == 0 {
            1
        } else if !self.seats.is_empty() {
            2
        } else {
            3
        };
        let secondary = match rank {
            0 => usize::MAX - (usize::from(self.machine_trouble()) * 1000 + trouble),
            1 | 2 => usize::MAX - quiet,
            _ => usize::MAX - self.node.as_ref().and_then(|n| n.running_jobs).unwrap_or(0) as usize,
        };
        let tertiary = usize::MAX - self.seats.len();
        (rank, secondary, tertiary, !self.is_hub, self.name.to_ascii_lowercase())
    }
}

fn is_trouble_seat(r: &AgentRow<'_>) -> bool {
    r.needs_help() || is_proven_down(&r.state)
}

fn is_quiet_seat(r: &AgentRow<'_>) -> bool {
    !is_trouble_seat(r) && !r.active_now() && !r.restarts()
}

fn seat_order_in_house(r: &AgentRow<'_>) -> (u8, String) {
    let rank = if is_trouble_seat(r) {
        0
    } else if is_quiet_seat(r) {
        1
    } else {
        2
    };
    (rank, r.seat.to_ascii_lowercase())
}

fn nice_num(v: f64) -> String {
    if (v - v.round()).abs() < 0.05 {
        format!("{:.0}", v.round())
    } else {
        format!("{v:.1}")
    }
}

fn places_href(show: &str, project: &str, q: &str) -> String {
    let mut to = format!("?tab=places&show={}", qenc(show));
    if !project.is_empty() {
        let _ = write!(to, "&project={}", qenc(project));
    }
    if !q.is_empty() {
        let _ = write!(to, "&q={}", qenc(q));
    }
    to
}

fn seat_matches_filter(r: &AgentRow<'_>, project: &str, q_lower: &str) -> bool {
    let row_project = if r.project.is_empty() { NO_PROJECT } else { r.project.as_str() };
    let machine = r.raw["machine"].as_str().unwrap_or("");
    (project.is_empty() || row_project.eq_ignore_ascii_case(project))
        && (q_lower.is_empty()
            || format!("{} {} {} {} {} {}", r.seat, r.project, machine, r.program, r.family, r.word())
                .to_ascii_lowercase()
                .contains(q_lower))
}

fn render_busy_line(house: &House<'_>, nodes_available: bool) -> String {
    let Some(n) = &house.node else {
        if house.is_hub && !nodes_available {
            return String::new();
        }
        return if house.is_hub {
            r#"<p class="pl-busy">this computer</p>"#.to_owned()
        } else {
            r#"<p class="pl-busy">external machine · not in fab</p>"#.to_owned()
        };
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(jobs) = n.running_jobs {
        if jobs == 0 {
            parts.push("no build jobs".into());
        } else {
            parts.push(format!("{jobs} build job{} running", if jobs == 1 { "" } else { "s" }));
        }
    }
    if !n.state.is_empty() && n.state != "UP" {
        parts.push("no cores to offer".into());
    } else if let (Some(free), Some(budget)) = (n.free_cores, n.budget_cores) {
        parts.push(format!("{} of {} cores free", nice_num(free), nice_num(budget)));
    } else if let Some(free) = n.free_cores {
        parts.push(format!("{} cores free", nice_num(free)));
    }
    if let (Some(load), Some(threads)) = (n.load, n.threads) {
        let pct = load / threads * 100.0;
        if pct > 100.0 {
            parts.push(format!(r#"<span class="bad">{pct:.0}% load</span>"#));
        } else {
            parts.push(format!("{pct:.0}% load"));
        }
    } else if let Some(load) = n.load {
        parts.push(format!("load {load:.2}"));
    }
    if let (Some(free), Some(total)) = (n.ram_free_gb, n.ram_total_gb) {
        parts.push(format!("{} of {} GB RAM free", nice_num(free), nice_num(total)));
    }
    if n.gpu_count > 0 {
        let label = if n.gpu_count == 1 { "1 GPU".to_owned() } else { format!("{} GPUs", n.gpu_count) };
        match n.gpu_max_busy {
            Some(busy) => parts.push(format!("{label} ({:.0}% busy)", busy)),
            None => parts.push(label),
        }
    }
    if n.holds > 0 {
        parts.push(if n.holds == 1 { "1 hold".into() } else { format!("{} holds", n.holds) });
    }
    if n.has_probe_error {
        parts.push(r#"<span class="bad">probe error</span>"#.into());
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(r#"<p class="pl-busy">{}</p>"#, parts.join(" · "))
}

fn seat_state_tone(r: &AgentRow<'_>) -> &'static str {
    match r.word() {
        "Burning" | "Working" | "Listening" => " on",
        "Stuck" | "Walled" | "Down" | "Deaf" | "Cut off" | "Crashed" => " bad",
        "Not read" => " warn",
        _ if is_trouble_seat(r) => " warn",
        _ => "",
    }
}

fn draw_seat_tile(r: &AgentRow<'_>, out: &mut String) {
    let word = r.word();
    let tone = seat_state_tone(r);
    let tile_class = if is_trouble_seat(r) {
        if r.faults.iter().any(|f| f.tone == "bad") || is_proven_down(&r.state) {
            "pl-a bad"
        } else {
            "pl-a warn"
        }
    } else {
        "pl-a"
    };
    let face = if r.face.is_empty() {
        String::new()
    } else {
        format!("<i>{}</i> ", esc(&r.face))
    };
    let _ = write!(
        out,
        r#"<div class="{tile_class}" data-seat="{}"><p class="n"><b>{face}<a href="/seats?seat={}">{}</a></b><span class="s{tone}">{}</span></p>"#,
        esc(&r.seat),
        qenc(&r.seat),
        esc(&r.seat),
        esc(word),
    );
    let mut meta: Vec<String> = Vec::new();
    if !r.project.is_empty() {
        meta.push(esc(&r.project));
    }
    if r.last_str != "-" && !r.last_str.is_empty() {
        meta.push(format!("turn {}", esc(&r.last_str)));
    }
    if r.running.or(r.kids).is_some_and(|n| n > 0) {
        meta.push(esc(&crate::look_seats::helpers_said(&r.helpers())));
    }
    if !meta.is_empty() {
        let _ = write!(out, r#"<p class="meta">{}</p>"#, meta.join(" · "));
    }
    let wrong = r.wrong_cell();
    if !wrong.is_empty() {
        let _ = write!(out, r#"<p class="wr">{wrong}</p>"#);
    }
    out.push_str("</div>");
}

pub(super) fn draw(
    data: &PageData,
    all: &[AgentRow<'_>],
    (hand, query): (Hand<'_>, &Map<String, Value>),
    reads: &SeatsReads<'_>,
    now_s: f64,
    out: &mut String,
) {
    let show = match qstr(query, "show").as_str() {
        s @ ("active" | "help" | "all" | "archived") => s.to_owned(),
        _ => "all".to_owned(),
    };
    let project = qstr(query, "project");
    let q = qstr(query, "q");
    let q_lower = q.to_ascii_lowercase();
    let filtered_all: Vec<&AgentRow<'_>> = all.iter().filter(|r| seat_matches_filter(r, &project, &q_lower)).collect();
    let visible: Vec<&AgentRow<'_>> = filtered_all.iter().copied().filter(|r| is_shown(r, &show)).collect();

    // Filter bar: exact same SHOWS and is_shown counts as the Agents table, with All default here.
    out.push_str(r#"<div class="pl"><div class="ag-bar"><div class="chips">"#);
    let pills = [("all", "All"), ("active", "Active this hour"), ("help", "Needs help")];
    for (key, label) in pills.into_iter().chain((show == "archived").then_some(("archived", "Archived"))) {
        let count = filtered_all.iter().filter(|r| is_shown(r, key)).count();
        let _ = write!(
            out,
            r#"<a class="pill{}"{} href="{}">{label} <b>{count}</b></a>"#,
            if show == key { " ok" } else { "" },
            if show == key { r#" aria-current="true""# } else { "" },
            esc(&places_href(key, &project, &q)),
        );
    }
    let _ = write!(
        out,
        r#"</div><form class="ag-find" method="get" action="/seats"><input type="hidden" name="tab" value="places"><input type="hidden" name="show" value="{}">"#,
        esc(&show),
    );
    let projects: BTreeSet<&str> = all
        .iter()
        .filter(|r| !is_left_out(&r.state))
        .map(|r| if r.project.is_empty() { NO_PROJECT } else { r.project.as_str() })
        .collect();
    out.push_str(r#"<select name="project" aria-label="Project"><option value="">All projects</option>"#);
    for p in projects {
        let _ = write!(
            out,
            r#"<option{}>{}</option>"#,
            if p.eq_ignore_ascii_case(&project) { " selected" } else { "" },
            esc(p),
        );
    }
    let _ = write!(
        out,
        r#"</select><input name="q" value="{}" placeholder="Find an agent or place" aria-label="Find an agent or place"><button type="submit" class="pill">Find</button></form></div>"#,
        esc(&q),
    );

    let any_agent = !visible.is_empty();

    // Read cached /nodes data once (lazy; degrades cleanly if unreadable or unbound).
    let nodes_page = (reads.nodes)();
    let nodes_doc = nodes_page.as_ref().filter(|p| p.state != "unknown").and_then(|p| p.facts.get("document"));
    let nodes_available = nodes_doc.is_some();
    if any_agent {
        if let Some(p) = &nodes_page {
            if p.state == "unknown" {
                let why = p.sources.first().and_then(|s| s.why.as_deref()).unwrap_or("machines source unreadable");
                let _ = write!(
                    out,
                    r#"<p class="notice warn">Machines not read: {}. Agents are still grouped by their recorded place.</p>"#,
                    esc(why),
                );
            }
        }
    }

    let raw_nodes: Vec<NodeInfo<'_>> = nodes_doc
        .and_then(|d| d["nodes"].as_array())
        .into_iter()
        .flatten()
        .map(NodeInfo::from_value)
        .filter(|n| !n.host.is_empty())
        .collect();

    // Seed houses from fab nodes so every known machine has a canonical house (even empty build boxes).
    let mut houses: Vec<House<'_>> = Vec::new();
    let mut hub_idx: Option<usize> = None;
    for node in raw_nodes {
        let is_hub = node.is_local;
        let name = if is_hub {
            if !node.also.is_empty() {
                node.also.to_owned()
            } else if !node.host.eq_ignore_ascii_case("local") {
                node.host.to_owned()
            } else {
                "This computer".to_owned()
            }
        } else {
            node.host.to_owned()
        };
        let idx = houses.len();
        if is_hub && hub_idx.is_none() {
            hub_idx = Some(idx);
        }
        houses.push(House {
            name,
            node_anchor: Some(node.host),
            is_hub,
            node: Some(node),
            seats: Vec::new(),
        });
    }

    // Place every visible agent into its house (merging local hub seats cleanly into the hub house).
    for r in &visible {
        let machine = r.raw["machine"].as_str().map(str::trim).unwrap_or("");
        let target = if machine.is_empty() || machine.eq_ignore_ascii_case("local") {
            match hub_idx {
                Some(i) => i,
                None => {
                    let i = houses.len();
                    hub_idx = Some(i);
                    houses.push(House {
                        name: "This computer".to_owned(),
                        node_anchor: None,
                        is_hub: true,
                        node: None,
                        seats: Vec::new(),
                    });
                    i
                }
            }
        } else if let Some(i) = houses.iter().position(|h| {
            h.name.eq_ignore_ascii_case(machine) || h.node.as_ref().is_some_and(|n| n.matches_name(machine))
        }) {
            i
        } else {
            let i = houses.len();
            houses.push(House {
                name: machine.to_owned(),
                node_anchor: None,
                is_hub: false,
                node: None,
                seats: Vec::new(),
            });
            i
        };
        houses[target].seats.push(*r);
    }

    // Empty build boxes are shown in the unfiltered "all" view (or if the box itself is down/errored).
    let unfiltered = show == "all" && project.is_empty() && q.is_empty();
    houses.retain(|h| !h.seats.is_empty() || (unfiltered && h.node.is_some()) || (show == "help" && project.is_empty() && q.is_empty() && h.machine_trouble()));
    for h in &mut houses {
        h.seats.sort_by_key(|r| seat_order_in_house(r));
    }
    houses.sort_by_key(House::sort_key);

    let nobody = show != "archived" && q.is_empty() && project.is_empty() && all.iter().all(|r| is_left_out(&r.state));
    if houses.is_empty() && nobody && show != "help" {
        out.push_str(&look_home::no_agents(all.len() as u64));
    } else if houses.is_empty() {
        let _ = write!(
            out,
            r#"<p class="sub">{}</p>"#,
            if show == "help" { "No agent or machine needs help." } else { "No agent is in this list." },
        );
    } else {
        out.push_str(r#"<div class="pl-list">"#);
        for house in &houses {
            let trouble = house.trouble_count();
            let quiet = house.quiet_count();
            let active = house.active_count();
            let house_tone = if house.machine_trouble() || trouble > 0 {
                " bad"
            } else if !house.seats.is_empty() && active == 0 {
                " warn"
            } else {
                ""
            };
            let title = match house.node_anchor {
                Some(anchor) => format!(r#"<a href="/nodes#{}">{}</a>"#, esc(&qenc(anchor)), esc(&house.name)),
                None => esc(&house.name),
            };
            let hub_badge = if house.is_hub { r#" <span class="pill">fleet runs here</span>"# } else { "" };
            let state_badge = match house.node.as_ref().map(|n| n.state) {
                Some("UP") | None => String::new(),
                Some("") => r#" <span class="pill warn">state not read</span>"#.to_owned(),
                Some("MAINT") => r#" <span class="pill warn">in maintenance</span>"#.to_owned(),
                Some("VISITED") => r#" <span class="pill warn">visited</span>"#.to_owned(),
                Some(s) => format!(r#" <span class="pill {}">{}</span>"#, if is_down(s) { "bad" } else { "warn" }, esc(s)),
            };
            let mut summary_bits: Vec<String> = Vec::new();
            if house.seats.is_empty() {
                summary_bits.push("no agents".into());
            } else {
                summary_bits.push(format!("{} agent{}", house.seats.len(), if house.seats.len() == 1 { "" } else { "s" }));
                if trouble > 0 {
                    summary_bits.push(format!("{trouble} needs help"));
                }
                if quiet > 0 {
                    summary_bits.push(format!("{quiet} quiet"));
                }
            }
            let _ = write!(
                out,
                r#"<section class="pl-house{house_tone}" data-place="{}"><div class="pl-hd"><h3>{title}{hub_badge}{state_badge}</h3><span class="pl-cnt">{}</span></div>{}"#,
                esc(&house.name),
                summary_bits.join(" · "),
                render_busy_line(house, nodes_available),
            );
            if house.seats.is_empty() {
                out.push_str(r#"<p class="pl-empty">No agents live here.</p>"#);
            } else {
                out.push_str(r#"<div class="pl-seats">"#);
                for r in &house.seats {
                    draw_seat_tile(r, out);
                }
                out.push_str("</div>");
            }
            out.push_str("</section>");
        }
        out.push_str("</div>");
    }

    let mut foot: Vec<String> = Vec::new();
    let place_n = houses.len();
    let seat_n = visible.len();
    if any_agent {
        foot.push(format!(
            "{seat_n} agent{} in {place_n} place{}",
            if seat_n == 1 { "" } else { "s" },
            if place_n == 1 { "" } else { "s" },
        ));
    }
    let gone = all.iter().filter(|r| is_left_out(&r.state)).count();
    if gone > 0 && show != "archived" {
        foot.push(format!(r#"<a href="?tab=places&amp;show=archived">{gone} archived, gone or retired</a>"#));
    }
    let age_s = page_age_s(data);
    let read_at = UtcTimestamp::from_unix_parts(now_s as i64 - age_s as i64, 0)
        .map_or_else(String::new, |at| at.format_utc_seconds());
    foot.push(format!(r#"read <time datetime="{read_at}">{} ago</time>"#, ago_words(age_s)));
    let _ = write!(out, r#"<p class="sub">{}</p></div>"#, foot.join(" · "));
    if hand.signed_in {
        out.push_str(&same_cli(&["fleet seat list --json"]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn seats_page_data(records: Value) -> PageData {
        let mut d = PageData::ready(
            vec![crate::backing::SourceReport::ready("seat records", Path::new("/state/seats"), true, 0)],
            Map::new(),
        );
        d.facts.insert("records".into(), records);
        d
    }

    fn nodes_page_data(nodes: Value) -> PageData {
        let mut d = PageData::ready(
            vec![crate::backing::SourceReport::ready("fab capacity", Path::new("fab"), true, 0)],
            Map::new(),
        );
        d.facts.insert("document".into(), json!({"at": 1_798_000_000.0, "basis": "fab", "nodes": nodes}));
        d
    }

    fn draw_with(data: &PageData, nodes: Option<PageData>, query: Value) -> String {
        let reads = SeatsReads {
            tasks: &|| Ok(Vec::new()),
            open_rows: &|| None,
            lane: &|_| Value::Null,
            places: &Ok(Map::new()),
            pressed: &|_| None,
            chart: &|_| Err(String::new()),
            waits: &|| Ok(Vec::new()),
            nodes: &|| nodes.clone(),
            village: false,
            owner: "",
            ask_label: "",
            global: None,
        };
        let hand = Hand { door: None, can_dm: false, can_picture: false, signed_in: true, missing: None, press: false };
        draw_seats_page(data, hand, query.as_object().unwrap(), &fleetd_infra::time::Zone::utc(), &reads)
    }

    #[test]
    fn by_place_groups_machines_orders_quiet_first_matches_agents_counts_and_escapes() {
        let long_seat = "seat-with-a-very-long-unbroken-identifier-for-mobile-wrap-check-0123456789";
        let xss_machine = r#"box-<script>alert("x")</script>"#;
        let data = seats_page_data(json!([
            {"seat": "hub-worker", "face": "(o_o)", "state": "Working", "project": "fleet", "last_turn_age": 12, "running": 2, "cap": 4},
            {"seat": "hub-quiet", "face": "(-_-)", "state": "Asleep", "project": "fleet", "last_turn_age": 7200},
            {"seat": "quiet-box-seat", "face": "(u_u)", "state": "Asleep", "project": "garden", "machine": "quiet-box", "last_turn_age": 9000},
            {"seat": "down-seat", "face": "(x_x)", "state": "Crashed", "reason": "exited 1", "project": "fleet", "machine": "broken-box"},
            {"seat": long_seat, "face": "(^_^)", "state": "On another computer", "project": "kitchen", "machine": xss_machine, "last_turn_age": 30},
            {"seat": "gone-seat", "face": "", "state": "Archived", "project": "fleet"},
        ]));
        let nodes = nodes_page_data(json!([
            {"host": "local", "executor": "local", "also": "hub-box", "state": "UP", "budget_cores": 32.0, "free": {"cores": 20.0}, "running": {"jobs": 2}, "probe": {"load": 8.0}, "online_cpus": 32.0, "ram": {"free_gb": 64.0, "total_gb": 128.0}},
            {"host": "quiet-box", "state": "UP", "budget_cores": 16.0, "free": {"cores": 16.0}, "running": {"jobs": 0}},
            {"host": "broken-box", "state": "DOWN", "budget_cores": 16.0, "free": {"cores": 0.0}, "running": {"jobs": 0}, "probe_error": "ssh timeout"},
            {"host": "empty-builder", "state": "UP", "budget_cores": 64.0, "free": {"cores": 40.0}, "running": {"jobs": 3}, "gpu_cards": [{"name": "RTX", "busy_pct": 85.0}]},
        ]));

        let html = draw_with(&data, Some(nodes), json!({"tab": "places"}));
        let agents_html = draw_with(&data, None, json!({"show": "all"}));

        // Exact count parity with Agents tab: 5 living agents (Archived excluded from All, linked in footer).
        assert!(agents_html.contains("All <b>5</b>"), "agents tab All count: {agents_html}");
        assert!(html.contains("All <b>5</b>") && html.contains("5 agents in 5 places"), "places tab parity: {html}");
        assert!(html.contains("1 archived, gone or retired") && !html.contains("gone-seat"), "archived excluded: {html}");

        // House order: down/troubled first (broken-box), then all-quiet house (quiet-box), then active houses, then empty build box last.
        let pos = |place: &str| html.find(&format!(r#"data-place="{place}""#)).unwrap_or_else(|| panic!("missing place {place}: {html}"));
        let p_broken = pos("broken-box");
        let p_quiet = pos("quiet-box");
        let p_hub = pos("hub-box");
        let p_empty = pos("empty-builder");
        assert!(p_broken < p_quiet, "down/troubled house must precede quiet house");
        assert!(p_quiet < p_hub, "quiet house must precede active hub house");
        assert!(p_hub < p_empty, "active house must precede empty build box");

        // Busyness beside houses: empty build box shows its running jobs & GPU, hub merges local seats cleanly.
        assert!(html.contains("3 build jobs running") && html.contains("1 GPU (85% busy)") && html.contains("No agents live here."), "{html}");
        assert!(html.contains("2 build jobs running") && html.contains("20 of 32 cores free") && html.contains("64 of 128 GB RAM free"), "{html}");
        assert!(html.contains("hub-worker") && html.contains("hub-quiet"), "both local seats live in hub-box");

        // Long names + XSS escaping (zero raw script tag, external machine label).
        assert!(html.contains(long_seat), "{html}");
        assert!(!html.contains("<script>"), "raw script tag leaked: {html}");
        assert!(html.contains("box-&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;") && html.contains("external machine · not in fab"), "{html}");

        // Graceful fallback when /nodes source is unreadable: page still renders every agent grouped by place.
        let unread_nodes = PageData::unknown(crate::backing::SourceReport::unknown(
            "fab capacity",
            Path::new("fab"),
            true,
            "fab timed out",
        ));
        let fallback = draw_with(&data, Some(unread_nodes), json!({"tab": "places"}));
        assert!(fallback.contains("Machines not read: fab timed out"), "{fallback}");
        assert!(fallback.contains(r#"data-place="This computer""#) && fallback.contains("hub-worker") && fallback.contains("quiet-box-seat"), "{fallback}");
        assert!(!fallback.contains("three.js") && !fallback.contains("village"), "Slice 1 loads no village assets");
    }

    #[test]
    fn a_home_with_no_agent_says_so_once() {
        let unread = PageData::unknown(crate::backing::SourceReport::unknown("fab capacity", Path::new("fab"), true, "no machines yet"));
        let html = draw_with(&seats_page_data(json!([])), Some(unread.clone()), json!({"tab": "places"}));
        assert!(html.contains("You have no agents yet."), "{html}");
        assert!(!html.contains("Machines not read") && !html.contains("0 agents in 0 places"), "{html}");
        let one = draw_with(&seats_page_data(json!([{"seat": "a", "face": "", "state": "Working", "project": "p"}])), Some(unread), json!({"tab": "places"}));
        assert!(one.contains("Machines not read"), "{one}");
    }

    #[test]
    fn an_archived_only_roster_keeps_the_box_and_the_count() {
        let unread = PageData::unknown(crate::backing::SourceReport::unknown("fab capacity", Path::new("fab"), true, "no machines yet"));
        let archived = seats_page_data(json!([{"seat": "gone-seat", "face": "", "state": "Archived", "project": "fleet"}]));
        let html = draw_with(&archived, Some(unread), json!({"tab": "places", "show": "archived"}));
        assert!(html.contains("Machines not read"), "{html}");
        assert!(html.contains("1 agent in 1 place"), "{html}");
    }
}
