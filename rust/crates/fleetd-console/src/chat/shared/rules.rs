//! Who reads the house rules of a project whose rooms this Fleet keeps, and who changes one (crate::project_rules draws and
//! writes them): the owner of this computer from a device of his own, and whoever his list of people gives a role in it, as
//! himself and by that role alone (`fleetd_room::people::may`).

use super::*;
use crate::project_rules;
use fleetd_room::people::{may, Of, Right, To};

/// What an approved window, or a page nobody proved to be signed in, is told.
const HIS_OWN: &str = "Change a rule on your own phone or laptop, signed in. Nothing was set.";

impl ChatPage {
    /// Who has this project's rules before him: he, who may write in it, and whether he may change a rule. None: they are not his to read.
    fn rules_for(&self, by: &Eyes, project: &str) -> Option<(Reader, Vec<String>, bool)> {
        let key = fleetd_chat::owner_cards::registered_projects(self.store.fleet_global()).and_then(|projects| project_rules::key_of(&projects, project));
        let listed = self.listed_people();
        let can = |one: &crate::people::Listed, key: &str, to| crate::people::person(one, Of::Project(key)).is_some_and(|who| may(&who, Right { to, of: Of::Project(key) }));
        let changes = by.whose.is_owner() || {
            let one = listed.iter().find(|one| Viewer::of(&crate::people::someone(one)) == by.whose)?;
            // His role stands by the project's own key: another word for it is nobody's.
            if key.as_deref() != Some(project) || !can(one, project, To::ReadPage) { return None; }
            one.writes && can(one, project, To::SetRule)
        };
        let writers = listed.iter().filter(|one| key.as_deref().is_some_and(|key| can(one, key, To::Chat))).map(|one| one.id.clone());
        Some((self.reader(by)?, std::iter::once(OWNER.to_owned()).chain(writers).collect(), changes))
    }

    /// The Rules tab of `project` as whoever reads by these eyes has it; None where it is not his. `press`: his page may write.
    pub(crate) fn house_rules(&self, by: &Eyes, project: &str, press: bool) -> Option<String> {
        let (reader, writers, changes) = self.rules_for(by, project)?;
        let reader = project_rules::Reader { me: &reader.me, people: &reader.people, writers: &writers };
        Some(project_rules::draw(self.shared.get().map(|rooms| &rooms.shared), self.store.fleet_global(), project, &reader, press && changes))
    }

    /// A press on it. Who he is says his session, or the list: never what was sent.
    pub(crate) fn set_rule(&self, payload: &Map<String, Value>, from: Option<&Sender>) -> (u16, Value) {
        let Some(from) = from else { return err_json(403, HIS_OWN) };
        if from.is_his() && from.from == SentFrom::Hub { return err_json(403, HIS_DEVICE); }
        let project = trimmed_field(payload, "project");
        let Some((reader, writers, changes)) = self.rules_for(&self.eyes(&from.who), &project) else { return err_json(403, "This is not open to you. Nothing was set.") };
        if !changes { return err_json(403, format!("{} Nothing was set.", project_rules::OWNERS_ALONE)); }
        let Some(rooms) = self.shared.get() else { return err_json(404, "This Fleet keeps no room for this project. Nothing was set.") };
        project_rules::press(&rooms.shared, self.store.fleet_global(), &project, &project_rules::Reader { me: &reader.me, people: &reader.people, writers: &writers }, payload)
    }

    /// Where the house rules of this room's project stand for him, where this Fleet keeps the room.
    pub(crate) fn rules_at(&self, by: &Eyes, who: &crate::people::Listed, room: &str) -> Option<String> {
        let kept = by.open.as_ref()?.get(room).is_some_and(|open| open.kept);
        let grant = who.grants.iter().filter(|_| kept).find(|grant| crate::people::person(who, Of::Project(&grant.project)).is_some_and(|one| self.kept_rooms(&one, &grant.project).iter().any(|r| r == room)))?;
        Some(format!("/projects?project={}&tab={}", quote(&grant.project), project_rules::TAB))
    }
}
