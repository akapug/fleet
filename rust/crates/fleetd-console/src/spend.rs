
use crate::backing::PageData;
use crate::capacity_page::Outlook;
use crate::decisions::{stamp_epoch, DecisionStore};
use crate::look_feed::stamp;
use crate::look_supply::share;
use crate::owner_writes::{e400, e409, e503, set_setting, settings_product, WriteRes};
use crate::pages_b2::{arr_field, fopt, sopt, sv};
use crate::press::{form, END};
use crate::render::esc;
use fleetd_infra::time::{basic_instant, UtcTimestamp, Zone};
use fleetd_store::settings::products::Product;
use fleetd_store::settings::products_write::SetOpts;
use fleetd_store::settings::val;
use serde_json::{json, Map, Value};

const KEY: &str = "capacity.mode_words";
/// The longest a press may last: no account's room is given for longer.
const LONGEST_S: f64 = 35.0 * 86_400.0;

fn steer(product: &Product) -> Value { product.cat.entry(KEY).and_then(|e| e.get("steer")).map_or(Value::Null, val::to_serde) }

fn list(product: &Product, key: &str) -> Vec<String> {
    let held = product.lookup(key, None).map_or(Value::Null, |(v, _)| val::to_serde(&v));
    held.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// The family a provider's word is named for, as the planner reads it (fleetd-planner modes.rs `family_word`).
fn family_of<'a>(word: &'a str, named: &'a [String]) -> &'a str {
    named.iter().rev().filter_map(|w| w.split_once('=')).find(|(p, _)| p.trim() == word).map_or(word, |(_, f)| f.trim())
}

/// The setting's words of one family, and all the others.
fn split(product: &Product, family: &str) -> (Vec<String>, Vec<String>) {
    let named = list(product, "capacity.provider_families");
    list(product, KEY).into_iter().partition(|w| w.split_once('=').is_some_and(|(head, _)| family_of(head.trim(), &named) == family))
}

/// The mode that stands and when it ends: the first word that did not end, as the planner reads it, and no later than the
/// setting's own value holds.
fn standing(product: &Product, words: &[String], now: f64) -> (String, f64) {
    let whole = crate::guards_page::key_end(product, KEY).unwrap_or(f64::MAX);
    words.iter().find_map(|w| {
        let mut parts = w.split_once('=')?.1.split(':');
        let mode = parts.next()?.trim().to_lowercase();
        let until = parts.find_map(|c| c.strip_prefix("until=")).and_then(basic_instant).filter(|u| now < *u)?;
        Some((if mode == "auto" { String::new() } else { mode }, until.min(whole)))
    }).unwrap_or_default()
}

/// An end as the planner reads it in a word.
fn word_end(at: f64) -> Option<String> {
    let text = UtcTimestamp::from_unix_parts(at as i64, 0)?.format_utc_seconds();
    Some(format!("until={}Z", text[..16].replace(['-', ':'], "")))
}

/// The section, or nothing where the catalog names no family.
pub(crate) fn draw(store: &DecisionStore, data: &PageData, zone: &Zone) -> String {
    let Ok(product) = settings_product(store) else { return String::new() };
    let (block, now) = (steer(&product), Product::now_secs());
    let named = list(&product, "capacity.provider_families");
    let pools = data.facts.get("supply").map_or(&[][..], |s| arr_field(s, "pools"));
    let rows: String = arr_field(&block, "families").iter().map(|f| {
        let family = sv(f, "word");
        let (words, _) = split(&product, family);
        let (mode, until) = standing(&product, &words, now);
        let said = arr_field(&block, "says").iter().find(|o| sv(o, "value") == mode)
            .map_or_else(|| format!("Set to {mode} by a command, until {{}}."), |o| sv(o, "says").to_owned());
        let pool = pools.iter().find(|p| sopt(p, "scope") == Some("shared") && family_of(sv(p, "family"), &named) == family);
        let left = pool.map(Outlook::of).and_then(|o| Some(share(o.left?, Some(o.whole))));
        // The fullest account, and when it refills: what is set here ends then.
        let room = |a: &&Value| fopt(a, "pool_pct").or_else(|| fopt(a, "left_pct")).unwrap_or(-1.0);
        let refill = pool.and_then(|p| arr_field(p, "draw").iter().filter(|a| fopt(a, "reset_at").is_some_and(|at| at > now + 60.0)).max_by(|a, b| room(a).total_cmp(&room(b))))
            .and_then(|a| fopt(a, "reset_at"));
        let line = match (left, refill) {
            (Some(left), Some(at)) => format!("{left:.0}% left. The fullest account refills {}.", stamp(at, now, zone)),
            (Some(left), None) => format!("{left:.0}% left. When it refills was not read."),
            _ => "What is left was not read.".to_owned(),
        };
        let end = refill.and_then(|at| UtcTimestamp::from_unix_parts(at as i64, 0)).map(UtcTimestamp::format_utc_seconds);
        let mut out = format!(r#"<article class="gd"><h3>{}</h3><p>{}</p><p class="sub">{line}</p>"#, esc(sv(f, "title")), esc(&said).replace("{}", &stamp(until, now, zone)));
        out.push_str(&form("/api/owner/settings", &format!("spend:{family}"), &json!({"key": KEY, "member": family, "expected": words.join(" "), "until": end})));
        for o in arr_field(&block, "says").iter().filter(|o| !sv(o, "button").is_empty() && (sv(o, "value").is_empty() || end.is_some())) {
            out.push_str(&format!(r#"<button name="value" value="{}" data-empty aria-pressed="{}">{}</button>"#, esc(sv(o, "value")), sv(o, "value") == mode, esc(sv(o, "button"))));
        }
        out + END + "</article>"
    }).collect();
    if rows.is_empty() { return rows; }
    format!(r#"<h2>How fast to spend</h2><p class="sub">For the accounts all agents share. An agent with a helper limit of its own follows that limit, unless it takes too much.</p><div class="gds">{rows}</div>"#)
}

/// One press for one family: its own words go, the new one stands until the end his page showed, and the other families' words stay. An
/// end the whole setting had is put into each of theirs that would outlast it.
pub(crate) fn press(store: &DecisionStore, payload: &Map<String, Value>) -> WriteRes {
    let said = |field: &str| payload.get(field).and_then(Value::as_str).unwrap_or_default();
    let (family, mode, now) = (said("member"), said("value"), Product::now_secs());
    // The settings' own version is read before the words, so a write between this read and the lock is a conflict there.
    let product = settings_product(store)?;
    let version = product.version().map_err(e503)?;
    let block = steer(&product);
    let known = said("key") == KEY && arr_field(&block, "families").iter().any(|f| sv(f, "word") == family)
        && arr_field(&block, "says").iter().any(|o| sv(o, "value") == mode && !sv(o, "button").is_empty());
    if !known { return Err(e400("That is not one of the offered values; nothing was changed.")); }
    let (own, mut words) = split(&product, family);
    if own.join(" ") != said("expected") { return Err(e409("It changed since this page was read; nothing was changed.", "stale")); }
    if let Some((whole, end)) = crate::guards_page::key_end(&product, KEY).and_then(|at| Some((at, word_end(at)?))) {
        for w in &mut words {
            *w = w.split(':').map(|c| if c.strip_prefix("until=").and_then(basic_instant).is_some_and(|u| u > whole) { end.as_str() } else { c }).collect::<Vec<_>>().join(":");
        }
    }
    if !mode.is_empty() {
        let until = stamp_epoch(said("until")).filter(|at| now < *at && *at < now + LONGEST_S).and_then(word_end)
            .ok_or_else(|| e400("When this account refills was not read; nothing was changed."))?;
        words.push(format!("{family}={mode}:{until}"));
    }
    if !(own.is_empty() && mode.is_empty()) {
        let opts = SetOpts { because: "his press on the Capacity page", expected_version: Some(version), ends_elsewhere: true, ..SetOpts::default() };
        set_setting(store, &product, KEY, &json!(words), &opts)?;
    }
    Ok(json!({"ok": true, "said": "Done."}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: lost-data: a press for one family ends what is set for another, or overwrites a word his page never showed.
    #[test]
    fn a_press_changes_the_words_of_one_family_and_only_from_a_page_that_showed_them() {
        let root = std::env::temp_dir().join(format!("spend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let file = global.join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let store = DecisionStore::new(global, root.join("chat"), root.clone());
        // The whole setting ends before its words do, as a command may leave it.
        let ends = SetOpts { because: "a test", until: Some("2098-01-01T00:00:00Z"), ..SetOpts::default() };
        let held = json!(["codex=burn:until=20990101T0000Z", "anthropic=burn:until=20240101T0000Z", "claude=middle:until=20990101T0000Z"]);
        set_setting(&store, &settings_product(&store).unwrap(), KEY, &held, &ends).unwrap();
        let end = || crate::guards_page::key_end(&settings_product(&store).unwrap(), KEY);
        assert!(end().is_some());
        let words = || serde_json::from_str::<Value>(&std::fs::read_to_string(&file).unwrap()).unwrap()[KEY].clone();
        let until = UtcTimestamp::from_unix_parts(Product::now_secs() as i64 + 86_400, 0).unwrap().format_utc_seconds();
        let go = |value: &str, seen: &str| press(&store, json!({"key": KEY, "member": "claude", "value": value, "expected": seen, "until": until}).as_object().unwrap());
        let (before, seen) = (words(), "anthropic=burn:until=20240101T0000Z claude=middle:until=20990101T0000Z");
        assert_eq!(go("burn", "").unwrap_err().0, 409);
        assert_eq!(go("sip", seen).unwrap_err().0, 400);
        assert_eq!(words(), before);
        go("burn", seen).unwrap();
        assert_eq!(end(), None, "the word's own end is the only one");
        let now = words();
        assert_eq!((now.as_array().unwrap().len(), &now[0]), (2, &json!("codex=burn:until=20980101T0000Z")), "{now}");
        assert!(now[1].as_str().unwrap().starts_with("claude=burn:until="), "{now}");
        go("", now[1].as_str().unwrap()).unwrap();
        assert_eq!(words(), json!([now[0]]));
        let _ = std::fs::remove_dir_all(root);
    }
}
