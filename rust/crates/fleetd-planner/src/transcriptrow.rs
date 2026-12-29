
use crate::settings::Settings;
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;

/// Claude Code's own rows, which no model answered.
const SYNTHETIC: &str = "<synthetic>";

/// One request: when, by which model, and its tokens: uncached input, cache read, 5-minute and 1-hour cache write, output.
pub(crate) struct Request {
    pub at: f64,
    pub model: String,
    pub unc: u64,
    pub read: u64,
    pub w5: u64,
    pub w1: u64,
    pub out: u64,
}

/// The seek's two limits, each a setting.
pub(crate) struct Knobs {
    grain: u64,
    probe_lines: usize,
}

impl Knobs {
    pub(crate) fn of(s: &Settings) -> Knobs {
        let n = |k: &str| s.number(k).unwrap_or_default().max(0.0);
        Knobs { grain: n("codemode.seek_grain_bytes") as u64, probe_lines: n("codemode.seek_probe_lines") as usize }
    }
}

fn epoch(stamp: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(stamp).map(UtcTimestamp::as_unix_f64)
}

pub(crate) fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn stamp_of(raw: &[u8]) -> Option<f64> {
    let rest = &raw[find(raw, b"\"timestamp\":")? + 12..];
    let rest = &rest[rest.iter().position(|b| !b.is_ascii_whitespace())?..];
    let body = rest.strip_prefix(b"\"")?;
    let end = body.iter().position(|&b| b == b'"')?;
    (10..=40).contains(&end).then(|| std::str::from_utf8(&body[..end]).ok().and_then(epoch)).flatten()
}

pub(crate) fn request_of(rec: &Value) -> Option<(String, Request)> {
    if rec.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let msg = rec.get("message")?;
    let usage = msg.get("usage").filter(|u| u.is_object())?;
    let mid = msg.get("id")?.as_str().filter(|m| !m.is_empty())?;
    let at = rec.get("timestamp").and_then(Value::as_str).and_then(epoch)?;
    let model = msg.get("model")?.as_str().filter(|m| !m.is_empty() && *m != SYNTHETIC)?;
    let int = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|n| *n > 0.0).map_or(0, |n| n as u64);
    let write = int(usage.get("cache_creation_input_tokens"));
    let w1 = usage.get("cache_creation").filter(|c| c.is_object())
        .map_or(0, |c| write.min(int(c.get("ephemeral_1h_input_tokens"))));
    let req = Request { at, model: model.to_owned(), unc: int(usage.get("input_tokens")),
                        read: int(usage.get("cache_read_input_tokens")), w5: write - w1, w1,
                        out: int(usage.get("output_tokens")) };
    Some((mid.to_owned(), req))
}

pub(crate) fn seek(file: &mut std::fs::File, size: u64, since: f64, k: &Knobs) -> std::io::Result<u64> {
    fleetd_infra::tail::seek_since(file, size, since, k.grain, k.probe_lines, stamp_of)
}
