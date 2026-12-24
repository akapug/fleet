
use crate::look;
use crate::registry::{page_by_key, Page};
use serde_json::{Map, Value};

/// One row of the menu. The row's own page is its first tab; `tabs` are the other pages it holds, by key, with the word
/// each tab reads. Every one keeps its own address.
pub struct Row {
    pub label: &'static str,
    /// The key of the page the row opens. Empty on Experimental, which opens a list and no page.
    pub page: &'static str,
    /// The own page's sections (`?tab=<key>`, the first at the bare address), drawn in the same strip before `tabs`. A
    /// page with sections calls [`strip`] itself, because only it knows its query.
    pub views: &'static [(&'static str, &'static str)],
    pub tabs: &'static [(&'static str, &'static str)],
}

/// The row whose pages are drawn as a closed list at the end of the menu.
pub const EXPERIMENTAL: &str = "Experimental";

/// The menu, left to right. The first row is the brand.
pub const ROWS: &[Row] = &[
    Row { label: "Home", page: "home", views: &crate::home_work::TABS, tabs: &[("health", "Health")] },
    Row { label: "On you", page: "on-you", views: &crate::decisions::TABS, tabs: &[] },
    Row { label: "Chat", page: "chat", views: &[], tabs: &[] },
    Row { label: "Activity", page: "activity", views: &crate::activity_page::TABS, tabs: &[("landed", "Land record"), ("signing", "Signing")] },
    Row { label: "Work", page: "work", views: crate::work_page::TABS, tabs: &[("projects", "Projects"), ("lanes", "Lanes"), ("burndown", "Burndown"), ("rainbow-compact", "Rainbow Compact")] },
    Row { label: "Agents", page: "seats", views: &crate::pages_people_trace::TABS, tabs: &[("sessions", "Sessions"), ("experts", "Experts")] },
    Row { label: "Machines", page: "nodes", views: &crate::nodes_page::TABS, tabs: &[("drives", "Disks")] },
    Row { label: "Capacity", page: "capacity", views: crate::capacity_page::TABS, tabs: &[("utilization", "Last 24 hours")] },
    Row { label: "Settings", page: "settings", views: &[], tabs: &[("models", "Models"), ("configs", "Skills"), ("features", "Features"), ("actuators", "Switches")] },
    Row {
        label: EXPERIMENTAL,
        page: "",
        views: &[],
        tabs: &[
            ("pulse", "Pulse"), ("big-asks", "Big asks"), ("whispers", "Whispers"), ("slice", "Slice"), ("fire", "Fire"),
            ("map", "Map"), ("sensors", "Seat sensors"), ("loop", "Loop"), ("trace", "Trace"), ("morning-trend", "Morning trend"),
        ],
    },
];

/// The pages held as a tab that have sections of their own, and those sections. Such a page draws one strip too, through
/// [`held_strip`]: its sections, then the way back to its row.
const HELD_VIEWS: &[(&str, &[(&str, &str)])] = &[("health", &crate::health_page::TABS), ("signing", &crate::pages_tail::SIGNING_TABS)];

const EXPERIMENTAL_VIEWS: &[(&str, &[(&str, &str)])] = &[
    ("whispers", &crate::pages_tail::WHISPERS_TABS),
    ("sensors", &crate::pages_sensors_util::SENSORS_TABS),
    ("fire", &crate::pages_b1::FIRE_TABS),
    ("trace", &crate::pages_people_trace::TRACE_TABS),
];

fn held_views(key: &str) -> Option<&'static [(&'static str, &'static str)]> {
    HELD_VIEWS.iter().find(|(page, _)| *page == key).map(|(_, views)| *views)
}

fn experimental_views(key: &str) -> Option<&'static [(&'static str, &'static str)]> {
    EXPERIMENTAL_VIEWS.iter().find(|(page, _)| *page == key).map(|(_, views)| *views)
}

/// The strip of an Experimental page's own sections: its tabs as links on `route`, `here.keep` carrying the rest of the
/// address (`since`, `seat`, `cat`, `hours`, `sort`, `only`, `quiet`, ...), so changing sections loses none of it. Empty for a page with none.
pub(crate) fn experimental_strip(key: &str, route: &str, here: Here<'_>) -> String {
    let (Some(page), Some(views)) = (page_by_key(key), experimental_views(key)) else { return String::new() };
    let links = view_links(Here { route, on: here.on, keep: here.keep }, views);
    look::strip(look::Heading::Page(page.title), &links)
}

/// The strip of a page in [`HELD_VIEWS`]. `on` is the section drawn; empty while the page shows one named record.
pub(crate) fn held_strip(key: &str, on: &str, board: bool) -> String {
    let (Some(row), Some(page), Some(views)) = (row_of(key), page_by_key(key), held_views(key)) else { return String::new() };
    let mut links = view_links(Here { route: page.path, on: Some(on), keep: "" }, views);
    links.push((row.path(board).to_owned(), row.label, false));
    look::strip(look::Heading::Page(page.title), &links)
}

/// Where the reader stands on the page that asks for its strip.
#[derive(Clone, Copy, Default)]
pub(crate) struct Here<'a> {
    /// The address he came by, which his section links keep.
    pub route: &'a str,
    /// The section shown; None when the page shows one thing that is in none of them.
    pub on: Option<&'a str>,
    /// The rest of his address (`range=7d&sort=load`, already encoded), carried by every section so that changing sections
    /// loses none of it.
    pub keep: &'a str,
}

/// A page's sections as links, the first at the page's bare address.
fn view_links(here: Here<'_>, views: &'static [(&'static str, &'static str)]) -> Vec<(String, &'static str, bool)> {
    views.iter().enumerate().map(|(i, (view, label))| {
        let tab = if i == 0 { String::new() } else { format!("tab={view}") };
        let ask = [tab.as_str(), here.keep].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("&");
        (if ask.is_empty() { here.route.to_owned() } else { format!("{}?{ask}", here.route) }, *label, here.on == Some(*view))
    }).collect()
}

impl Row {
    /// Whether `key` is the page this row opens, under any route that page answers.
    fn opens(&self, key: &str) -> bool {
        !self.page.is_empty() && (self.page == key || (self.page == crate::activity_page::PAGE.key && crate::activity_page::is_board(key)))
    }

    pub fn holds(&self, key: &str) -> bool {
        self.opens(key) || self.tabs.iter().any(|(page, _)| *page == key)
    }

    /// The registry's pages in this row, its own first.
    pub fn pages(&self) -> impl Iterator<Item = &'static Page> {
        std::iter::once(self.page).chain(self.tabs.iter().map(|(key, _)| *key)).filter_map(page_by_key)
    }

    /// The row's own page's address, when that page answers: Activity does only while the board's host file is there.
    fn own_path(&self, board: bool) -> Option<&'static str> {
        match page_by_key(self.page) {
            Some(page) => Some(page.path),
            None => (board && self.page == crate::activity_page::PAGE.key).then_some(crate::activity_page::PATH),
        }
    }

    /// Where the row goes: its own page, or on an install with no board the first of its tabs, never a 404.
    pub fn path(&self, board: bool) -> &'static str {
        self.own_path(board).or_else(|| self.pages().next().map(|page| page.path)).unwrap_or("/")
    }
}

/// The row that holds a page; None for a page no menu lists (/due-truth).
pub fn row_of(key: &str) -> Option<&'static Row> {
    ROWS.iter().find(|row| row.holds(key))
}

/// Whether the page draws its strip itself (see [`Row::views`] and [`HELD_VIEWS`]); the shell draws every other page's.
pub(crate) fn draws_own_strip(key: &str) -> bool {
    // /due-truth is on no menu and draws under Burndown's tabs.
    key == "due-truth" || held_views(key).is_some() || experimental_views(key).is_some()
        || row_of(key).is_some_and(|row| row.opens(key) && !row.views.is_empty())
}

/// The one tab strip of the page `key`, marking the section its address names (see [`strip_on`]).
pub(crate) fn strip(key: &str, route: &str, query: &Map<String, Value>, board: bool) -> String {
    let views = row_of(key).filter(|row| row.opens(key)).map_or(&[][..], |row| row.views);
    strip_on(key, Here { route, on: Some(look::tab_on(views, query)), keep: "" }, board)
}

/// The one tab strip of the page `key`: its row's sections and pages, each a plain link. Empty when the row has nothing
/// to switch between, and under Experimental, whose open menu is already the list.
pub(crate) fn strip_on(key: &str, here: Here<'_>, board: bool) -> String {
    let Some(row) = row_of(key).filter(|row| row.label != EXPERIMENTAL) else { return String::new() };
    let opens = row.opens(key);
    let mut links: Vec<(String, &str, bool)> = Vec::new();
    if let Some(own) = row.own_path(board) {
        let here = if opens { here } else { Here { route: own, ..Here::default() } };
        if row.views.is_empty() {
            links.push((here.route.to_owned(), row.label, opens));
        }
        links.extend(view_links(here, row.views));
    }
    for (tab, label) in row.tabs {
        if let Some(page) = page_by_key(tab) {
            links.push((page.path.to_owned(), *label, page.key == key));
        }
    }
    if links.len() < 2 {
        return String::new();
    }
    look::strip(if draws_own_strip(key) { look::Heading::Page(row.label) } else { look::Heading::Row(row.label) }, &links)
}
