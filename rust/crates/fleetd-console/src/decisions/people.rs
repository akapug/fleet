
use super::*;
use crate::people::{person, Listed};
use crate::press::{form, END};
use fleetd_chat::owner_cards::{sub, PressChat, OWN_WORDS};
use fleetd_chat::{agreement, ownerproof, store::ChatStore};
use fleetd_infra::outside::{HERE, PERSON};
use fleetd_room::people::{may, Of, Right, To};
use std::sync::MutexGuard;

/// So many answered ones stand under those that wait.
const ANSWERED: usize = 5;
const NOT_KNOWN: &str = "It can't be told now whether this still waits. Nothing was answered. Try again in a moment.";
const NOT_HIS: &str = "This does not wait for an answer of yours. Nothing was answered.";

impl DecisionStore {
    /// The cards as they read now, while the owner lets the people of a project answer; None while he does not, or while his
    /// settings do not say. Err: the cards do not read.
    fn peoples(&self) -> Result<Option<MutexGuard<'_, Cards>>, String> {
        let Ok(settings) = ChatSettings::new(&self.global_dir).try_snapshot() else { return Ok(None) };
        if !settings.flag(PEOPLE_ANSWER) { return Ok(None); }
        if let Some(why) = gone(&self.cards_path()) { return Err(why); }
        let mut cards = self.cards();
        cards.set_people_answer(&settings);
        cards.book.read()?;
        Ok(Some(cards))
    }

    /// What of these cards `who` reads on his own page, those that wait first; "" for none. `open`: unfolded.
    pub(crate) fn person_cards(&self, who: &Listed, open: bool) -> String {
        if who.grants.is_empty() { return String::new(); }
        let cards = match self.peoples() {
            Ok(Some(cards)) => cards,
            Ok(None) => return String::new(),
            Err(why) => {
                eprintln!("console: a person's page does not show the cards of a project: {why}");
                return r#"<p id="asked" class="notice warn">What your projects ask does not read now. Look again in a moment.</p>"#.to_owned();
            }
        };
        let (mut waits, mut over) = (Vec::new(), Vec::new());
        for row in cards.book.rows.values() {
            let Some(project) = cards.people_read(row) else { continue };
            let Some(me) = person(who, Of::Project(&project)) else { continue };
            let can = |to| may(&me, Right { to, of: Of::Project(&project) });
            if !can(To::ReadPage) { continue; }
            let verdict = sub(row, "verdict");
            if verdict.is_empty() {
                waits.push((sk(row, "ts"), drawn(row, &project, false, &waiting(row, &project, who.writes && can(To::AnswerCard)))));
            } else {
                let by = if sk(&sub(&verdict, "person"), "id") == me.id { "You".to_owned() } else { cards.answered_by(&verdict).unwrap_or_else(|| "The owner".to_owned()) };
                let what = if sk(&verdict, "choice") == OWN_WORDS { "in their own words".to_owned() } else { format!("<b>{}</b>", esc(&sk(&verdict, "label"))) };
                over.push((sk(&verdict, "ts"), drawn(row, &project, true, &format!("<p>{} answered: {what}, {}</p>", esc(&by), time(&sk(&verdict, "ts"))))));
            }
        }
        drop(cards);
        if waits.is_empty() && over.is_empty() { return String::new(); }
        waits.sort();
        over.sort_by(|a, b| b.cmp(a));
        let title = match waits.len() { 0 => "Answered lately".to_owned(), 1 => "1 question waits for an answer".to_owned(), n => format!("{n} questions wait for an answer") };
        let all: String = waits.iter().chain(over.iter().take(ANSWERED)).map(|(_, card)| card.as_str()).collect();
        format!(r#"<details id="asked"{}><summary>{title}</summary>{all}</details>"#, if open && !waits.is_empty() { " open" } else { "" })
    }

    /// His press on one of them: the answer of one of the project's people, which the card's record names and which its agent is
    /// told of in its own lane, as of a press over the line. Whoever presses second hears whose answer stands.
    pub(crate) fn person_answers(&self, who: &Listed, payload: &Row) -> (u16, Value) {
        let (id, label) = (field(payload, "id"), field(payload, "choice"));
        let Ok(Some(rev)) = parse_rev(payload.get("rev")) else { return err_json(400, "id, rev and choice are required") };
        if id.is_empty() || label.is_empty() { return err_json(400, "id, rev and choice are required"); }
        let mut cards = match self.peoples() {
            Ok(Some(cards)) => cards,
            Ok(None) => return err_json(403, NOT_HIS),
            Err(_) => return err_json(503, NOT_KNOWN),
        };
        let row = cards.book.rows.get(&id).cloned().unwrap_or_default();
        let Some(project) = cards.people_read(&row) else { return err_json(403, NOT_HIS) };
        let Some(me) = person(who, Of::Project(&project)).filter(|_| who.writes) else { return err_json(403, NOT_HIS) };
        // Before anything is written, so that a refusal after it is only ever that the agent was not told.
        let store = ChatStore::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global_dir);
        let Ok(Some(seed)) = agreement::load_machine_seed(&store) else { return err_json(503, NOT_KNOWN) };
        let row = match cards.answer_from_person(&id, &label, rev, &me, None) {
            Ok(row) => row,
            Err(Refused::Stale(_, now)) => return (409, json!({"error": "This reads differently by now. Nothing was answered: read it again.", "code": "stale_rev", "rev": now})),
            Err(Refused::Unavailable(_)) => return err_json(503, NOT_KNOWN),
            Err(_) if !may(&me, Right { to: To::AnswerCard, of: Of::Project(&project) }) => return err_json(403, format!("You can read this, not answer it. {}", answers_it(&project))),
            Err(why) => return err_json(409, cards.first_answer(&cards.book.rows.get(&id).cloned().unwrap_or_default()).unwrap_or_else(|| why.text().to_owned())),
        };
        let mut foreign = json!({"service": PERSON, "channel": HERE, "author": me.name, "remote_id": id, "person": ownerproof::person(&me)});
        crate::chat::of_project(&me, &mut foreign);
        let (asker, label) = (sk(&row, "asker"), sk(&sub(&row, "verdict"), "label"));
        let told = PressChat { store: &store, seed, who: me.name.clone(), place: format!("their own page of {HERE}"), key: format!("person-card/{id}/{rev}"), foreign, label: label.clone(), row: Mutex::default() };
        let end = match cards.deliver(&told, &id) {
            Ok(_) => format!("{asker} was told."),
            // It is answered; the owner's page says that its agent was not told, and sends it again.
            Err(why) => { eprintln!("console: the answer to card {id} did not reach {asker}: {}", why.text()); format!("{asker} could not be told yet; the owner sees that.") }
        };
        (200, json!({"ok": true, "id": id, "label": label, "said": format!("You answered: {label}. {end}")}))
    }
}

fn answers_it(project: &str) -> String { format!("An owner, an admin or a member of {project} answers it.") }

fn time(ts: &str) -> String { format!(r#"<time datetime="{0}">{0}</time>"#, esc(ts)) }

/// One card: what is asked, by whom and for which project, and `end`. An answered one is the question and its answer, the rest a press away.
fn drawn(row: &Row, project: &str, over: bool, end: &str) -> String {
    let says = |key: &str, label: &str| match sk(row, key) { said if said.trim().is_empty() => String::new(), said => format!(r#"<p class="sub">{label}: {}</p>"#, esc(&said)) };
    let story = format!(r#"<div class="ctx">{}</div>{}{}{}{}"#, esc(&sk(row, "context")), says("where", "Where"), says("takes", "How long"), says("if_not", "If nobody answers"), says("tried", "Tried before"));
    let (story, end) = if over { (end.to_owned(), format!("<details><summary>What was asked</summary>{story}</details>")) } else { (story, end.to_owned()) };
    format!(r#"<div class="node card" data-id="{}"><h3>{}</h3><p class="sub">{} asks for {}, {}</p>{story}{end}</div>"#,
        esc(&sk(row, "id")), esc(&sk(row, "title")), esc(&sk(row, "asker")), esc(project), time(&sk(row, "ts")))
}

/// Its choices: each a button for whoever may press, else its words alone.
fn waiting(row: &Row, project: &str, press: bool) -> String {
    let choices: String = options(row).iter().map(|o| {
        let label = esc(sk(o, "label").trim());
        let label = if press { format!(r#"<button type="submit" name="choice" value="{label}">{label}</button>"#) } else { format!("<b>{label}</b>") };
        let best = if o.get("recommended").and_then(Value::as_bool) == Some(true) { r#" <span class="pill ok">Recommended</span>"# } else { "" };
        format!("<p>{label} {}{best}</p>", esc(&sk(o, "consequence")))
    }).collect();
    if !press { return format!(r#"{choices}<p class="sub">You can read this. {}</p>"#, esc(&answers_it(project))); }
    let id = sk(row, "id");
    let fixed = json!({"id": id, "rev": fleetd_chat::owner_cards::card_rev(row)});
    format!("{}{choices}{END}", form(post::VERDICT, &format!("card:{id}"), &fixed))
}
