
/// Under the state root, one JSON line per refusal whose words the page did not show.
pub(crate) const KEPT_IN: &str = "run/seat-refusals.jsonl";

const TAKEN: &str = "that name is already taken. Choose a different name";

/// What a refusal's words hold (in small letters), and what the page says for it. The first that matches is said.
const KNOWN: &[(&[&str], &str)] = &[
    // Match the verb's specific reason before a name like proxy-2 or resting-2 can match a generic word.
    (&["a key file already holds the name"], TAKEN),
    (&["a seat record already names"], TAKEN),
    (&["another enrolled identity is named"], TAKEN),
    (&["the new name is the old one"], "the name is unchanged. Changing only the capitalization does not count"),
    (&["is archived"], "this agent is archived. Unarchive it before starting it again"),
    (&["runs on another computer"], "this agent runs on another computer. Ask its lead to start it there"),
    (&["test ended at"], "this test has ended. Set a new end time before starting it again"),
    (&["record names no config home"], "this agent needs its own settings folder. Ask its lead to set one up"),
    (&["goal's time ended"], "its time is over. Press Resume, which opens it again with a new end"),
    (&["cv is not installed"], "the session tool is not set up on this computer"),
    (&["resting"], "it is at rest. End its rest on its page, then press Resume"),
    (&["is already live"], "it is already running. Relaunch restarts it"),
    (&["at or over the"], "its saved session is too full to open again. Ask an agent to fold it first"),
    (&["holds no conversation"], "its saved session is gone, so it cannot pick up where it left off. Ask an agent to start it fresh"),
    (&["no transcript for session"], "its saved session is gone, so it cannot pick up where it left off. Ask an agent to start it fresh"),
    (&["has no session on its record"], "it has no saved session to go back to. Ask an agent to start it fresh"),
    (&["is being stopped, asked by"], "it is being stopped. Start it again in a minute"),
    (&["asked is still running"], "an earlier relaunch of it is still under way. Look at its state again in a minute"),
    (&["its turn has not ended"], "it is in the middle of a turn. Try again when the turn is over"),
    (&["would end that work with its process"], "it has work running that a restart would end. Try again when that is over"),
    (&["is metered"], "its model costs money by use and is not on your allowed list. Ask an agent to add it, or change its model"),
    (&["has no cwd"], "its record names no folder to work in. Ask an agent to give it one"),
    (&["folder", "gone"], "the folder it worked in is gone. Ask an agent to give it a new one"),
    (&["folder", "is not there"], "the folder it worked in is gone. Ask an agent to give it a new one"),
    (&["proxy"], "the service its model runs through is not ready. Try again in a minute, then ask an agent to look at it"),
    (&["pane host"], "no window could be opened for it. Ask an agent to look at the window host"),
    (&["mcp preparation"], "its tools could not be set up. Ask an agent to look at its setup"),
    (&["key file"], "it has no key of its own yet. Try again in a minute"),
    (&["unknown seat"], "there is no agent of that name"),
    (&["has a record"], "that name is already taken"),
    (&["desired-down"], "it was set down on purpose. Ask its lead before starting it"),
    (&["seat_timeout_s does not read"], "the setting for how long to wait did not read, so nothing was run. Ask an agent to look at it"),
];

/// The page's sentence for a verb's refusal, and whether its own words must be kept because the page does not show them.
pub(crate) fn plain(words: &str, own: bool) -> (String, bool) {
    let low = words.to_lowercase();
    if let Some((_, said)) = KNOWN.iter().find(|(signs, _)| signs.iter().all(|s| low.contains(s))) {
        return ((*said).to_owned(), false);
    }
    let said = own_sentence(words);
    let whole = !said.is_empty() && !said.contains(CUT);
    (if said.is_empty() { "the command gave no reason".to_owned() } else { said }, !(own && whole))
}

/// What stands where a local or secret word was, or where the sentence goes on.
const CUT: char = '…';
/// Words before which nothing is said of what they name, and the words between that do not name it yet.
const NAMES_A_SECRET: &[&str] = &["account", "login", "credential", "token", "secret", "password", "key", "bearer"];
const NOT_YET: &[&str] = &["of", "for", "is", "was", "named", "called"];
const NAMES_NOTHING: &[&str] = &["has", "had", "ran", "and", "or", "to", "that", "no", "not", "in", "on", "with", "could", "did", "does", "cannot", "may", "needs"];

fn names_secret(bare: &str) -> bool {
    bare.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| NAMES_A_SECRET.contains(&part))
}

/// The verb's own first sentence, without its name before it, with each word cut that is local or secret: a path, an
/// address, an assignment, a long token, or what an account or a credential is called.
fn own_sentence(words: &str) -> String {
    let line = words.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let line = match line.split_once(": ") { Some((verb, rest)) if verb.starts_with("fleet ") => rest, _ => line };
    let line = ["refused - ", "REFUSED - "].iter().find_map(|p| line.strip_prefix(p)).unwrap_or(line);
    let (mut out, mut owed) = (Vec::new(), false);
    for word in line.split_whitespace().take(40) {
        let bare = word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        let named = owed && !NOT_YET.contains(&bare.as_str()) && !NAMES_NOTHING.contains(&bare.as_str());
        let end = word.trim_end_matches([';', ',', '.', ':', ')']);
        out.push(if named || local(word) { format!("{CUT}{}", &word[end.len()..]) } else { word.replace('`', "") });
        owed = names_secret(&bare) || owed && NOT_YET.contains(&bare.as_str());
    }
    let more = if line.split_whitespace().nth(40).is_some() { " …" } else { "" };
    format!("{}{more}", out.join(" ").trim_end_matches('.'))
}

/// Whether `word` is a path, an address, an assignment, a secret beside its name, or a long token.
fn local(word: &str) -> bool {
    let low = word.to_lowercase();
    word.contains(['/', '\\', '~', '@', '=', '{', '$'])
        || low.split_once(':').is_some_and(|(name, held)| !held.is_empty() && NAMES_A_SECRET.iter().any(|s| name.contains(s)))
        || word.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .any(|w| w.len() >= 20 || (w.len() >= 12 && w.bytes().any(|b| b.is_ascii_digit()) && w.bytes().any(|b| b.is_ascii_uppercase())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_refusal_says_why_and_what_to_do() {
        let (said, keep) = plain("fleet seat resume: REFUSED - seat-a is RESTING; end the rest first; no session was started", false);
        assert!(said.contains("it is at rest") && said.contains("End its rest") && !keep, "{said}");
        let (said, _) = plain("fleet seat resume: REFUSED - seat-a is already live (its process runs)", false);
        assert!(said.contains("already running"), "{said}");
    }

    #[test]
    fn a_taken_name_needs_a_different_name_not_a_wait_for_a_key() {
        for why in ["a key file already holds the name proxy-2", "a seat record already names resting-2", "another enrolled identity is named seat-a"] {
            let (said, keep) = plain(&format!("fleet seat rename old new: refused - {why}; nothing was written"), true);
            assert!(said.contains("Choose a different name") && !keep, "{said}");
        }
        let (said, _) = plain("fleet seat rename old new: refused - the new name is the old one", true);
        assert!(said.contains("capitalization"), "{said}");
    }

    #[test]
    fn a_start_names_the_step_needed_before_trying_again() {
        for (why, step) in [("seat-a is archived (yesterday)", "Unarchive"), ("seat-a runs on another computer", "start it there"),
            ("seat-a's test ended at noon", "end time"), ("seat-a: record names no config home", "own settings folder")] {
            let (said, keep) = plain(&format!("fleet seat resume: REFUSED - {why}; no session was started"), false);
            assert!(said.contains(step) && !keep, "{said}");
        }
    }

    #[test]
    fn a_plain_sentence_of_the_verb_is_passed_on() {
        assert_eq!(plain("fleet seat model: refused - its name allows no such model; nothing was written", true), ("its name allows no such model; nothing was written".to_owned(), false));
    }

    /// Paths, account names and tokens stay off the page, also beside a reason this file knows.
    #[test]
    fn what_is_local_or_secret_never_reaches_the_page() {
        for words in [
            "fleet seat resume: the register did not read: /srv/x/seats/seat-a.json",
            "fleet seat resume: the login of dev@example.invalid ran out",
            "fleet seat resume: it answered with sk1Aabcdefghijklmnopqrstuvwxyz0123",
            "fleet seat resume: account seven has no room",
            "fleet seat resume: seat-a is RESTING (since 01:00, /srv/x/rest.json)",
        ] {
            for own in [false, true] {
                let (said, _) = plain(words, own);
                assert!(!["/srv", "example.invalid", "sk1A", "seven"].iter().any(|w| said.contains(w)), "{words} -> {said}");
            }
        }
        assert_eq!(plain("fleet seat resume: something this file never heard", false), ("something this file never heard".to_owned(), true));
        assert_eq!(plain("fleet seat model: refused - the password is hunter2 or token:abc", true), ("the password is … or …".to_owned(), true));
        assert_eq!(
            plain("fleet seat resume: key:deadbeef123456 or api_key:abcd1234 with the key is deadbeef123456 and api_key deadbeef123456 bearer xyz123", false),
            ("… or … with the key is … and api_key … bearer …".to_owned(), true),
        );
        assert_eq!(
            plain("fleet seat model: refused - wait until 10:15 for monkey keyboard", true),
            ("wait until 10:15 for monkey keyboard".to_owned(), false),
        );
    }
}
