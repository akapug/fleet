//! Only [`Tone::asked_for`] on the words of his own turn sets it: a look-up, a reply or the model's text never passes there.

use crate::voice_call::normalize_sentence;
use crate::voice_front::looks_like_action_request;
use crate::voice_stream::{hand_on, is_hold_phrase, takes_it_back, tells_a_fault, HandOn};
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use std::path::{Path, PathBuf};

/// The most words of one answer under the challenging tone.
const CHALLENGING_WORDS: usize = 40;

const GENTLE_RULES: &str = "\n\nTONE: GENTLE. The owner asked for it. Be slow to correct: first say what holds, then what does not.\n\
One thing at a time: one point or one question in an answer, never both and never a list.";

const CHALLENGING_RULES: &str = "\n\nTONE: CHALLENGING. The owner asked for it: you think better when pushed than when coaxed, he says of himself. It goes before the calm manner above.\n\
- Dry and short, warm underneath, never mean, never about him as a person: always about the idea. No other people as a yardstick for him, no sneer.\n\
- No praise and no cheering: no \"great\", no \"good idea\", no \"happy to help\". When he fishes for praise, answer with a dry fact or one question.\n\
- An idea, a plan or an opinion of his that is vague is not accepted: name its weakest point in one dry line, then ask the ONE question that makes him explain it better, and write no @ line. Two examples of the manner, in your own words each time: \"What if the app were more fun?\" gets \"Fun for whom is the hole in that. Where in the app does somebody sigh today?\" and \"The report could be smarter.\" gets \"Smarter is what people say before they know what is missing. Which decision did the last report fail to settle?\"\n\
- A better sentence gets one short line on what is clear now, then the next hard question; when nothing is weak any more, say so and stop asking.\n\
- What he wants done (\"I want ...\", \"we should ...\") the lead has already when you answer: you write only the one question.\n\
- His answer to such a question the lead gets too: again you write only the next short question, and no @ line.\n\
- Forty words at most, one question at most. No number that he did not say.\n\
- An order goes out at once with its @ line, as always. Never ask \"are you sure\" and never argue about it.\n\
- A question of fact gets its answer or its @look line, no challenge.\n\
- When a look-up failed, or he is short or angry, drop all this for that answer: plain, helpful, no edge.";

/// Stands after his words when the challenging tone rests for this one turn. The rules above stay as they are, so the
/// model's server keeps them warm.
const RESTS_NOTE: &str = "\n(For this answer drop the challenging tone: plain and helpful, no edge, no question that tests the owner.)";

/// Stands after a wish of his: the program hands it on and says so, the model has only the question.
const WISH_NOTE: &str = "\n(The lead has these words already. Write ONE short question, ten words at most and asking one thing, that makes the owner say it better, and nothing else: no other sentence, no @ line, no number that he did not say.)";

const PUT_OFF_NOTE: &str = "\n(The owner puts this off. Write ONE short dry question, ten words at most, that asks what stops him today, and nothing else: no @ line, no number that he did not say. You may name what he puts off if the talk or the sheet names it.)";

/// Stands after a second put-off right after a first: with no note here the challenging rules asked him again by themselves.
const PUT_OFF_AGAIN_NOTE: &str = "\n(The owner puts this off again. Accept it in one short line: no question, no @ line, no number that he did not say.)";

const MUSING_NOTE: &str = "\n(Only a thought: nothing to do and nothing to look up. One dry line at most, then ONE short question back to the owner, no @ line, no number that he did not say.)";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Tone {
    Gentle,
    #[default]
    Plain,
    Challenging,
}

impl Tone {
    const ALL: [Self; 3] = [Self::Gentle, Self::Plain, Self::Challenging];

    /// As it is written in the setting and in the file.
    fn word(self) -> &'static str {
        match self {
            Self::Gentle => "gentle",
            Self::Plain => "plain",
            Self::Challenging => "challenging",
        }
    }

    pub(crate) fn of_word(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.word() == word.trim())
    }

    /// The tone he set, if he ever did.
    pub(crate) fn kept(state_root: &Path) -> Option<Self> {
        let (bytes, _) = read_no_follow(&kept_at(state_root), 64, false).ok()?;
        Self::of_word(std::str::from_utf8(&bytes).ok()?)
    }

    pub(crate) fn keep(self, state_root: &Path) -> Result<(), String> {
        let path = kept_at(state_root);
        create_private_dirs(path.parent().unwrap_or(state_root)).map_err(|e| e.to_string())?;
        replace_atomic(&path, self.word().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
    }

    /// The tone he asks for, when that is all he says: "grinch on", "turn the grinch off, please", "be gentle".
    pub(crate) fn asked_for(utterance: &str) -> Option<Self> {
        const FILLER: &[&str] = &["hey", "okay", "ok", "please", "now", "turn", "switch", "put", "go", "the", "a", "mode", "tone", "with", "me", "again", "back", "to"];
        let norm = normalize_sentence(utterance);
        let said: Vec<&str> = norm.split(' ').filter(|w| !FILLER.contains(w)).collect();
        // His "grinch on" is heard as "Grinchon", "Grinch modon", "Grinchov": the letters count, not where the words part.
        let letters = said.concat();
        if let Some(rest) = letters.strip_prefix("grinch") {
            match rest.strip_prefix("mod").unwrap_or(rest) {
                "on" | "onthe" => return Some(Self::Challenging),
                "off" | "ov" | "of" => return Some(Self::Plain),
                _ => {}
            }
        }
        match said.join(" ").as_str() {
            "on grinch" | "be grinch" | "be challenging" | "challenging on" => Some(Self::Challenging),
            "off grinch" | "be plain" | "be normal" | "gentle off" | "challenging off" | "stop being gentle" => Some(Self::Plain),
            "gentle on" | "be gentle" | "be gentler" | "be more gentle" => Some(Self::Gentle),
            _ => None,
        }
    }

    /// What he hears when he has set it: six words at most.
    pub(crate) fn confirms(self) -> &'static str {
        match self {
            Self::Gentle => "Gentle it is.",
            Self::Plain => "Grinch off. Plain again.",
            Self::Challenging => "Grinch on. Make your case.",
        }
    }

    pub(crate) fn rules(self) -> &'static str {
        match self {
            Self::Gentle => GENTLE_RULES,
            Self::Plain => "",
            Self::Challenging => CHALLENGING_RULES,
        }
    }

    /// The tone of this one turn. The challenge rests for an order, a request or a question of his to somebody, a fault, "hold
    /// on", words he takes back, and an angry word: all of these go their way as without it.
    pub(crate) fn for_turn(self, his_words: &str, receivers: &[String]) -> Self {
        let rests = self == Self::Challenging
            && (hand_on(his_words, receivers) != HandOn::No
                || (looks_like_action_request(his_words, receivers) && !is_wish(his_words, receivers) && !is_musing(his_words))
                || tells_a_fault(his_words)
                || is_hold_phrase(his_words)
                || takes_it_back(his_words)
                || is_angry(his_words));
        if rests { Self::Plain } else { self }
    }

    /// What stands after his words in the prompt. `before`: what he said last; a put-off right after one is accepted, not asked again.
    pub(crate) fn note(self, his_words: &str, receivers: &[String], before: Option<&str>) -> &'static str {
        if self.for_turn(his_words, receivers) != self {
            RESTS_NOTE
        } else if self == Self::Challenging && is_wish(his_words, receivers) {
            WISH_NOTE
        } else if self == Self::Challenging && is_put_off(his_words) {
            if before.is_some_and(is_put_off) { PUT_OFF_AGAIN_NOTE } else { PUT_OFF_NOTE }
        } else if self == Self::Challenging && is_musing(his_words) {
            MUSING_NOTE
        } else {
            ""
        }
    }

    /// The most words of one answer, where the tone has a limit of its own.
    pub(crate) fn most_words(self) -> Option<usize> {
        (self == Self::Challenging).then_some(CHALLENGING_WORDS)
    }

    /// Under the challenging tone a "no", "stop", "drop it" or "I would rather not" is the end of it: these words, and no model is asked.
    pub(crate) fn ends_topic(self, his_words: &str) -> Option<&'static str> {
        const ENDS: &[&str] = &["no", "nope", "stop", "stop it", "stop that", "drop it", "drop that", "leave it", "let it go", "enough", "thats enough", "not now", "id rather not", "i would rather not", "i dont want to", "i do not want to"];
        const BESIDE: &[&str] = &["okay", "ok", "please", "thanks", "just"];
        if self != Self::Challenging {
            return None;
        }
        let said: Vec<String> = his_words.split(['.', ',', ';', '!', '\u{2014}']).map(normalize_sentence).filter(|c| !c.is_empty() && !BESIDE.contains(&c.as_str())).collect();
        let ends = |clause: &String| {
            let words: Vec<&str> = clause.split(' ').filter(|w| !BESIDE.contains(w)).collect();
            let words = words.join(" ");
            ENDS.contains(&words.strip_prefix("no ").unwrap_or(&words))
        };
        (!said.is_empty() && said.iter().all(ends)).then_some("Fine. Dropped.")
    }

    /// A sentence of the model that the challenging tone does not say: bare praise, and "are you sure".
    pub(crate) fn withholds(self, sentence: &str) -> bool {
        const PRAISE: &[&str] = &[
            "great", "good idea", "good question", "good point", "good job", "good thinking", "nice", "excellent", "awesome", "amazing", "perfect", "wonderful",
            "fantastic", "brilliant", "love it", "i love", "well done", "happy to help", "im happy to help", "glad to help", "im glad", "thats great", "thats a great",
            "thats a good", "what a great", "sounds great", "sounds good",
        ];
        let said = normalize_sentence(sentence);
        self == Self::Challenging
            && (said.contains("are you sure")
                || (said.split(' ').count() <= 6 && PRAISE.iter().any(|p| said.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')))))
    }
}

fn kept_at(state_root: &Path) -> PathBuf {
    state_root.join("voice-calls").join("tone")
}

/// "I want to make it better", "we should have a map": this is how he gives most of his orders. The lead gets it at once, and he
/// is asked back beside that. "Please ..." and "I need ..." are plain requests, and what he wants to see is answered.
pub(crate) fn is_wish(utterance: &str, receivers: &[String]) -> bool {
    let norm = format!(" {} ", normalize_sentence(utterance));
    let holds = |cues: &[&str]| cues.iter().any(|c| norm.contains(c));
    looks_like_action_request(utterance, receivers)
        && !is_musing(utterance)
        && holds(&[" i want ", " we should "])
        && !holds(&[" please ", " make sure ", " making sure ", " have them ", " i need ", " i want you to ", " i want to see ", " i want to hear "])
}

/// Whether his answer to the question he was asked back says something the lead can use. In doubt it does.
pub(crate) fn says_more(utterance: &str) -> bool {
    const NOTHING: &[&str] = &["i dont know", "i do not know", "no idea", "not sure", "im not sure", "i have no idea"];
    let norm = normalize_sentence(utterance);
    norm.split(' ').count() >= 4 && !utterance.trim_end().ends_with('?') && !NOTHING.iter().any(|n| norm.starts_with(n))
}

/// Every sentence of it is a thought with nothing to do in it: "I wonder whether ...", "what if ...", "maybe ... some day". He is
/// asked back and nobody is woken. In doubt it is none.
pub(crate) fn is_musing(utterance: &str) -> bool {
    const LEADS_IN: &[&str] = &["so", "well", "hmm", "hm", "um", "uh", "and", "but", "okay", "ok"];
    const STARTS: &[&str] = &["i wonder ", "im wondering ", "i was wondering ", "what if "];
    let muses = |sentence: &String| {
        let words: Vec<&str> = sentence.split(' ').skip_while(|w| LEADS_IN.contains(w)).collect();
        let norm = format!("{} ", words.join(" "));
        let some_day = [" some day ", " someday ", " one day ", " at some point "].iter().any(|c| norm.contains(c));
        STARTS.iter().any(|s| norm.starts_with(s)) || (some_day && (norm.starts_with("maybe ") || norm.starts_with("perhaps ") || norm.contains(" maybe ")))
    };
    let mut said = utterance.split(['.', '?', '!', ';']).map(normalize_sentence).filter(|s| !s.is_empty()).peekable();
    said.peek().is_some() && said.all(|s| muses(&s))
}

/// He says of himself that he does something later: "I'll do it tomorrow". Nobody else is asked to do anything with it
/// (an order or a request rests the challenge before this is read).
fn is_put_off(utterance: &str) -> bool {
    const HIMSELF: &[&str] = &[" i will ", " ill ", " let me ", " i am going to ", " im going to "];
    const LATER: &[&str] = &[" tomorrow ", " later ", " next week ", " some other day ", " not today ", " at some point "];
    !utterance.trim_end().ends_with('?')
        && !looks_like_action_request(utterance, &[])
        && utterance.split(['.', '!', '?', ';']).any(|sentence| {
            let said = format!(" {} ", normalize_sentence(sentence));
            HIMSELF.iter().any(|w| said.contains(w)) && LATER.iter().any(|w| said.contains(w)) && !said.contains(" let me know ")
        })
}

fn is_angry(utterance: &str) -> bool {
    const CUES: &[&str] = &[
        " fuck ", " fucking ", " fucked ", " shit ", " bullshit ", " damn ", " dammit ", " goddamn ", " wtf ", " shut up ", " sick of ", " fed up ", " pissed ", " angry ",
        " annoyed ", " annoying ", " not in the mood ", " just answer ", " just do it ", " for gods sake ",
    ];
    let norm = format!(" {} ", normalize_sentence(utterance));
    CUES.iter().any(|c| norm.contains(c))
}
