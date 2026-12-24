
/// Under the state root, one JSON line per refusal whose words the page did not show.
pub(crate) const KEPT_IN: &str = "run/seat-refusals.jsonl";

/// What a refusal's words hold (in small letters), and what the page says for it. The first that matches is said.
const KNOWN: &[(&[&str], &str)] = &[
    (&["resting"], "it is resting. End its rest on its page, then press Resume"),
    (&["is already live"], "it is already running. Relaunch restarts it"),
    (&["at or over the"], "its saved session is too full to open again. Ask an agent to fold it first"),
    (&["holds no conversation"], "its saved session is gone, so it cannot pick up where it left off. Ask an agent to start it fresh"),
    (&["no transcript for session"], "its saved session is gone, so it cannot pick up where it left off. Ask an agent to start it fresh"),
    (&["has no session on its record"], "it has no saved session to go back to. Ask an agent to start it fresh"),
    (&["asked is still running"], "an earlier relaunch of it is still under way. Look at its state again in a minute"),
    (&["its turn has not ended"], "it is in the middle of a turn. Try again when the turn is over"),
    (&["would end that work with its process"], "it has work running that a restart would end. Try again when that is over"),
    (&["is metered"], "its model costs money by use and is not on your allowed list. Ask an agent to add it, or change its model"),
    (&["has no cwd"], "its record names no folder to work in. Ask an agent to give it one"),
    (&["folder", "gone"], "the folder it worked in is gone. Ask an agent to give it a new one"),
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
    match own_sentence(words).filter(|_| own) {
        Some(said) => (said, false),
        None => ("the reason is unknown to this page".to_owned(), true),
    }
}

/// The verb's own first sentence, without its name before it, when nothing in it is local or secret: no path, no command,
/// no address, no account, no long token.
fn own_sentence(words: &str) -> Option<String> {
    let line = words.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = match line.split_once(": ") { Some((verb, rest)) if verb.starts_with("fleet ") => rest, _ => line };
    let line = ["refused - ", "REFUSED - "].iter().find_map(|p| line.strip_prefix(p)).unwrap_or(line);
    let low = line.to_lowercase();
    let local = line.contains(['/', '\\', '~', '`', '@', '=', '{', '$'])
        || ["account", "credential", "token", "secret", "password", "config", " home"].iter().any(|w| low.contains(w))
        || line.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
            .any(|w| w.len() >= 20 || (w.len() >= 12 && w.bytes().any(|b| b.is_ascii_digit()) && w.bytes().any(|b| b.is_ascii_uppercase())));
    (!local && !line.is_empty() && line.chars().count() <= 200).then(|| line.trim_end_matches('.').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_refusal_says_why_and_what_to_do() {
        let (said, keep) = plain("fleet seat resume: REFUSED - seat-a is RESTING; end the rest first; no session was started", false);
        assert!(said.contains("it is resting") && said.contains("End its rest") && !keep, "{said}");
        let (said, _) = plain("fleet seat resume: REFUSED - seat-a is already live (its process runs)", false);
        assert!(said.contains("already running"), "{said}");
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
        let (said, keep) = plain("fleet seat resume: something this file never heard", false);
        assert!(said.contains("unknown") && keep, "{said}");
    }
}
