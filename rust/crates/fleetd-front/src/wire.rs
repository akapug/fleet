//! The frame (client/PROTOCOL.md "Framing"): a big-endian u32 length, then that many bytes of one UTF-8 JSON object.

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Why a frame was not read. Every one ends the connection with no answer: the caller sent no request the front can read.
#[derive(Debug)]
pub enum FrameError {
    /// The caller closed, or reset, before a whole frame.
    Closed,
    /// The caller closed, or reset, before it sent a single byte: a dial, no call (a held socket's backlog from a
    /// restart's start gap, or a connect-only probe). Counted apart from an unanswered call (meter.rs `silent_dials`).
    Silent,
    /// The phase's deadline passed.
    Deadline,
    /// The length prefix is zero or past the bound; the body was never read.
    Length(u32),
    /// The body is not one JSON object with distinct keys and finite numbers.
    NotAnObject,
    /// Bytes came after the frame before the front asked for them.
    Pipelined,
    Io(io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameError::Closed => write!(f, "the caller closed the connection"),
            FrameError::Silent => write!(f, "the caller closed the connection before sending a byte"),
            FrameError::Deadline => write!(f, "the phase deadline passed"),
            FrameError::Length(n) => write!(f, "invalid_frame_length {n}"),
            FrameError::NotAnObject => write!(f, "invalid_json"),
            FrameError::Pipelined => write!(f, "pipelining"),
            FrameError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Read one frame within `patience`, refusing a body past `max` on its prefix, then check nothing follows it.
pub fn read_frame(
    stream: &mut UnixStream,
    max: usize,
    patience: Duration,
) -> Result<Map<String, Value>, FrameError> {
    read_sized(stream, max, patience).map(|(object, _)| object)
}

/// `read_frame`, with the body's length (what the front recorder counts a request's fields against its queue bound).
pub fn read_sized(
    stream: &mut UnixStream,
    max: usize,
    patience: Duration,
) -> Result<(Map<String, Value>, usize), FrameError> {
    let until = Instant::now().checked_add(patience);
    let mut head = [0u8; 4];
    // The first byte apart: a caller gone before it is a dial that asked nothing.
    read_by(stream, &mut head[..1], until).map_err(|e| match e {
        FrameError::Closed => FrameError::Silent,
        e => e,
    })?;
    read_by(stream, &mut head[1..], until)?;
    let size = u32::from_be_bytes(head);
    if size == 0 || size as usize > max {
        return Err(FrameError::Length(size));
    }
    let mut body = vec![0u8; size as usize];
    read_by(stream, &mut body, until)?;
    let object = match fleetd_infra::json::decode::<Strict>(&body) {
        Ok(Strict(Value::Object(map))) => map,
        _ => return Err(FrameError::NotAnObject),
    };
    if pending(stream)? {
        return Err(FrameError::Pipelined);
    }
    Ok((object, size as usize))
}

/// Fill `buf` before `until`: each read waits only what is left of the phase, so a trickle cannot stretch it.
fn read_by(stream: &mut UnixStream, buf: &mut [u8], until: Option<Instant>) -> Result<(), FrameError> {
    let mut filled = 0;
    while filled < buf.len() {
        let timeout = match until {
            Some(u) => {
                let left = u.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(FrameError::Deadline);
                }
                Some(left)
            }
            None => None,
        };
        stream
            .set_read_timeout(timeout)
            .map_err(FrameError::Io)?;
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err(FrameError::Closed),
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return Err(FrameError::Deadline)
            }
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {
                return Err(FrameError::Closed)
            }
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    Ok(())
}

fn pending_on<R: Read>(stream: &mut R) -> Result<bool, FrameError> {
    let mut one = [0u8; 1];
    let seen = loop {
        match stream.read(&mut one) {
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            other => break other,
        }
    };
    match seen {
        Ok(0) => Err(FrameError::Closed),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(e) if matches!(e.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe) => {
            Err(FrameError::Closed)
        }
        Err(e) => Err(FrameError::Io(e)),
    }
}

fn pending(stream: &mut UnixStream) -> Result<bool, FrameError> {
    stream.set_nonblocking(true).map_err(FrameError::Io)?;
    let seen = pending_on(stream);
    stream.set_nonblocking(false).map_err(FrameError::Io)?;
    seen
}

/// An answer too big for the bound: its size, so the refusal can say it.
#[derive(Debug)]
pub struct TooLarge(pub usize);

/// Encode an answer, or say how big it was when it passes `max`.
pub fn encode(answer: &Value, max: usize) -> Result<Vec<u8>, TooLarge> {
    let raw = (answer.get("ok") == Some(&Value::Bool(true)))
        .then(|| answer.get("data").and_then(fleetd_infra::duty::raw_text))
        .flatten();
    let body = match raw {
        Some(text) => [br#"{"ok":true,"data":"#.as_slice(), text.as_bytes(), b"}"].concat(),
        None => fleetd_infra::json::encode(answer).expect("a serde_json Value always encodes"),
    };
    if body.len() > max {
        return Err(TooLarge(body.len()));
    }
    Ok(body)
}

/// Write one frame within `patience` using vectored I/O (zero-copy header + body).
pub fn write_frame(stream: &mut UnixStream, body: &[u8], patience: Duration) -> io::Result<()> {
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame exceeds u32::MAX"))?;
    stream.set_write_timeout(Some(patience))?;
    write_frame_to(stream, len.to_be_bytes(), body)
}

fn write_frame_to<W: Write>(stream: &mut W, head: [u8; 4], body: &[u8]) -> io::Result<()> {
    let total = head.len() + body.len();
    let mut written = 0usize;
    while written < total {
        let step = if written < head.len() {
            let slices = [
                io::IoSlice::new(&head[written..]),
                io::IoSlice::new(body),
            ];
            stream.write_vectored(&slices)
        } else {
            stream.write(&body[written - head.len()..])
        };
        match step {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole frame",
                ));
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    stream.flush()
}

pub struct Strict(pub Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Strict, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value with distinct object keys")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(4096));
        while let Some(Strict(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some((key, Strict(value))) = map.next_entry::<String, Strict>()? {
            match out.entry(key) {
                serde_json::map::Entry::Occupied(entry) => {
                    return Err(de::Error::custom(format!("duplicate field {}", entry.key())));
                }
                serde_json::map::Entry::Vacant(entry) => {
                    entry.insert(value);
                }
            }
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strict(bytes: &[u8]) -> Option<Value> {
        fleetd_infra::json::decode::<Strict>(bytes)
            .ok()
            .map(|s| s.0)
    }

    #[test]
    fn strict_json_refuses_duplicate_keys_at_any_depth() {
        assert_eq!(strict(br#"{"a":{"b":1}}"#), Some(json!({"a": {"b": 1}})));
        assert_eq!(strict(br#"{"a":1,"a":2}"#), None);
        assert_eq!(strict(br#"{"a":[{"b":1,"b":1}]}"#), None);
        assert_eq!(strict(br#"{"a":NaN}"#), None);
        assert_eq!(strict(br#"{"a":1} {"b":2}"#), None, "one value per frame");
    }

    #[test]
    fn an_answer_past_the_bound_says_its_size() {
        assert!(encode(&json!({"ok": true}), 512).is_ok());
        let big = json!({"data": "x".repeat(600)});
        assert!(matches!(encode(&big, 512), Err(TooLarge(n)) if n > 600));
    }

    #[test]
    fn data_a_duty_wrote_as_text_goes_out_as_that_text() {
        let text = r#"{"lines":[],"notes":["caf\u00e9"],"rc":0,"contests":[{"room":"r","epoch":1}],"aggregates":[]}"#;
        let answer = json!({"ok": true, "data": fleetd_infra::duty::raw_data(text.to_string())});
        let body = encode(&answer, 1 << 20).unwrap();
        let mut want = String::from(r#"{"ok":true,"data":"#);
        want.push_str(text);
        want.push('}');
        assert_eq!(String::from_utf8(body).unwrap(), want, "key order and escapes kept");
        assert!(matches!(encode(&answer, 40), Err(TooLarge(_))), "the bound reads the bytes that go out");
        assert_eq!(fleetd_infra::duty::plain(answer["data"].clone())["notes"][0], "caf\u{e9}");
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn read_frame_handles_max_patience_without_panic() {
        let (mut tx, mut rx) = UnixStream::pair().unwrap();
        write_frame(&mut tx, br#"{"a":1}"#, Duration::from_secs(1)).unwrap();
        let got = read_frame(&mut rx, 1024, Duration::MAX)
            .expect("Duration::MAX patience must not panic");
        assert_eq!(got.get("a"), Some(&Value::from(1)));
        drop(tx);
    }

    struct EintrOncePending {
        interrupted: bool,
        after: Option<u8>,
    }

    impl Read for EintrOncePending {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(std::io::Error::from(ErrorKind::Interrupted));
            }
            match self.after.take() {
                Some(b) => {
                    buf[0] = b;
                    Ok(1)
                }
                None => Err(std::io::Error::from(ErrorKind::WouldBlock)),
            }
        }
    }

    #[test]
    fn pending_retries_eintr_before_wouldblock_and_byte() {
        let mut quiet = EintrOncePending { interrupted: false, after: None };
        assert!(!pending_on(&mut quiet).expect("pending must retry EINTR before WouldBlock"));
        let mut ready = EintrOncePending { interrupted: false, after: Some(b'x') };
        assert!(pending_on(&mut ready).expect("pending must retry EINTR before data"));
    }

    #[test]
    fn write_frame_vectored_round_trips_large_payload_without_corruption() {
        let (mut tx, mut rx) = UnixStream::pair().unwrap();
        let blob: String = (0..256 * 1024)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        let raw = fleetd_infra::json::encode(&serde_json::json!({"blob": &blob})).unwrap();
        let raw_len = raw.len();
        // Return `tx` from the writer so the peer stays open until `read_sized` finishes its
        // trailing `pending()` check; dropping `tx` early delivers EOF (`FrameError::Closed`).
        let writer = std::thread::spawn(move || {
            write_frame(&mut tx, &raw, Duration::from_secs(5)).unwrap();
            tx
        });
        let (got, seen_len) = read_sized(&mut rx, 512 * 1024, Duration::from_secs(5)).unwrap();
        let tx = writer.join().unwrap();
        drop(tx);
        assert_eq!(seen_len, raw_len);
        assert_eq!(got.get("blob").and_then(Value::as_str), Some(blob.as_str()));
    }

    struct PartialEintrWriter {
        out: Vec<u8>,
        max_step: usize,
        interrupted_once: bool,
    }

    impl Write for PartialEintrWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if !self.interrupted_once {
                self.interrupted_once = true;
                return Err(io::Error::from(ErrorKind::Interrupted));
            }
            let take = buf.len().min(self.max_step);
            self.out.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
            if !self.interrupted_once {
                self.interrupted_once = true;
                return Err(io::Error::from(ErrorKind::Interrupted));
            }
            let mut rem = self.max_step;
            let mut wrote = 0usize;
            for slice in bufs {
                if rem == 0 {
                    break;
                }
                let take = slice.len().min(rem);
                self.out.extend_from_slice(&slice[..take]);
                wrote += take;
                rem -= take;
            }
            Ok(wrote)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_frame_to_handles_partial_header_body_and_eintr_writes() {
        let body = b"0123456789abcdefghijkl";
        let head = u32::try_from(body.len()).unwrap().to_be_bytes();
        let mut sink = PartialEintrWriter {
            out: Vec::new(),
            max_step: 3,
            interrupted_once: false,
        };
        write_frame_to(&mut sink, head, body).unwrap();
        let mut expected = head.to_vec();
        expected.extend_from_slice(body);
        assert_eq!(sink.out, expected);
    }
}
