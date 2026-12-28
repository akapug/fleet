//! What the hub look tells the seat of a tool call about that call's memory line (`box_weight.tool_memory_high_mb`):
//! that the call stands at it, and that a line somebody changed by hand was put back.
//!
//! memory.high never kills: a call whose own memory passes it is held in reclaim, without a word, for as long as it
//! lives. The `tool-weigh` duty speaks only of a scope that is OFF its line and only to the journal, its owner
//! being fleet itself. Each word here goes to the seat whose slice holds the scope, through the stack wake, once
//! per scope.

use super::look::{text, Roots};
use super::{PropValue, ToolScopeReading};
use std::collections::BTreeMap;
use std::path::Path;

/// Percent of the memory line a scope must hold for its stall to be that line's and not a slice's above it.
pub const AT_LINE_PCT: u64 = 90;

#[derive(Clone, Debug, PartialEq)]
pub struct CallSettings {
    /// `box_weight.tool_stall_pct`: the memory.pressure `full` percent from which a call stands. 0: nobody is told.
    pub pct: f64,
    /// `box_weight.tool_stall_s`: how long it must stand before its seat is told.
    pub held_s: f64,
    /// `stack.look_s`: the first look that reads a stall comes up to one look after it began.
    pub look_s: f64,
}

/// One scope's marks over the looks. In memory only: the page's key holds it to one after a restart.
#[derive(Clone, Debug, Default)]
pub struct CallMark {
    /// The wanted line the scope was last read on.
    line: Option<u64>,
    /// What it was changed to by hand while the wanted line stayed the same.
    changed: Option<String>,
    since: Option<f64>,
    told_stands: bool,
    told_back: bool,
}

/// One thing to tell a call's seat.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub step: &'static str,
    pub scope: String,
    pub path: String,
    pub text: String,
}

/// The `full` stall percent of each scope that sits at the wanted line: the higher of its 10 s and 60 s averages.
pub fn stalls(tools: &[ToolScopeReading], want: Option<u64>) -> BTreeMap<String, f64> {
    let Some(want) = want else { return BTreeMap::new() };
    let read = |t: &ToolScopeReading| {
        let dir = Path::new(&t.path);
        let held: u64 = text(&dir.join("memory.current"))?.trim().parse().ok()?;
        if held < want / 100 * AT_LINE_PCT {
            return None;
        }
        full_pct(&text(&dir.join("memory.pressure"))?)
    };
    tools
        .iter()
        .filter(|t| t.high == PropValue::Num(want))
        .filter_map(|t| Some((t.name.clone(), read(t)?)))
        .collect()
}

/// The `full` stall percent of one `memory.pressure`: the higher of its `avg10=` and `avg60=`.
pub fn full_pct(psi: &str) -> Option<f64> {
    let full = psi.lines().find_map(|l| l.strip_prefix("full "))?;
    let of = |key: &str| full.split_whitespace().find_map(|w| w.strip_prefix(key)?.parse::<f64>().ok());
    Some(of("avg10=")?.max(of("avg60=")?))
}

/// What this look has to tell, each once per scope.
pub fn words(
    marks: &mut BTreeMap<String, CallMark>,
    tools: &[ToolScopeReading],
    stalls: &BTreeMap<String, f64>,
    want: Option<u64>,
    s: &CallSettings,
    now: f64,
) -> Vec<Word> {
    marks.retain(|name, _| tools.iter().any(|t| t.name == *name));
    let Some(want) = want else { return Vec::new() };
    let mb = want >> 20;
    let mut out = Vec::new();
    for t in tools {
        let mark = marks.entry(t.name.clone()).or_default();
        let mut say = |step, text: String| out.push(Word { step, scope: t.name.clone(), path: t.path.clone(), text });
        // The setting itself moved: nobody changed this scope by hand.
        if mark.line.is_some_and(|line| line != want) {
            (mark.line, mark.changed) = (None, None);
        }
        match &t.high {
            PropValue::Num(n) if *n == want => {
                mark.line = Some(want);
                if let Some(was) = mark.changed.take().filter(|_| !mark.told_back) {
                    mark.told_back = true;
                    say("put-back", format!(
                        "the memory line of your tool call {} was changed by hand to {was} and fleet put it back to {mb} MB: \
                         a tool call's line is the setting box_weight.tool_memory_high_mb, and a hand-set one does not hold. {}",
                        t.name, way_on(mb)
                    ));
                }
            }
            PropValue::Num(n) if mark.line.is_some() => mark.changed = Some(format!("{} MB", n >> 20)),
            PropValue::Max if mark.line.is_some() => mark.changed = Some("no limit".into()),
            _ => {}
        }
        let Some(pct) = stalls.get(&t.name).filter(|pct| s.pct > 0.0 && **pct >= s.pct) else {
            mark.since = None;
            continue;
        };
        let since = *mark.since.get_or_insert(now);
        if !mark.told_stands && now - since + s.look_s >= s.held_s {
            mark.told_stands = true;
            say("stands", format!(
                "your tool call {} stands at its memory limit of {mb} MB: its processes wait for memory {pct:.0} % \
                 of the time, for {:.0} minutes now. The limit never kills it, so it can stand for hours. {}",
                t.name, (s.held_s / 60.0).max(1.0), way_on(mb)
            ));
        }
    }
    out
}

fn way_on(mb: u64) -> String {
    format!(
        "Work that needs more: stop it and run it as a fab job, `fab test --repo DIR --memory-gb N -- CMD`; if it must run on \
         this machine, `fleet settings set box_weight.tool_memory_high_mb {} --until 2h --because WHY` (every tool call gets \
         it, a running one at the next look)",
        mb * 4
    )
}

/// The biggest process of a scope as one line, so the seat knows which of its calls this is.
pub fn runs(roots: &Roots, path: &str) -> Option<String> {
    let pids = text(&Path::new(path).join("cgroup.procs"))?;
    let rss = |pid: u64| -> Option<u64> {
        let statm = text(&roots.proc.join(pid.to_string()).join("statm"))?;
        statm.split_whitespace().nth(1)?.parse().ok()
    };
    let pid = pids.lines().filter_map(|p| p.trim().parse().ok()).max_by_key(|pid| rss(*pid))?;
    Some(format!("pid {pid} `{}`", super::births::seat_argv(&roots.proc, pid)?))
}

/// The seat whose slice holds the scope: the nearest slice above it that `seat_of` names.
pub fn seat(path: &str, seat_of: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    path.rsplit('/').filter(|part| part.ends_with(".slice")).find_map(seat_of)
}
