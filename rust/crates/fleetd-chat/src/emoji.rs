//! Shortcodes in a row's text (gen3 fleetd/chatread/emoji.py `MAP`, `expand`): `:fire:` becomes 🔥 once, at post time, so the
//! stored text is the expanded truth on every surface. An unknown shortcode passes untouched (it may be prose, as `:this:`).

/// gen3's MAP, in its order.
const MAP: &[(&str, &str)] = &[
    ("smile", "😄"), ("grin", "😁"), ("joy", "😂"), ("rofl", "🤣"), ("slight_smile", "🙂"),
    ("upside_down", "🙃"), ("wink", "😉"), ("blush", "😊"), ("innocent", "😇"), ("heart_eyes", "😍"),
    ("star_struck", "🤩"), ("yum", "😋"), ("zany", "🤪"), ("hugs", "🤗"), ("thinking", "🤔"),
    ("shush", "🤫"), ("neutral", "😐"), ("expressionless", "😑"), ("smirk", "😏"), ("unamused", "😒"),
    ("roll_eyes", "🙄"), ("grimacing", "😬"), ("relieved", "😌"), ("pensive", "😔"), ("sleepy", "😪"),
    ("sleeping", "😴"), ("zzz", "💤"), ("mask", "😷"), ("dizzy_face", "😵"), ("exploding_head", "🤯"),
    ("cowboy", "🤠"), ("partying", "🥳"), ("sunglasses", "😎"), ("nerd", "🤓"), ("monocle", "🧐"),
    ("confused", "😕"), ("worried", "😟"), ("open_mouth", "😮"), ("astonished", "😲"), ("flushed", "😳"),
    ("pleading", "🥺"), ("cry", "😢"), ("sob", "😭"), ("scream", "😱"), ("disappointed", "😞"),
    ("sweat", "😓"), ("sweat_smile", "😅"), ("weary", "😩"), ("tired", "😫"), ("yawning", "🥱"),
    ("triumph", "😤"), ("angry", "😠"), ("rage", "😡"), ("skull", "💀"), ("clown", "🤡"),
    ("ghost", "👻"), ("alien", "👽"), ("robot", "🤖"), ("wave", "👋"), ("raised_hand", "✋"),
    ("ok_hand", "👌"), ("v", "✌️"), ("crossed_fingers", "🤞"), ("metal", "🤘"), ("call_me", "🤙"),
    ("point_left", "👈"), ("point_right", "👉"), ("point_up", "👆"), ("point_down", "👇"), ("thumbsup", "👍"),
    ("+1", "👍"), ("thumbsdown", "👎"), ("-1", "👎"), ("fist", "✊"), ("clap", "👏"),
    ("raised_hands", "🙌"), ("handshake", "🤝"), ("pray", "🙏"), ("salute", "🫡"), ("muscle", "💪"),
    ("writing_hand", "✍️"), ("eyes", "👀"), ("brain", "🧠"), ("heart", "❤️"), ("orange_heart", "🧡"),
    ("yellow_heart", "💛"), ("green_heart", "💚"), ("blue_heart", "💙"), ("purple_heart", "💜"), ("black_heart", "🖤"),
    ("white_heart", "🤍"), ("broken_heart", "💔"), ("two_hearts", "💕"), ("sparkling_heart", "💖"), ("100", "💯"),
    ("boom", "💥"), ("dash", "💨"), ("sweat_drops", "💦"), ("fire", "🔥"), ("star", "⭐"),
    ("star2", "🌟"), ("sparkles", "✨"), ("zap", "⚡"), ("sun", "☀️"), ("moon", "🌙"),
    ("rainbow", "🌈"), ("snowflake", "❄️"), ("rocket", "🚀"), ("ship", "🚢"), ("anchor", "⚓"),
    ("package", "📦"), ("gift", "🎁"), ("tada", "🎉"), ("confetti", "🎊"), ("balloon", "🎈"),
    ("trophy", "🏆"), ("medal", "🏅"), ("crown", "👑"), ("gem", "💎"), ("moneybag", "💰"),
    ("chart", "📈"), ("chart_down", "📉"), ("clipboard", "📋"), ("memo", "📝"), ("pencil", "✏️"),
    ("book", "📖"), ("books", "📚"), ("mag", "🔍"), ("bulb", "💡"), ("wrench", "🔧"),
    ("hammer", "🔨"), ("tools", "🛠️"), ("gear", "⚙️"), ("link", "🔗"), ("paperclip", "📎"),
    ("scissors", "✂️"), ("lock", "🔒"), ("unlock", "🔓"), ("key", "🔑"), ("bell", "🔔"),
    ("bug", "🐛"), ("butterfly", "🦋"), ("turtle", "🐢"), ("fox", "🦊"), ("owl", "🦉"),
    ("dragon", "🐉"), ("unicorn", "🦄"), ("whale", "🐳"), ("octopus", "🐙"), ("check", "✅"),
    ("white_check_mark", "✅"), ("heavy_check_mark", "✔️"), ("x", "❌"), ("warning", "⚠️"), ("no_entry", "⛔"),
    ("stop_sign", "🛑"), ("sos", "🆘"), ("question", "❓"), ("exclamation", "❗"), ("red_circle", "🔴"),
    ("green_circle", "🟢"), ("yellow_circle", "🟡"), ("blue_circle", "🔵"), ("hourglass", "⌛"), ("stopwatch", "⏱️"),
    ("alarm_clock", "⏰"), ("calendar", "📅"), ("pushpin", "📌"), ("dart", "🎯"), ("flag", "🚩"),
    ("checkered_flag", "🏁"), ("white_flag", "🏳️"), ("eyes_up", "🔭"),
];

fn code_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+' | b'-')
}

/// `expand`: `:([a-z0-9_+-]{1,32}):` replaced by its emoji, scanning left to right as `re.sub` does.
pub fn expand(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut last, mut i) = (String::new(), 0, 0);
    while i < bytes.len() {
        if bytes[i] == b':' {
            let mut j = i + 1;
            while j < bytes.len() && j - i <= 32 && code_byte(bytes[j]) {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b':' {
                if let Some((_, emoji)) = MAP.iter().find(|(k, _)| *k == &text[i + 1..j]) {
                    if out.is_empty() {
                        out.reserve(text.len());
                    }
                    out.push_str(&text[last..i]);
                    out.push_str(emoji);
                    last = j + 1;
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    if last == 0 {
        return text.to_owned();
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn shortcodes_expand_once_and_unknown_ones_pass() {
        assert_eq!(super::expand("ship it :rocket: :this: :+1:"), "ship it 🚀 :this: 👍");
        assert_eq!(super::expand("a::fire:"), "a:🔥");
    }

    #[test]
    fn expand_consumes_unknown_closing_colon_and_preserves_utf8() {
        assert_eq!(super::expand(":unknown:fire:"), ":unknown:fire:");
        assert_eq!(super::expand("héllo 🔥 :star: — :check:"), "héllo 🔥 ⭐ — ✅");
        assert_eq!(super::expand("plain text without colons"), "plain text without colons");
    }
}
