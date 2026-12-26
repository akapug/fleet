//! Who is asked about a duty. Every page and obligation duty 5 opens on a layer or a kind of trouble takes its seat here:
//! the seat `incidents.board_owners` names for the duty, else the keeper of the code that does it (`CODE`), while that seat
//! can answer; else the lead, told why it came to them.
//!
//! The duty words: `layer:<name>` for each stack layer (`layer:release` is another name of `layer:live`; `layer:land` also
//! takes the keeper's red-main pages, `layer:hub` the births storm and rise, `layer:work` the settings debt), `sensors`,
//! `heal`, `afteronly`, and `thread:<key or source>` (threads.rs). A key that named one duty's seat before the table did
//! (`OLD_KEYS`) is still read, under the table's word.

use crate::settings::{file_values, now_secs};
use fleetd_infra::{duties, settings_until};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const OLD_KEYS: [(&str, &str); 5] = [
    ("stack.tokens.owner", "layer:tokens"),
    ("stack.comms.owner", "layer:comms"),
    ("stack.memory.owner", "layer:memory"),
    ("stack.esteem.owner", "layer:esteem"),
    ("bones.afteronly.page_seat", "afteronly"),
];

/// The code of each duty, by which the seat records say whose it is (fleetd-seats realms.rs). A duty with no line has no one
/// place in the code: the lead's until `incidents.board_owners` names a seat.
const CODE: [(&str, &str); 11] = [
    ("layer:hub", "rust/crates/fleetd-bones/src/stack_pass"),
    ("layer:fab", "rust/crates/fleetd-fab"),
    ("layer:land", "rust/crates/fleetd-land"),
    ("layer:live", "rust/crates/fleetd-release"),
    ("layer:tokens", "rust/crates/fleetd-planner"),
    ("layer:comms", "rust/crates/fleetd-chat"),
    ("layer:memory", "rust/crates/fleetd-hooks"),
    ("layer:work", "rust/crates/fleetd-store/src/settings"),
    ("sensors", "rust/crates/fleetd-bones/src/sensors.rs"),
    ("heal", "rust/crates/fleetd-bones/src/heal.rs"),
    ("afteronly", "rust/crates/fleetd-bones/src/afterloss.rs"),
];

/// Whose a path is, by the seat records; the front binds it (`Bones::bind_keeper`). None: nobody's.
pub type Keeper = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Why a seat cannot answer now, in a word or two ("resting", "walled", "gone"); None: it can, or nothing says it cannot.
pub type Away = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The seat a page asks. `why` is set when the duty names another seat, which cannot answer now.
#[derive(Clone, Debug, PartialEq)]
pub struct Asked {
    pub seat: String,
    pub why: Option<String>,
}

impl Asked {
    /// `text`, with why it came to this seat when that is not the duty's own.
    pub fn say(&self, text: &str) -> String {
        self.why.as_ref().map_or_else(|| text.to_owned(), |why| format!("{text}\n{why}"))
    }
}

/// {duty: seat} as the settings name them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Holders(BTreeMap<String, String>);

impl Holders {
    pub fn read(values: &Map<String, Value>, now: f64) -> Holders {
        let at = |key: &str| settings_until::over(values, key, now);
        let mut out: BTreeMap<String, String> = OLD_KEYS.iter()
            .filter_map(|(key, duty)| Some(((*duty).to_owned(), duties::seat_word(at(key)?.as_str()?)?)))
            .collect();
        let mut table = duties::parse(at(duties::SETTING));
        if let Some(seat) = table.remove("layer:release") {
            table.entry("layer:live".into()).or_insert(seat);
        }
        out.extend(table);
        Holders(out)
    }

    pub fn named(&self, duty: &str) -> Option<&str> {
        self.0.get(duty).map(String::as_str)
    }
}

/// The one choice. With nobody to stand in, the named seat is asked still: a page it reads late beats one nobody gets.
pub fn choose(duty: &str, named: Option<&str>, away: &Away, lead: impl FnOnce() -> Option<String>) -> Option<Asked> {
    let lead = || lead().filter(|s| !s.is_empty());
    let Some(named) = named else { return Some(Asked { seat: lead()?, why: None }) };
    let own = || Asked { seat: named.to_owned(), why: None };
    let Some(state) = away(named) else { return Some(own()) };
    Some(match lead() {
        Some(seat) if !seat.eq_ignore_ascii_case(named) => {
            Asked { seat, why: Some(format!("This came to you because the seat that holds {duty} is {state}.")) }
        }
        _ => own(),
    })
}

/// The choice over the settings as they read at each ask (`Bones::duties`).
#[derive(Clone)]
pub struct Duties {
    state_root: PathBuf,
    away: Away,
    keeper: Keeper,
}

impl Duties {
    pub fn new(state_root: &Path, away: Away, keeper: Keeper) -> Duties {
        Duties { state_root: state_root.to_path_buf(), away, keeper }
    }

    pub fn ask(&self, duty: &str, lead: impl FnOnce() -> Option<String>) -> Option<Asked> {
        self.ask_by(&Holders::read(&file_values(&self.state_root), now_secs()), duty, None, lead)
    }

    /// Who `duty` asks: the seat `holders` names, else the keeper of its code, else `or`, unless away; else `lead`. None:
    /// nobody is named.
    pub(crate) fn ask_by(&self, holders: &Holders, duty: &str, or: Option<&str>, lead: impl FnOnce() -> Option<String>) -> Option<Asked> {
        let kept = || (self.keeper)(CODE.iter().find(|(name, _)| *name == duty)?.1);
        let named = holders.named(duty).map(str::to_owned).or_else(kept);
        choose(duty, named.as_deref().or(or), &self.away, lead)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(values: Value, duty: &str, resting: &'static str, lead: &str) -> Option<Asked> {
        let away: Away = Arc::new(move |s| (s == resting).then(|| "resting".into()));
        let keeper: Keeper = Arc::new(|path| (path == "rust/crates/fleetd-chat").then(|| "seat-c".into()));
        Duties::new(Path::new(""), away, keeper).ask_by(&Holders::read(values.as_object().unwrap(), 1.0), duty, None, || Some(lead.to_owned()))
    }

    #[test]
    fn a_duty_asks_its_holder_and_the_lead_only_while_the_holder_is_away() {
        let own = |seat: &str| Some(Asked { seat: seat.into(), why: None });
        let table = json!({"incidents.board_owners": ["gate:2=seat-g", "Layer:Hub=@seat-h", "layer:release=seat-r"],
            "bones.afteronly.page_seat": "seat-a", "stack.tokens.owner": "seat-t"});
        assert_eq!(asked(table.clone(), "layer:hub", "", "lead"), own("seat-h"));
        assert_eq!(asked(table.clone(), "layer:live", "", "lead"), own("seat-r"), "release is another name of live");
        assert_eq!(asked(table.clone(), "afteronly", "", "lead"), own("seat-a"), "an older key is read still");
        assert_eq!(asked(table.clone(), "layer:tokens", "", "lead"), own("seat-t"));
        assert_eq!(asked(table.clone(), "layer:fab", "", "lead"), own("lead"), "no holder is named");
        assert_eq!(asked(table.clone(), "layer:comms", "", "lead"), own("seat-c"), "the keeper of its code");
        assert_eq!(asked(table.clone(), "layer:comms", "seat-c", "lead").unwrap().seat, "lead");
        assert_eq!(asked(table.clone(), "layer:hub", "seat-h", ""), own("seat-h"), "nobody stands in");
        let to_lead = asked(table, "layer:hub", "seat-h", "lead").unwrap();
        assert_eq!(to_lead.seat, "lead");
        let said = to_lead.say("the page");
        assert!(said.contains("holds layer:hub is resting") && !said.contains("seat-h"), "{said}");
        let both = json!({"incidents.board_owners": ["afteronly=seat-new"], "bones.afteronly.page_seat": "seat-old"});
        assert_eq!(asked(both, "afteronly", "", "lead"), own("seat-new"), "the table wins over the older key");
        assert_eq!(asked(json!({}), "layer:hub", "", "lead"), own("lead"));
        assert_eq!(asked(json!({}), "layer:hub", "", ""), None);
    }
}
