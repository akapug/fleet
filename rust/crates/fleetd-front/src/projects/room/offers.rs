
use super::*;

/// PROJECT, the line's name, and whether these names come in or go out.
pub(super) type Asked<'a> = (&'a str, Option<&'a str>, Option<(bool, &'a str)>);

pub(super) fn words(args: &[String]) -> Option<Asked<'_>> {
    let (project, mut rest) = args.split_first()?;
    let line = rest.first().and_then(|word| word.strip_prefix("key="));
    if line.is_some() {
        rest = &rest[1..];
    }
    match rest {
        [] => Some((project, line, None)),
        [verb, names] if verb == "add" || verb == "drop" => Some((project, line, Some((verb == "add", names)))),
        _ => None,
    }
}

impl Here<'_> {
    /// Whether the caller may offer whom `join` names and the line that stood, `had`, did not; and where somebody new may call
    /// now, all whom it names: their own project said yes to the list of before. A name is not echoed: it may be a key pasted there.
    pub(super) fn may_offer(&self, any: bool, join: &Join, had: Option<&Join>) -> Result<(), String> {
        let named = |name: &String| had.is_some_and(|had| had.agents.contains(name));
        let wider = !any && had.is_some_and(|had| join.callers.widens(&had.callers));
        let new: Vec<&String> = join.agents.iter().filter(|name| wider || !named(name)).collect();
        if new.is_empty() {
            return Ok(());
        }
        let seats = fleetd_line::offered(self.state_root, self.global, join).ok_or("the list of agents did not read; nothing was changed")?;
        for name in new {
            let (seat, of) = seats.iter().find(|(seat, _)| seat.eq_ignore_ascii_case(name)).ok_or("one of the names in agents is no agent that stands on this computer: `fleet seat list` shows who does, `fleet room agents PROJECT` whom the line names; nothing was changed")?;
            match of {
                None if named(name) => {}
                None => return Err(format!("{seat} is an agent of {} and can be called there without it; nothing was changed", join.project)),
                Some(of) if !any => drop(may_change(self.layers, self.global, of, "agents in rooms at other homes", "the owner", self.call.caller)?),
                Some(_) => {}
            }
        }
        Ok(())
    }

    pub(super) fn agents(&self, project: &str, name: Option<&str>, change: Option<(bool, &str)>) -> Result<Vec<String>, String> {
        let at = self.place(project, name)?;
        let (project, line, any) = (at.project.as_str(), &at.line, at.any);
        let shown = |line: &Join| {
            let said = fleetd_line::said(self.state_root, self.global, line).unwrap_or_else(|| format!("only the agents of {project} can be called there"));
            Ok(vec![format!("{project} at {}: {said}", line.url)])
        };
        let Some((add, names)) = change else { return shown(line) };
        let names = fleetd_line::names(names).ok_or("NAME[,NAME] names agents as their seats are called; nothing was changed")?;
        let is = |name: &String, list: &[String]| list.iter().any(|one| one.eq_ignore_ascii_case(name));
        let mut next = line.clone();
        if add {
            next.agents.extend(names.into_iter().filter(|name| !is(name, &line.agents)));
            self.may_offer(any, &next, Some(line))?;
        } else {
            next.agents.retain(|name| !is(name, &names));
        }
        if next.agents.len() == line.agents.len() {
            return Err(format!("{}; nothing was changed", if add { "they can be called there already" } else { "none of them is in its list" }));
        }
        // One write, so the line never stands without its word; the new one goes on where the old one ended.
        let was: Vec<String> = self.lines()?.into_iter().filter(|(_, one)| one.name == line.name).map(|(word, _)| word).collect();
        if was.is_empty() {
            return Err(format!("{project} has a room of this Fleet's own alone, and no word in {SETTING} to put them in; nothing was changed"));
        }
        let word = [spelled(&next, None)];
        let opts = SetOpts { because: "fleet room agents", word_edit: Some(WordEdit { add: &word, drop: &was }), ..SetOpts::default() };
        match self.settings().set_key(SETTING, fleetd_store::settings::val::from_serde(&Value::Null), self.call.caller_text("name").unwrap_or(""), &opts, &|_| Ok(())) {
            WriteResult::Wrote { .. } => shown(&next),
            WriteResult::Refused(why) | WriteResult::AdmitDenied(why) => Err(format!("{SETTING} was not written: {why}")),
            _ => Err(format!("{SETTING} was not written; say it again")),
        }
    }
}
