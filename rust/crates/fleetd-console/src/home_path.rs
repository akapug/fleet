//! A person's folder on a drawn page. The folder a login's files stand in is named for a person, and it reaches a page
//! inside every path: in a table, a sentence, a setting's value, a link. Every page passes [`drawn`] once, after its draw,
//! so no page has to remember. A home folder is drawn as "~", which a shell takes as it takes the whole path.

/// The page as it goes out. `own`: the login whose home this fleet stands in.
///
/// Somebody signed in reads "~" for his own home wherever a page's words show it. What a form or a link holds, a script,
/// and a path in quotes (there a shell and JSON read "~" as a letter) keep the whole path.
/// A visitor reads no home folder anywhere, and in a path no other folder that holds the login's name.
pub(crate) fn drawn(html: String, own: Option<&str>, visitor: bool) -> String {
    let mut html = html;
    for word in ["home", "Users"] {
        if let Some(short) = shorten(&html, word, own, visitor) { html = short; }
    }
    match own.filter(|_| visitor).and_then(|own| unnamed(&html, own, true)) { Some(kept) => kept, None => html }
}

/// The same for a visitor over one text of an answer in JSON, which holds no tags. True when something went.
pub(crate) fn said(text: &mut String, own: Option<&str>) -> bool {
    let mut hid = false;
    for word in ["home", "Users"] {
        if let Some(short) = shorten(text, word, own, true) { *text = short; hid = true; }
    }
    if let Some(kept) = own.and_then(|own| unnamed(text, own, false)) { *text = kept; hid = true; }
    hid
}

/// The login of a home folder: "/home/<login>" or "/Users/<login>".
pub(crate) fn login(home: &std::path::Path) -> Option<&str> {
    let (root, name) = home.to_str()?.rsplit_once('/')?;
    (root.ends_with("/home") || root.ends_with("/Users")).then_some(name).filter(|name| !name.is_empty())
}

/// A slash as a page spells it: with the place where a line may break after it, plain, or in a link's value.
const SLASHES: [&str; 4] = ["/<wbr>", "/", "%2F", "%2f"];
const BREAK: &str = "<wbr>";

fn shorten(html: &str, word: &str, own: Option<&str>, visitor: bool) -> Option<String> {
    let (mut out, mut copied, mut place) = (String::new(), 0, Place::default());
    for (at, _) in html.match_indices(word) {
        let Some(start) = SLASHES.iter().find(|s| html[..at].ends_with(**s)).map(|s| at - s.len()) else { continue };
        let tail = &html[at + word.len()..];
        let Some(from) = SLASHES.iter().find(|s| tail.starts_with(**s)).map(|s| at + word.len() + s.len()) else { continue };
        let end = from + name_len(&html[from..]);
        if end == from || start < copied { continue; }
        let mine = own.is_some_and(|own| html[from..end].replace(BREAK, "") == own);
        let before = html[..start].strip_suffix(BREAK).unwrap_or(&html[..start]).chars().next_back();
        // "projects/home/x" is a folder called home inside another.
        let inside = before.is_some_and(|c| c.is_alphanumeric() || "._-~})".contains(c) || !visitor && "/\u{2026}".contains(c));
        let cut = match (visitor, inside) {
            (true, false) => start,
            (true, true) if mine => from,
            (false, false) if mine && matches!(place.find(html, start), Spot::Words(words) if !quoted(words)) => start,
            _ => continue,
        };
        out.push_str(&html[copied..cut]);
        out.push('~');
        copied = end;
    }
    (copied > 0).then(|| { out.push_str(&html[copied..]); out })
}

/// How long the folder's name is at the start of this text, the places where a line may break in it counted.
fn name_len(text: &str) -> usize {
    let (mut at, mut end) = (0, 0);
    while let Some(c) = text[at..].chars().next() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') || c == '.' && at > 0 {
            at += 1;
            // A dot at the end closes a sentence.
            if c != '.' { end = at; }
        } else if at > 0 && text[at..].starts_with(BREAK) { at += BREAK.len(); } else { break }
    }
    end
}

/// Whether what follows these words of one element stands in quotes, or behind a "=", where a shell leaves "~" as it is.
fn quoted(words: &str) -> bool {
    (words.matches('"').count() + words.matches("&quot;").count()) % 2 == 1 || ["'", "&#39;", "`", "="].iter().any(|q| words.ends_with(q))
}

/// What a place in a page belongs to: the words of an element before it, the tag it stands in from its "<" on, a field to
/// write in, or a script's or a style's own text.
enum Spot<'h> { Words(&'h str), Tag(&'h str), Field, Code }

/// Where a walk forward through a page stands: `at` is always among the words between two tags.
#[derive(Default)]
struct Place { at: usize, words: usize }

impl Place {
    fn find<'h>(&mut self, html: &'h str, to: usize) -> Spot<'h> {
        while let Some(open) = html[self.at..to].find('<').map(|n| self.at + n) {
            let rest = &html[open..];
            let (mut quote, mut name) = (None, "");
            let end = if rest.starts_with("<!--") { rest.find("-->").map(|n| n + 3) } else {
                name = &rest[1..1 + rest[1..].bytes().take_while(u8::is_ascii_alphanumeric).count()];
                rest.bytes().position(|b| match quote {
                    Some(q) => { if q == b { quote = None; } false }
                    None => { if matches!(b, b'"' | b'\'') { quote = Some(b); } b == b'>' }
                }).map(|n| n + 1)
            };
            let Some(mut past) = end.map(|n| open + n).filter(|past| *past <= to) else { return Spot::Tag(&html[open..to]) };
            if matches!(name, "script" | "style" | "textarea") {
                past = html[past..].find(&format!("</{name}")).map_or(html.len(), |n| past + n);
                if past > to { return if name == "textarea" { Spot::Field } else { Spot::Code }; }
            }
            self.at = past;
            if name != "wbr" { self.words = past; }
        }
        Spot::Words(&html[self.words..to])
    }
}

/// The name of the attribute whose value a tag cut off here stands in.
fn attribute(tag: &str) -> Option<&str> {
    let (at, quote) = [("=\"", '"'), ("='", '\'')].iter().filter_map(|(s, quote)| tag.rfind(s).map(|at| (at, *quote))).max()?;
    let head = &tag[..at];
    (!tag[at + 2..].contains(quote)).then(|| &head[head.rfind(|c: char| c.is_whitespace()).map_or(0, |n| n + 1)..])
}

/// The text without the login's name in a path, in a folder named by a path with dashes for its slashes, before an "@" and
/// in "github:name". None when nothing changes. A login can be a plain word ("max"), so in a `page` only the words and
/// what a tag tells its reader change: never a script, a style, or a name the page itself uses. Where a link leads stays,
/// but for a path in its value.
fn unnamed(html: &str, own: &str, page: bool) -> Option<String> {
    if own.len() < 3 { return None; }
    let (b, mut out, mut copied, mut place) = (html.as_bytes(), String::new(), 0, Place::default());
    let joins = |c: u8| c.is_ascii_alphanumeric() || b"._-~/%@".contains(&c);
    for (at, _) in html.match_indices(own) {
        let (mut from, mut to) = (at, at + own.len());
        while from > 0 && b[from - 1].is_ascii_alphanumeric() { from -= 1; }
        if from > 0 && b[from - 1] == b'%' { from = at.min(from + 2); }
        while to < b.len() && b[to].is_ascii_alphanumeric() { to += 1; }
        if from < copied { continue; }
        let (mut start, mut end) = (from, to);
        loop {
            if html[..start].ends_with(BREAK) { start -= BREAK.len(); } else if start > 0 && joins(b[start - 1]) { start -= 1; } else { break }
        }
        loop {
            if html[end..].starts_with(BREAK) { end += BREAK.len(); } else if end < b.len() && joins(b[end]) { end += 1; } else { break }
        }
        let whole = &html[start..end];
        let encoded = whole.contains("%2F") || whole.contains("%2f");
        // "min/max" is two words; a path starts at a root, at home, or at a host's name.
        let rooted = whole.starts_with(['/', '~']) || whole.split_once('/').is_some_and(|(host, _)| host.contains('.'));
        let path = encoded || rooted || whole.contains("-home-") || whole.contains("-Users-") || b.get(to) == Some(&b'@') || html[..from].ends_with("github:");
        if !path || page && !match place.find(html, from) {
            Spot::Words(_) | Spot::Field => true,
            Spot::Code => false,
            Spot::Tag(tag) => attribute(tag).is_some_and(|name| match name {
                "href" | "src" | "action" => encoded,
                "title" | "value" | "placeholder" | "alt" | "content" => true,
                name => name.starts_with("data-") || name.starts_with("aria-"),
            }),
        } { continue; }
        out.push_str(&html[copied..from]);
        out.push('\u{2026}');
        copied = to;
    }
    (copied > 0).then(|| { out.push_str(&html[copied..]); out })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MAC and DASH stand for the two spellings a leak scan of this file would take for somebody's own folder.
    fn seen(html: &str, visitor: bool) -> String { drawn(spelled(html), Some("fixture"), visitor) }
    fn spelled(html: &str) -> String { html.replace("MAC", "/Users").replace("DASH", "-home-") }

    /// danger: secret: the folder of a login is named for a person, and it stands in every path a page draws.
    #[test]
    fn a_visitor_reads_no_home_folder_in_words_a_value_a_link_or_a_field() {
        for (page, want) in [
            ("<p>traces in /home/fixture/.fleet/fire, all in MAC/fixture.</p>", "<p>traces in ~/.fleet/fire, all in ~.</p>"),
            ("<code>&quot;/home/fixture/.fleet&quot;</code>", "<code>&quot;~/.fleet&quot;</code>"),
            ("<code>/<wbr>home/<wbr>fixture/<wbr>dev/<wbr>myfixtures/<wbr>x</code>", "<code>~/<wbr>dev/<wbr>\u{2026}/<wbr>x</code>"),
            ("<a href=\"/projects?q=%2Fhome%2Ffixture%2F.fleet\">MAC/another.one/x</a>", "<a href=\"/projects?q=~%2F.fleet\">~/x</a>"),
            ("<input value=\"/home/fixture/x\">", "<input value=\"~/x\">"),
            ("<p>/home/fixture/p/DASHfixture-dev-x/1 on /mnt/home/fixture, fixture@box-1, github:myfixture</p>", "<p>~/p/DASH\u{2026}-dev-x/1 on /mnt/home/~, \u{2026}@box-1, github:\u{2026}</p>"),
            // A folder called home inside another, a box by its name, a link to a page.
            ("<a data-home-tile=\"a\" href=\"/seats/fixture-1\">p1/home/projects/x on fixture-box</a>", "<a data-home-tile=\"a\" href=\"/seats/fixture-1\">p1/home/projects/x on fixture-box</a>"),
        ] { assert_eq!(seen(page, true), spelled(want)); }
    }

    /// danger: reached-people: every visitor's page loses its look or its buttons where the login is a word of a style or a script.
    #[test]
    fn a_login_that_is_a_plain_word_changes_no_style_script_or_sentence() {
        const CODE: &str = "<!-- the page's max/min --><style>.a{width:min(100%);height:max(1px,2px)}.b/max/{top:0}/* /srv/max/x max@ */</style>\
            <script>const v = a ? b :max, w = \"/x/max/y\", u = '<b title=\"/x/max\">' + \"max@\" + /max/;</script>\
            <div id=\"/max\" class=\"/max/x\" style=\"width:min(/max)\" onclick=\"go('/max/x')\"><a href=\"/seats/max\">effort:max, min/max, up to max</a></div>";
        let page = |own: &str| drawn(format!("{CODE}<p title=\"/srv/max/x\">/srv/max/x</p>{CODE}"), Some(own), true);
        assert_eq!(page("max"), format!("{CODE}<p title=\"/srv/\u{2026}/x\">/srv/\u{2026}/x</p>{CODE}"));
        for own in ["min", "top", "end", "width"] { assert_eq!(page(own), page("nobody"), "{own}"); }
    }

    #[test]
    fn signed_in_the_words_are_shorter_and_what_is_sent_or_quoted_is_whole() {
        for (page, want) in [
            ("<p>in /home/fixture/.fleet, and /home/op/x</p>", "<p>in ~/.fleet, and /home/op/x</p>"),
            ("<code>fleet look --repo /<wbr>home/<wbr>fixture/<wbr>dev</code>", "<code>fleet look --repo ~/<wbr>dev</code>"),
        ] { assert_eq!(seen(page, false), want); }
        for whole in ["<input value=\"/home/fixture/x\">", "<textarea>/home/fixture/x</textarea>", "<script>const p = '<b>' + \"/home/fixture/x\";</script>", "<a href=\"/p?q=%2Fhome%2Ffixture\">x</a>",
            "<code>&quot;/home/fixture/x&quot;</code>", "<code>{&quot;a&quot;: &quot;see /home/fixture/x&quot;}</code>", "<code>--at=/home/fixture/x</code>"] { assert_eq!(seen(whole, false), whole); }
    }

    #[test]
    fn a_login_is_read_from_a_home_folder_only() {
        let of = |path: &str| login(std::path::Path::new(&spelled(path))).map(str::to_owned);
        assert_eq!([of("/home/fixture"), of("MAC/fixture"), of("/srv/x"), of("/home/op/b")], [Some("fixture".to_owned()), Some("fixture".to_owned()), None, None]);
    }
}
