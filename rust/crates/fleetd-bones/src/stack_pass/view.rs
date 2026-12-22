//! `fleet q stack`: the ten Maslow layers work rests on, bottom up, each item against its bar, and the lowest broken
//! layer below the work. The hub layer is the stack look's held reading (look.rs, hub.rs); the layers above it are the
//! layers look's (layers.rs), each read from the source the front binds. A layer whose source is not bound, did not read
//! or is old says so item by item, UNKNOWN with why, never a page that reads complete: unmeasured is never ok.

use super::look::{Held, Hub};
use super::{layer_state, layer_verdict, layers, lowest_broken, lowest_phrase, LayerRow, LayerState, StackItem, LAYERS};
use fleetd_infra::time::ago_words;
use crate::clock::{hold, Body, Ctx, Mount, Outcome};
use crate::Bones;

fn unread(item: &str, reading: impl Into<String>, bar: impl Into<String>) -> StackItem {
    StackItem::new(item, LayerState::Unmeasured, reading.into(), bar.into())
}

/// The stack as of `now`: every layer's row, bottom up, and the index of the lowest broken one below the work.
pub fn verdict(hub: &Hub, now: f64) -> (Vec<LayerRow>, Option<usize>) {
    let bars = hub.settings.as_ref().map_or_else(|| super::look::LookSettings::defaults().bars, |s| s.bars.clone());
    let reads = &hub.layers;
    // The layers' bars as the latest look read them: the hub look's settings, else the layers look's own, else defaults.
    let ls = hub.settings.as_ref().map(|s| s.bars.layers.clone()).or_else(|| reads.settings.clone()).unwrap_or_else(layers::LayerSettings::defaults);
    let rows: Vec<LayerRow> = LAYERS.iter().map(|&(layer, title)| {
        let items = match layer {
            "hub" => hub.items(now),
            "fab" => layers::fab_layer(&bars.fab, &ls, reads, now),
            "land" => layers::land_layer(bars.land_red_max_min, bars.land_p50_max_min, &ls, reads, now),
            "live" => layers::live_layer(bars.live_max_behind_min, &ls, reads, now),
            "routes" => layers::routes_layer(bars.routes_max_old, &ls, reads, now),
            "tokens" => layers::tokens_layer(&ls, reads, now),
            "comms" => layers::comms_layer(&ls, reads, now),
            "memory" => layers::memory_layer(&ls, reads, now),
            "esteem" => layers::esteem_layer(&ls, reads, now),
            "work" => layers::work_layer(&ls, reads, now),
            // A layer added to LAYERS before its reader is composed here is named unread, never read as the work.
            other => vec![unread(&format!("{other} reading"), format!("UNKNOWN: no reader of the {other} layer is composed into this page"), "-")],
        };
        let read_at = if layer == "hub" { hub.at } else { layers::read_at(layer, reads) };
        LayerRow {
            layer: layer.into(),
            title: title.into(),
            state: layer_state(&items),
            items,
            read_at: read_at.map(|a| a as i64),
            owner: ls.needs.owner_of(layer).to_owned(),
        }
    }).collect();
    let lowest = lowest_broken(&rows).and_then(|l| rows.iter().position(|r| r.layer == l.layer));
    (rows, lowest)
}

fn age_str(row: &LayerRow, now: f64) -> Option<String> { row.read_at.map(|at| ago_words(now - at as f64)) }

fn read_age(row: &LayerRow, now: f64) -> String { age_str(row, now).map_or_else(String::new, |a| format!(" [read {a} ago]")) }

fn reread_hint(row: &LayerRow, item: &StackItem, now: f64) -> String {
    if item.state != LayerState::Unmeasured { return String::new(); }
    format!("; {}re-read with `fleet q` before acting", age_str(row, now).map_or_else(String::new, |a| format!("read {a} ago; ")))
}

pub fn lines(rows: &[LayerRow], lowest: Option<&LayerRow>, now: f64) -> Vec<String> {
    let mut out = vec![lowest_phrase(lowest, Some(now)).unwrap_or_else(|| "lowest broken: none below the work (unmeasured items are listed, never read as ok)".into())];
    for (n, row) in rows.iter().enumerate() {
        // An ok layer keeps its bare verdict; any other names its legs and how many, then its title.
        let head = match row.state {
            LayerState::Ok => format!("{:<10} {}", layer_verdict(row), row.title),
            _ => format!("{} ({})", layer_verdict(row), row.title),
        };
        out.push(format!("{} {:<7} {head}{}", n + 1, row.layer, read_age(row, now)));
        for i in &row.items {
            out.push(format!("    {:<10} {:<32} {}{}  (bar {})", i.state.as_str(), i.item, i.reading, reread_hint(row, i, now), i.bar));
            if !i.source.is_empty() { out.push(format!("               from {}", i.source)); }
        }
    }
    out
}

/// The `stack` projection: a read over the look's held reading; it folds nothing itself.
struct View { hub: Held }

impl Body for View {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome { Outcome::Unchanged }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let (now, hub) = (crate::kernel::secs(std::time::SystemTime::now()), hold(&self.hub));
        let (rows, lowest) = verdict(&hub, now);
        let mut out = lines(&rows, lowest.map(|i| &rows[i]), now);
        if let Some(e) = &hub.error { out.push(format!("stack-hub look: {e}")); }
        if let Some(e) = &hub.wake_error { out.push(format!("stack-wake onsets: {e}")); }
        if let Some(e) = &hub.layers.error { out.push(format!("stack-fab look: {e}")); }
        let andon = hub.andon.clone();
        drop(hub);
        if let Some(andon) = andon {
            out.extend(hold(&andon).lines(now));
        }
        Some(out)
    }
}

/// Mount `fleet q stack` over the look's held reading.
pub fn mount(bones: &Bones, hub: &Held) -> Result<(), String> {
    let body = Box::new(View { hub: std::sync::Arc::clone(hub) });
    bones.project("stack", 5, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: "the ten Maslow layers work rests on, bottom up, and the lowest broken one".into(), body })
}
