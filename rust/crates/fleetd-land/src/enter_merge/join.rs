//! Files that are joined by what they hold and not by their lines. Every rule names a shape, a project's settings say which
//! files have it. Untouched text stays as it is written. An `Err` is a clash and names the key and what
//! each side has there, never a guess.

use super::matches;
use fleetd_infra::json;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// How a file is joined when both sides changed it and Git's own merge does not settle it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Join {
    /// Both sides only added at the end: the head's lines, then the change's. Any other edit is a conflict.
    Append,
    /// Made by a command from other files: the head's copy stays and the path is named in `Merged::stale`.
    Generated,
    /// One JSON object a line, named by this field.
    Rows(String),
    /// A list of lines: what either side added is in, what either side removed is out. Only lines like these patterns are
    /// list entries; other lines may be changed by one side alone. A sorted list stays sorted.
    Lines(Vec<String>),
    /// One JSON object, joined member by member.
    Json(Json),
}

/// Places inside a JSON file are paths of member names, `a/b`, with `*` for one level and `**` for all below.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Json {
    /// Objects that are joined member by member too. All others are one value: two edits of it are a clash.
    pub open: Vec<String>,
    /// Arrays of objects, and the field that names a row. A row's place is the array's, then its name.
    pub rows: BTreeMap<String, String>,
    /// Size limits. When both sides changed one: the head's if the head made it smaller, else the larger.
    pub larger: Vec<String>,
}

pub(super) struct Joined {
    pub text: Vec<u8>,
    /// Every place where a rule chose between two values, and which it took.
    pub chosen: Vec<String>,
}

type Clash<T> = Result<T, String>;

impl Join {
    /// Not for `Generated`, which needs no text.
    pub(super) fn join(&self, base: &[u8], ours: &[u8], theirs: &[u8]) -> Clash<Joined> {
        let mut chosen = Vec::new();
        let text = match self {
            Self::Generated => ours.to_vec(),
            Self::Append => append(base, ours, theirs).ok_or("not only added at the end")?,
            Self::Rows(key) => rows(key, words(base)?, words(ours)?, words(theirs)?)?.into_bytes(),
            Self::Lines(like) => lines(like, words(base)?, words(ours)?, words(theirs)?)?.into_bytes(),
            Self::Json(how) => {
                let (base, ours, theirs) = (words(base)?, words(ours)?, words(theirs)?);
                let base = if base.is_empty() { "{}" } else { base };
                for side in [base, ours, theirs] {
                    serde_json::from_str::<json::Value>(side).map_err(|e| format!("does not read: {e}"))?;
                }
                let made = how.value("", Some(base.trim()), ours.trim(), theirs.trim(), &mut chosen)?;
                let end = &ours[ours.trim_end().len()..];
                (made + end).into_bytes()
            }
        };
        Ok(Joined { text, chosen })
    }

    /// Git's line merge can put one key into a file twice and call it clean. This says so.
    pub(super) fn holds_once(&self, text: &[u8]) -> Clash<()> {
        let text = words(text)?;
        match self {
            Self::Append | Self::Generated => Ok(()),
            Self::Rows(key) => row_items(key, text).and_then(|items| index(&items).map(drop)),
            Self::Lines(like) => {
                let mut seen = BTreeSet::new();
                match text.lines().find(|l| listed(like, l) && !seen.insert(*l)) {
                    Some(twice) => Err(format!("{twice:?} is there twice")),
                    None => Ok(()),
                }
            }
            Self::Json(how) => {
                serde_json::from_str::<json::Value>(text).map_err(|e| format!("does not read: {e}"))?;
                how.once("", text.trim())
            }
        }
    }
}

fn words(text: &[u8]) -> Clash<&str> {
    std::str::from_utf8(text).map_err(|_| "is not text".into())
}

/// The head's text and then what the change added, when both sides only added whole lines at the end.
fn append(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let added = theirs.strip_prefix(base)?;
    let mine = ours.strip_prefix(base)?;
    let whole = |tail: &[u8]| base.is_empty() || base.ends_with(b"\n") || tail.starts_with(b"\n");
    if !whole(added) || !whole(mine) {
        return None;
    }
    let mut text = ours.to_vec();
    if !text.ends_with(b"\n") && !added.starts_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(added);
    Some(text)
}

/// One named piece of a file: a row, a member or an element.
#[derive(Clone)]
struct Item {
    key: String,
    /// The white space before it, and a member's name with its colon.
    lead: String,
    name: String,
    value: String,
}

fn index(items: &[Item]) -> Clash<HashMap<&str, &Item>> {
    let mut by_key = HashMap::new();
    for item in items {
        // Twice the same is one key: files that people keep have such pairs.
        if by_key.insert(item.key.as_str(), item).is_some_and(|first| bare(&first.value) != bare(&item.value)) {
            return Err(format!("{:?} is there twice", item.key));
        }
    }
    Ok(by_key)
}

/// The head's items with the change's edits in them. `both` settles an item that the two sides changed differently.
fn three(base: &[Item], ours: &[Item], theirs: &[Item], mut both: impl FnMut(Option<&Item>, &Item, &Item) -> Clash<String>) -> Clash<Vec<Item>> {
    let (b, o, t) = (index(base)?, index(ours)?, index(theirs)?);
    let same = |x: Option<&Item>, y: Option<&Item>| x.map(|i| bare(&i.value)) == y.map(|i| bare(&i.value));
    let mut out = Vec::with_capacity(ours.len());
    for item in ours {
        let (was, new) = (b.get(item.key.as_str()).copied(), t.get(item.key.as_str()).copied());
        if same(Some(item), new) || same(new, was) {
            out.push(item.clone());
        } else if let Some(new) = new {
            let value = if same(Some(item), was) { new.value.clone() } else { both(was, item, new)? };
            out.push(Item { value, ..item.clone() });
        } else if !same(Some(item), was) {
            return Err(format!("{:?} is gone in the change, and main has {}", item.key, part(&item.value, was.map_or("", |w| &w.value))));
        }
    }
    let sorted = |items: &[Item]| items.len() > 1 && items.is_sorted_by(|x, y| x.key < y.key);
    let sorted = sorted(ours) && sorted(theirs);
    for (at, item) in theirs.iter().enumerate().filter(|(_, i)| !o.contains_key(i.key.as_str())) {
        match b.get(item.key.as_str()).copied() {
            Some(was) if same(Some(was), Some(item)) => continue,
            Some(was) => return Err(format!("{:?} is gone on main, and the change has {}", item.key, part(&item.value, &was.value))),
            None => {}
        }
        let place = if sorted {
            out.partition_point(|i| i.key < item.key)
        } else {
            let before = theirs[..at].iter().rev().find_map(|p| out.iter().position(|i| i.key == p.key));
            let from = before.map_or(0, |n| n + 1);
            from + out[from..].iter().take_while(|i| !b.contains_key(i.key.as_str())).count()
        };
        out.insert(place, item.clone());
    }
    Ok(out)
}

fn both_changed(name: &str, main: &str, change: &str) -> String {
    format!("{name:?} is changed on both sides: main has {}, the change has {}", part(main, change), part(change, main))
}

/// A value on one line, from shortly before where it differs from the other one. A setting can be pages long.
fn part(value: &str, other: &str) -> String {
    const BEFORE: usize = 30;
    const LONGEST: usize = 160;
    let line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect::<Vec<char>>();
    let (value, other) = (line(value), line(other));
    let same = value.iter().zip(&other).take_while(|(x, y)| x == y).count();
    let from = if value.len() <= LONGEST { 0 } else { same.saturating_sub(BEFORE) };
    let to = value.len().min(from + LONGEST);
    let dots = |cut: bool| if cut { "..." } else { "" };
    format!("{}{}{}", dots(from > 0), value[from..to].iter().collect::<String>(), dots(to < value.len()))
}

/// JSON without the white space between its words.
fn bare(json: &str) -> String {
    let (mut quoted, mut escaped) = (false, false);
    json.chars().filter(|c| {
        let keep = quoted || !c.is_ascii_whitespace();
        match c {
            '"' if !escaped => quoted = !quoted,
            _ => {}
        }
        escaped = quoted && *c == '\\' && !escaped;
        keep
    }).collect()
}

fn row_items(key: &str, text: &str) -> Clash<Vec<Item>> {
    text.lines().filter(|l| !l.trim().is_empty()).map(|line| {
        serde_json::from_str::<json::Value>(line).map_err(|e| format!("a row does not read: {e}"))?;
        Ok(Item { key: named(line.trim(), key)?, lead: String::new(), name: String::new(), value: line.to_string() })
    }).collect()
}

fn rows(key: &str, base: &str, ours: &str, theirs: &str) -> Clash<String> {
    let items = three(&row_items(key, base)?, &row_items(key, ours)?, &row_items(key, theirs)?, |_, main, change| Err(both_changed(&main.key, &main.value, &change.value)))?;
    Ok(items.iter().map(|i| format!("{}\n", i.value)).collect())
}

/// The string that `field` holds in this object.
fn named(object: &str, field: &str) -> Clash<String> {
    let (items, _) = pieces(object).filter(|_| object.starts_with('{')).ok_or("a row is no object")?;
    let value = index(&items)?.get(field).map(|i| i.value.clone()).ok_or_else(|| format!("a row has no {field:?}"))?;
    match serde_json::from_str::<String>(&value) {
        Ok(name) if !name.is_empty() => Ok(name),
        _ => Err(format!("a row's {field:?} is no name: {value}")),
    }
}

/// The members of an object or the elements of an array (`key` is then empty), and the white space before its end.
/// None: a single value.
fn pieces(json: &str) -> Option<(Vec<Item>, String)> {
    let (found, close) = json::pieces(json.as_bytes())?;
    let mut from = 1;
    let items = found.into_iter().map(|p| {
        let item = Item { key: p.key.unwrap_or_default(), lead: json[from..p.start].into(), name: json[p.start..p.value.start].into(), value: json[p.value.clone()].into() };
        from = p.value.end + json[p.value.end..].find(',').map_or(0, |n| n + 1);
        item
    }).collect::<Vec<_>>();
    let last = items.last().map_or(1, |_| json[..close].trim_end().len());
    Some((items, json[last..close].to_string()))
}

impl Json {
    fn is(list: &[String], place: &str) -> bool {
        list.iter().any(|p| matches(p.as_bytes(), place.as_bytes()))
    }

    /// The items at this place when they are joined one by one. None: it is one value.
    fn items(&self, place: &str, json: &str) -> Clash<Option<(Vec<Item>, String)>> {
        let row = self.rows.iter().find(|(p, _)| matches(p.as_bytes(), place.as_bytes())).map(|(_, field)| field);
        let Some((mut items, end)) = pieces(json) else { return Ok(None) };
        if json.starts_with('{') {
            return Ok((place.is_empty() || Self::is(&self.open, place)).then_some((items, end)));
        }
        let Some(field) = row else { return Ok(None) };
        for item in &mut items {
            item.key = named(&item.value, field)?;
        }
        Ok(Some((items, end)))
    }

    /// Two different values of one place, joined.
    fn value(&self, place: &str, base: Option<&str>, ours: &str, theirs: &str, chosen: &mut Vec<String>) -> Clash<String> {
        if Self::is(&self.larger, place) {
            return larger(place, base, ours, theirs, chosen);
        }
        let clash = || both_changed(place, ours, theirs);
        let kind = |json: &str| json.chars().next();
        if kind(ours) != kind(theirs) || base.is_some_and(|b| kind(b) != kind(ours)) {
            return Err(clash());
        }
        let (Some((mine, end)), Some((new, new_end))) = (self.items(place, ours)?, self.items(place, theirs)?) else { return Err(clash()) };
        let was = base.map(|b| self.items(place, b)).transpose()?.flatten().map(|(items, _)| items).unwrap_or_default();
        let below = |key: &str| if place.is_empty() { key.to_string() } else { format!("{place}/{key}") };
        let all = three(&was, &mine, &new, |b, o, t| self.value(&below(&o.key), b.map(|i| i.value.as_str()), &o.value, &t.value, chosen))
            .map_err(|why| if place.is_empty() || why.starts_with(&format!("\"{place}/")) { why } else { format!("{place}: {why}") })?;
        let body: Vec<String> = all.iter().map(|i| format!("{}{}{}", i.lead, i.name, i.value)).collect();
        let (open, close) = if ours.starts_with('{') { ('{', '}') } else { ('[', ']') };
        Ok(format!("{open}{}{}{close}", body.join(","), if mine.is_empty() { new_end } else { end }))
    }

    fn once(&self, place: &str, json: &str) -> Clash<()> {
        let Some((items, _)) = self.items(place, json)? else { return Ok(()) };
        index(&items).map_err(|why| if place.is_empty() { why } else { format!("{place}: {why}") })?;
        items.iter().try_for_each(|i| self.once(&if place.is_empty() { i.key.clone() } else { format!("{place}/{}", i.key) }, &i.value))
    }
}

fn larger(place: &str, base: Option<&str>, ours: &str, theirs: &str, chosen: &mut Vec<String>) -> Clash<String> {
    let number = |json: &str| json.parse::<i64>().map_err(|_| format!("{place:?} is no whole number: {json}"));
    let (was, mine, new) = (base.map(number).transpose()?, number(ours)?, number(theirs)?);
    let (take, why) = if was.is_some_and(|was| mine < was) { (mine, "main made it smaller") } else { (mine.max(new), "the larger") };
    chosen.push(format!("{place}: {take}, {why} (main {mine}, the change {new})"));
    Ok(take.to_string())
}

fn listed(like: &[String], line: &str) -> bool {
    like.iter().any(|p| matches(p.as_bytes(), line.as_bytes()))
}

fn lines(like: &[String], base: &str, ours: &str, theirs: &str) -> Clash<String> {
    let sides = [base, ours, theirs].map(|s| s.lines().collect::<Vec<_>>());
    // An entry that one side holds twice is a line like any other.
    let twice: BTreeSet<&str> = sides.iter().flat_map(|side| {
        let mut seen = BTreeSet::new();
        side.iter().copied().filter(move |l| !seen.insert(*l)).collect::<Vec<_>>()
    }).collect();
    let entry = |l: &str| listed(like, l) && !twice.contains(l);
    let rest = |side: &[&str]| side.iter().filter(|l| !entry(l)).map(|l| l.to_string()).collect::<Vec<_>>();
    let list = |side: &[&str]| side.iter().filter(|l| entry(l)).map(|l| l.to_string()).collect::<BTreeSet<_>>();
    let [b, o, t] = &sides;
    // The side that changed other lines too is written out, the other one's entries go into it.
    let (whole, other) = if rest(t) == rest(b) { (o, t) } else if rest(o) == rest(b) { (t, o) } else { return Err("both sides changed more than list entries".into()) };
    let (was, mine, new) = (list(b), list(whole), list(other));
    let (added, more): (Vec<_>, Vec<_>) = (new.difference(&was).collect(), mine.difference(&was).collect());
    if let Some(gone) = was.iter().find(|l| !mine.contains(*l) && !new.contains(*l)).filter(|_| !added.is_empty() && !more.is_empty() && added != more) {
        return Err(format!("{gone:?} is changed on both sides"));
    }
    let in_order = |side: &[&str]| {
        let list: Vec<&&str> = side.iter().filter(|l| entry(l)).collect();
        list.len() > 1 && list.is_sorted()
    };
    let sorted = in_order(whole) && in_order(other);
    let mut out: Vec<&str> = whole.iter().copied().filter(|l| !entry(l) || !was.contains(*l) || new.contains(*l)).collect();
    for (at, line) in other.iter().enumerate().filter(|(_, l)| entry(l) && !was.contains(**l) && !mine.contains(**l)) {
        let place = if sorted {
            out.iter().position(|l| entry(l) && l > line).or_else(|| out.iter().rposition(|l| entry(l)).map(|n| n + 1)).unwrap_or(out.len())
        } else {
            let before = other[..at].iter().rev().filter(|l| !twice.contains(**l)).find_map(|p| out.iter().position(|l| l == p));
            let from = before.map_or(0, |n| n + 1);
            from + out[from..].iter().take_while(|l| entry(l) && !was.contains(**l)).count()
        };
        out.insert(place, line);
    }
    let end = if ours.ends_with('\n') || ours.is_empty() { "\n" } else { "" };
    Ok(out.join("\n") + end)
}
