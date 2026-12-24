//! Who is asked about a duty. Every page and obligation duty 5 opens on a layer or a kind of trouble takes its seat here:
//! the seat `incidents.board_owners` names for the duty while it can answer, else the lead, told why it came to them.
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

    /// Who `duty` asks: its named seat unless `away`, else `lead`. None: neither is named.
    pub fn ask(&self, duty: &str, away: &Away, lead: impl FnOnce() -> Option<String>) -> Option<Asked> {
        choose(duty, self.named(duty), away, lead)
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
    pub(crate) state_root: PathBuf,
    pub(crate) away: Away,
}

impl Duties {
    pub fn new(state_root: &Path, away: Away) -> Duties {
        Duties { state_root: state_root.to_path_buf(), away }
    }

    pub fn ask(&self, duty: &str, lead: impl FnOnce() -> Option<String>) -> Option<Asked> {
        Holders::read(&file_values(&self.state_root), now_secs()).ask(duty, &self.away, lead)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(values: Value, duty: &str, resting: &'static str, lead: &str) -> Option<Asked> {
        let away: Away = Arc::new(move |s| (s == resting).then(|| "resting".into()));
        Holders::read(values.as_object().unwrap(), 1.0).ask(duty, &away, || Some(lead.to_owned()))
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
