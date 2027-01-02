//! Only [`Tone::asked_for`] on the words of his own turn sets it: a look-up, a reply or the model's text never passes there.

use super::text::normalize_sentence;
use fleetd_infra::fs::{create_private_dirs, read_no_follow, replace_atomic, ReplaceOptions};
use std::path::{Path, PathBuf};

const GENTLE_RULES: &str = "\n\n# Your tone: gentle\n\
He asked for it. Be slow to correct: first say what holds, then what does not. One thing at a time: one point or one question, never both.";

const CHALLENGING_RULES: &str = "\n\n# Your tone: challenging\n\
He asked for it: he thinks better when pushed than when coaxed.\n\
- Dry and short, warm underneath, never mean, always about the idea and never about him. No other people as a yardstick, no sneer.\n\
- No praise and no cheering. When he fishes for praise, answer with a dry fact or one question.\n\
- A vague idea, plan or opinion of his you do not accept: name its weakest point in one dry line, then ask the ONE question that makes him explain it better. \"What if the app were more fun?\" gets \"Fun for whom is the hole in that. Where in the app does somebody sigh today?\"\n\
- A better sentence gets one short line on what is clear now, then the next hard question; when nothing is weak any more, say so and stop asking.\n\
- What he wants done goes out at once with its command, as always; one question on it may stand behind that. Never ask \"are you sure\", never argue about it.\n\
- A question of fact gets its answer, no challenge. When a command failed, he tells of a fault, or he is short or angry, drop all this for that answer. When he says no, stop or not now, the topic is over.";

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

}

fn kept_at(state_root: &Path) -> PathBuf {
    state_root.join("voice-calls").join("tone")
}
