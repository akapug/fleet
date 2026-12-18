//! Peer-to-peer little-endian D-Bus wire over `$XDG_RUNTIME_DIR/systemd/private`: SASL EXTERNAL with this uid,
//! then `BEGIN`, no bus daemon (no `Hello`). A dropped connection is dropped and reopened once on the next call;
//! manager D-Bus errors (such as `UnitExists`) are returned immediately without retry. It reads only inside a call:
//! the owner closes it when no call follows, or the signals nobody reads fill it and the manager unloads no unit.

use std::fmt;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const SYSTEMD: &str = "org.freedesktop.systemd1";
pub const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
pub const MANAGER: &str = "org.freedesktop.systemd1.Manager";

pub const METHOD_CALL: u8 = 1;
pub const METHOD_RETURN: u8 = 2;
pub const ERROR: u8 = 3;
const DBUS_DICT_OPEN: u8 = 0x7b;
const DBUS_DICT_CLOSE: u8 = 0x7d;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SIGNATURE: u8 = 8;

/// Maximum D-Bus message length accepted (64 MiB cap prevents unbounded buffer growth on corrupt input).
const MAX_MSG_BYTES: usize = 64 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SdbusError {
    pub name: String,
    pub message: String,
}

impl SdbusError {
    pub fn new(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self { name: name.into(), message: message.into() }
    }

    pub fn disconnected(message: impl Into<String>) -> Self {
        Self::new("org.freedesktop.DBus.Error.Disconnected", message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new("org.freedesktop.DBus.Error.Protocol", message)
    }

    pub fn auth_failed(message: impl Into<String>) -> Self {
        Self::new("org.freedesktop.DBus.Error.AuthFailed", message)
    }

    fn is_retryable(&self) -> bool {
        matches!(
            self.name.as_str(),
            "org.freedesktop.DBus.Error.Disconnected" | "org.freedesktop.DBus.Error.Protocol"
        )
    }
}

impl fmt::Display for SdbusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "{}", self.name)
        } else {
            write!(f, "{}: {}", self.name, self.message)
        }
    }
}

impl std::error::Error for SdbusError {}

/// The user manager's private socket: `$XDG_RUNTIME_DIR/systemd/private`, or `/run/user/<uid>/systemd/private`.
pub fn private_socket(xdg_runtime_dir: Option<&str>) -> PathBuf {
    let base = match xdg_runtime_dir.filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(format!("/run/user/{}", fleetd_infra::fs::current_uid())),
    };
    base.join("systemd").join("private")
}

/// A value marshalled on the D-Bus wire.
#[derive(Clone, Debug, PartialEq)]
pub enum DbusVal {
    Byte(u8),
    Bool(bool),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    F64(f64),
    Str(String),
    Variant(String, Box<DbusVal>),
    Array(Vec<DbusVal>),
    Struct(Vec<DbusVal>),
}

/// One transient scope property: `(name, signature, value)`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopeProp {
    pub name: String,
    pub sig: String,
    pub value: DbusVal,
}

fn align_of(code: u8) -> Result<usize, SdbusError> {
    match code {
        b'y' | b'g' | b'v' => Ok(1),
        b'b' | b'u' | b'i' | b's' | b'o' | b'a' => Ok(4),
        b't' | b'x' | b'd' | b'(' | DBUS_DICT_OPEN => Ok(8),
        other => Err(SdbusError::protocol(format!("unsupported D-Bus type {:?}", other as char))),
    }
}

pub fn pad(buf: &mut Vec<u8>, align: usize) {
    if align <= 1 {
        return;
    }
    let rem = buf.len() % align;
    if rem != 0 {
        buf.resize(buf.len() + (align - rem), 0);
    }
}

/// Return the end index of the single complete D-Bus type starting at `sig[i]`.
pub fn one_type(sig: &[u8], i: usize) -> Result<usize, SdbusError> {
    let Some(&c) = sig.get(i) else {
        return Err(SdbusError::protocol("truncated D-Bus signature"));
    };
    match c {
        b'a' => one_type(sig, i + 1),
        b'(' | DBUS_DICT_OPEN => {
            let close = if c == b'(' { b')' } else { DBUS_DICT_CLOSE };
            let mut at = i + 1;
            while sig.get(at).copied() != Some(close) {
                if at >= sig.len() {
                    return Err(SdbusError::protocol("unclosed D-Bus struct/dict signature"));
                }
                at = one_type(sig, at)?;
            }
            Ok(at + 1)
        }
        _ => Ok(i + 1),
    }
}

/// Marshal one value of complete type `sig` into `buf` (little-endian).
pub fn put_val(buf: &mut Vec<u8>, sig: &str, val: &DbusVal) -> Result<(), SdbusError> {
    let bytes = sig.as_bytes();
    let Some(&c) = bytes.first() else {
        return Err(SdbusError::protocol("empty D-Bus signature"));
    };
    pad(buf, align_of(c)?);
    match c {
        b's' | b'o' => {
            let DbusVal::Str(s) = val else {
                return Err(SdbusError::protocol(format!("expected string for {sig:?}")));
            };
            let raw = s.as_bytes();
            let len = u32::try_from(raw.len()).map_err(|_| SdbusError::protocol("string too long"))?;
            buf.extend_from_slice(&len.to_le_bytes());
            buf.extend_from_slice(raw);
            buf.push(0);
        }
        b'g' => {
            let DbusVal::Str(s) = val else {
                return Err(SdbusError::protocol("expected signature string for 'g'"));
            };
            let raw = s.as_bytes();
            let len = u8::try_from(raw.len()).map_err(|_| SdbusError::protocol("signature too long"))?;
            buf.push(len);
            buf.extend_from_slice(raw);
            buf.push(0);
        }
        b'y' => {
            let DbusVal::Byte(v) = val else {
                return Err(SdbusError::protocol("expected byte for 'y'"));
            };
            buf.push(*v);
        }
        b'b' => {
            let DbusVal::Bool(v) = val else {
                return Err(SdbusError::protocol("expected bool for 'b'"));
            };
            buf.extend_from_slice(&u32::from(*v).to_le_bytes());
        }
        b'u' => {
            let DbusVal::U32(v) = val else {
                return Err(SdbusError::protocol("expected u32 for 'u'"));
            };
            buf.extend_from_slice(&v.to_le_bytes());
        }
        b'i' => {
            let DbusVal::I32(v) = val else {
                return Err(SdbusError::protocol("expected i32 for 'i'"));
            };
            buf.extend_from_slice(&v.to_le_bytes());
        }
        b't' => {
            let DbusVal::U64(v) = val else {
                return Err(SdbusError::protocol("expected u64 for 't'"));
            };
            buf.extend_from_slice(&v.to_le_bytes());
        }
        b'x' => {
            let DbusVal::I64(v) = val else {
                return Err(SdbusError::protocol("expected i64 for 'x'"));
            };
            buf.extend_from_slice(&v.to_le_bytes());
        }
        b'd' => {
            let DbusVal::F64(v) = val else {
                return Err(SdbusError::protocol("expected f64 for 'd'"));
            };
            buf.extend_from_slice(&v.to_le_bytes());
        }
        b'v' => {
            let DbusVal::Variant(inner, boxed) = val else {
                return Err(SdbusError::protocol("expected variant for 'v'"));
            };
            put_val(buf, "g", &DbusVal::Str(inner.clone()))?;
            put_val(buf, inner, boxed)?;
        }
        b'a' => {
            let DbusVal::Array(items) = val else {
                return Err(SdbusError::protocol(format!("expected array for {sig:?}")));
            };
            let end = one_type(bytes, 1)?;
            let elem = &sig[1..end];
            let elem_first = elem.as_bytes().first().copied().ok_or_else(|| SdbusError::protocol("empty array elem"))?;
            let len_pos = buf.len();
            buf.extend_from_slice(&[0u8; 4]);
            pad(buf, align_of(elem_first)?);
            let start = buf.len();
            for item in items {
                put_val(buf, elem, item)?;
            }
            let byte_len = u32::try_from(buf.len() - start).map_err(|_| SdbusError::protocol("array too large"))?;
            buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
        }
        b'(' | DBUS_DICT_OPEN => {
            let DbusVal::Struct(items) = val else {
                return Err(SdbusError::protocol(format!("expected struct for {sig:?}")));
            };
            let close = if c == b'(' { b')' } else { DBUS_DICT_CLOSE };
            let mut parts = Vec::new();
            let mut i = 1;
            while bytes.get(i).copied() != Some(close) {
                let j = one_type(bytes, i)?;
                parts.push(&sig[i..j]);
                i = j;
            }
            if parts.len() != items.len() {
                return Err(SdbusError::protocol(format!("struct length mismatch for {sig:?}")));
            }
            for (part, item) in parts.into_iter().zip(items.iter()) {
                put_val(buf, part, item)?;
            }
        }
        other => return Err(SdbusError::protocol(format!("unsupported D-Bus type {:?}", other as char))),
    }
    Ok(())
}

fn read_u32(data: &[u8], at: usize) -> Result<u32, SdbusError> {
    let slice = data.get(at..at + 4).ok_or_else(|| SdbusError::protocol("truncated u32"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(data: &[u8], at: usize) -> Result<u64, SdbusError> {
    let slice = data.get(at..at + 8).ok_or_else(|| SdbusError::protocol("truncated u64"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

/// Unmarshal one value of complete type `sig` starting at `at` -> `(value, next offset)`.
pub fn get_val(data: &[u8], mut at: usize, sig: &str) -> Result<(DbusVal, usize), SdbusError> {
    let bytes = sig.as_bytes();
    let Some(&c) = bytes.first() else {
        return Err(SdbusError::protocol("empty D-Bus signature"));
    };
    let align = align_of(c)?;
    if align > 1 {
        let rem = at % align;
        if rem != 0 {
            at = at.checked_add(align - rem).ok_or_else(|| SdbusError::protocol("offset overflow"))?;
        }
    }
    match c {
        b's' | b'o' => {
            let n = read_u32(data, at)? as usize;
            let start = at + 4;
            let end = start.checked_add(n).ok_or_else(|| SdbusError::protocol("string length overflow"))?;
            let raw = data.get(start..end).ok_or_else(|| SdbusError::protocol("truncated string"))?;
            let next = end.checked_add(1).ok_or_else(|| SdbusError::protocol("missing NUL"))?;
            if next > data.len() {
                return Err(SdbusError::protocol("missing string NUL terminator"));
            }
            Ok((DbusVal::Str(String::from_utf8_lossy(raw).into_owned()), next))
        }
        b'g' => {
            let n = *data.get(at).ok_or_else(|| SdbusError::protocol("truncated signature len"))? as usize;
            let start = at + 1;
            let end = start + n;
            let raw = data.get(start..end).ok_or_else(|| SdbusError::protocol("truncated signature"))?;
            let next = end + 1;
            if next > data.len() {
                return Err(SdbusError::protocol("missing signature NUL"));
            }
            Ok((DbusVal::Str(String::from_utf8_lossy(raw).into_owned()), next))
        }
        b'y' => {
            let v = *data.get(at).ok_or_else(|| SdbusError::protocol("truncated byte"))?;
            Ok((DbusVal::Byte(v), at + 1))
        }
        b'b' => Ok((DbusVal::Bool(read_u32(data, at)? != 0), at + 4)),
        b'u' => Ok((DbusVal::U32(read_u32(data, at)?), at + 4)),
        b'i' => Ok((DbusVal::I32(read_u32(data, at)? as i32), at + 4)),
        b't' => Ok((DbusVal::U64(read_u64(data, at)?), at + 8)),
        b'x' => Ok((DbusVal::I64(read_u64(data, at)? as i64), at + 8)),
        b'd' => Ok((DbusVal::F64(f64::from_bits(read_u64(data, at)?)), at + 8)),
        b'v' => {
            let (inner_v, next) = get_val(data, at, "g")?;
            let DbusVal::Str(inner) = inner_v else {
                return Err(SdbusError::protocol("invalid variant signature"));
            };
            let (val, next) = get_val(data, next, &inner)?;
            Ok((DbusVal::Variant(inner, Box::new(val)), next))
        }
        b'a' => {
            let elem_end = one_type(bytes, 1)?;
            let elem = &sig[1..elem_end];
            let elem_first = elem.as_bytes().first().copied().ok_or_else(|| SdbusError::protocol("empty array elem"))?;
            let n = read_u32(data, at)? as usize;
            at += 4;
            let elem_align = align_of(elem_first)?;
            if elem_align > 1 {
                let rem = at % elem_align;
                if rem != 0 {
                    at += elem_align - rem;
                }
            }
            let end = at.checked_add(n).ok_or_else(|| SdbusError::protocol("array length overflow"))?;
            if end > data.len() {
                return Err(SdbusError::protocol("truncated array"));
            }
            let mut out = Vec::new();
            while at < end {
                let (val, next) = get_val(data, at, elem)?;
                out.push(val);
                at = next;
            }
            Ok((DbusVal::Array(out), end))
        }
        b'(' | DBUS_DICT_OPEN => {
            let close = if c == b'(' { b')' } else { DBUS_DICT_CLOSE };
            let mut out = Vec::new();
            let mut i = 1;
            while bytes.get(i).copied() != Some(close) {
                let j = one_type(bytes, i)?;
                let (val, next) = get_val(data, at, &sig[i..j])?;
                out.push(val);
                at = next;
                i = j;
            }
            Ok((DbusVal::Struct(out), at))
        }
        other => Err(SdbusError::protocol(format!("unsupported D-Bus type {:?}", other as char))),
    }
}

/// Encode one METHOD_CALL message's bytes: header, fields, body.
pub fn encode_message(
    serial: u32,
    member: &str,
    signature: &str,
    args: &[DbusVal],
    path: &str,
    interface: &str,
    destination: &str,
) -> Result<Vec<u8>, SdbusError> {
    let mut body = Vec::new();
    let sig_bytes = signature.as_bytes();
    let mut i = 0;
    for arg in args {
        let j = one_type(sig_bytes, i)?;
        put_val(&mut body, &signature[i..j], arg)?;
        i = j;
    }
    if i != sig_bytes.len() {
        return Err(SdbusError::protocol("signature/args count mismatch"));
    }
    let mut fields = vec![
        DbusVal::Struct(vec![DbusVal::Byte(FIELD_PATH), DbusVal::Variant("o".into(), Box::new(DbusVal::Str(path.into())))]),
        DbusVal::Struct(vec![DbusVal::Byte(FIELD_INTERFACE), DbusVal::Variant("s".into(), Box::new(DbusVal::Str(interface.into())))]),
        DbusVal::Struct(vec![DbusVal::Byte(FIELD_MEMBER), DbusVal::Variant("s".into(), Box::new(DbusVal::Str(member.into())))]),
        DbusVal::Struct(vec![DbusVal::Byte(FIELD_DESTINATION), DbusVal::Variant("s".into(), Box::new(DbusVal::Str(destination.into())))]),
    ];
    if !signature.is_empty() {
        fields.push(DbusVal::Struct(vec![
            DbusVal::Byte(FIELD_SIGNATURE),
            DbusVal::Variant("g".into(), Box::new(DbusVal::Str(signature.into()))),
        ]));
    }
    let body_len = u32::try_from(body.len()).map_err(|_| SdbusError::protocol("body too large"))?;
    let mut head = Vec::with_capacity(128 + body.len());
    head.push(b'l');
    head.push(METHOD_CALL);
    head.push(0);
    head.push(1);
    head.extend_from_slice(&body_len.to_le_bytes());
    head.extend_from_slice(&serial.to_le_bytes());
    put_val(&mut head, "a(yv)", &DbusVal::Array(fields))?;
    pad(&mut head, 8);
    head.extend_from_slice(&body);
    Ok(head)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParsedMessage {
    pub kind: u8,
    pub serial: u32,
    pub reply_serial: Option<u32>,
    pub member: Option<String>,
    pub error_name: Option<String>,
    pub signature: String,
    pub values: Vec<DbusVal>,
    pub total: usize,
}

/// Parse the message at the start of `data`, or `Ok(None)` when `data` holds less than one complete frame.
pub fn parse_message(data: &[u8], decode_body: bool) -> Result<Option<ParsedMessage>, SdbusError> {
    if data.len() < 16 {
        return Ok(None);
    }
    if data[0] != b'l' {
        return Err(SdbusError::protocol("big-endian reply"));
    }
    let kind = data[1];
    let body_len = read_u32(data, 4)? as usize;
    let serial = read_u32(data, 8)?;
    let fields_len = read_u32(data, 12)? as usize;
    let mut head_end = 16usize
        .checked_add(fields_len)
        .ok_or_else(|| SdbusError::protocol("header length overflow"))?;
    let rem = head_end % 8;
    if rem != 0 {
        head_end = head_end.checked_add(8 - rem).ok_or_else(|| SdbusError::protocol("header align overflow"))?;
    }
    let total = head_end
        .checked_add(body_len)
        .ok_or_else(|| SdbusError::protocol("message length overflow"))?;
    if total > MAX_MSG_BYTES {
        return Err(SdbusError::protocol("message exceeds size bound"));
    }
    if data.len() < total {
        return Ok(None);
    }
    let (fields_val, _) = get_val(&data[..head_end], 12, "a(yv)")?;
    let mut reply_serial = None;
    let mut member = None;
    let mut error_name = None;
    let mut signature = String::new();
    if let DbusVal::Array(entries) = fields_val {
        for entry in entries {
            if let DbusVal::Struct(mut pair) = entry {
                if pair.len() == 2 {
                    if let (Some(val), Some(code)) = (pair.pop(), pair.pop()) {
                        if let (DbusVal::Byte(code), DbusVal::Variant(_, inner)) = (code, val) {
                            match (code, *inner) {
                                (FIELD_REPLY_SERIAL, DbusVal::U32(s)) => reply_serial = Some(s),
                                (FIELD_MEMBER, DbusVal::Str(m)) => member = Some(m),
                                (FIELD_ERROR_NAME, DbusVal::Str(e)) => error_name = Some(e),
                                (FIELD_SIGNATURE, DbusVal::Str(g)) => signature = g,
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }
    let mut values = Vec::new();
    if decode_body && !signature.is_empty() {
        let sig_bytes = signature.as_bytes();
        let mut at = head_end;
        let mut i = 0;
        while i < sig_bytes.len() {
            let j = one_type(sig_bytes, i)?;
            let (v, next) = get_val(&data[..total], at, &signature[i..j])?;
            values.push(v);
            at = next;
            i = j;
        }
    }
    Ok(Some(ParsedMessage {
        kind,
        serial,
        reply_serial,
        member,
        error_name,
        signature,
        values,
        total,
    }))
}

pub type ConnectFn = Arc<dyn Fn() -> Result<UnixStream, SdbusError> + Send + Sync>;

fn open_private_socket(path: &PathBuf, timeout: Duration) -> Result<UnixStream, SdbusError> {
    let mut stream = UnixStream::connect(path).map_err(|e| SdbusError::disconnected(e.to_string()))?;
    stream.set_read_timeout(Some(timeout)).map_err(|e| SdbusError::disconnected(e.to_string()))?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| SdbusError::disconnected(e.to_string()))?;
    let uid_str = fleetd_infra::fs::current_uid().to_string();
    let mut hex = String::with_capacity(uid_str.len() * 2);
    for b in uid_str.as_bytes() {
        hex.push_str(&format!("{b:02x}"));
    }
    let auth = format!("\0AUTH EXTERNAL {hex}\r\n");
    stream.write_all(auth.as_bytes()).map_err(|e| SdbusError::disconnected(e.to_string()))?;
    let mut line = Vec::new();
    let mut chunk = [0u8; 256];
    while !line.ends_with(b"\r\n") {
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(SdbusError::disconnected(e.to_string())),
        };
        if n == 0 {
            return Err(SdbusError::auth_failed("the manager closed the socket"));
        }
        line.extend_from_slice(&chunk[..n]);
        if line.len() > 4096 {
            return Err(SdbusError::auth_failed("auth reply too long"));
        }
    }
    if !line.starts_with(b"OK ") {
        let text = String::from_utf8_lossy(&line).trim().to_string();
        return Err(SdbusError::auth_failed(text));
    }
    stream.write_all(b"BEGIN\r\n").map_err(|e| SdbusError::disconnected(e.to_string()))?;
    Ok(stream)
}

struct ManagerInner {
    sock: Option<UnixStream>,
    buf: Vec<u8>,
    serial: u32,
    opened: u64,
}

/// The resident's connection to the user systemd manager, opened by a call and kept until [`Manager::close`].
/// Thread-safe: one call at a time on the socket.
pub struct Manager {
    connect: ConnectFn,
    inner: Mutex<ManagerInner>,
}

impl Manager {
    pub fn new(path: Option<PathBuf>, timeout: Duration) -> Self {
        let sock_path = path.unwrap_or_else(|| {
            let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
            private_socket(xdg.as_deref())
        });
        let connect: ConnectFn = Arc::new(move || open_private_socket(&sock_path, timeout));
        Self::with_connector(connect)
    }

    pub fn with_connector(connect: ConnectFn) -> Self {
        Self {
            connect,
            inner: Mutex::new(ManagerInner {
                sock: None,
                buf: Vec::new(),
                serial: 0,
                opened: 0,
            }),
        }
    }

    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.sock = None;
        guard.buf.clear();
    }

    fn roundtrip(
        inner: &mut ManagerInner,
        connect: &ConnectFn,
        member: &str,
        signature: &str,
        args: &[DbusVal],
    ) -> Result<Vec<DbusVal>, SdbusError> {
        if inner.sock.is_none() {
            inner.sock = Some(connect()?);
            inner.buf.clear();
            inner.opened += 1;
        }
        inner.serial = if inner.serial == u32::MAX { 1 } else { inner.serial + 1 };
        let serial = inner.serial;
        let bytes = encode_message(serial, member, signature, args, SYSTEMD_PATH, MANAGER, SYSTEMD)?;
        inner
            .sock
            .as_mut()
            .expect("sock opened")
            .write_all(&bytes)
            .map_err(|e| SdbusError::disconnected(e.to_string()))?;
        let mut tmp = [0u8; 65536];
        loop {
            let Some(header) = parse_message(&inner.buf, false)? else {
                let n = loop {
                    match inner
                        .sock
                        .as_mut()
                        .expect("sock open")
                        .read(&mut tmp)
                    {
                        Ok(n) => break n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(SdbusError::disconnected(e.to_string())),
                    }
                };
                if n == 0 {
                    return Err(SdbusError::disconnected("the manager closed the connection"));
                }
                inner.buf.extend_from_slice(&tmp[..n]);
                if inner.buf.len() > MAX_MSG_BYTES {
                    return Err(SdbusError::protocol("receive buffer exceeded bound"));
                }
                continue;
            };
            let total = header.total;
            let frame: Vec<u8> = inner.buf.drain(..total).collect();
            if header.reply_serial != Some(serial) || (header.kind != METHOD_RETURN && header.kind != ERROR) {
                continue; // signal or another serial's answer: skip while keeping trailing bytes in inner.buf
            }
            let full = parse_message(&frame, true)?
                .ok_or_else(|| SdbusError::protocol("complete frame failed re-parse"))?;
            if full.kind == ERROR {
                let err_name = full.error_name.unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".into());
                let msg = match full.values.first() {
                    Some(DbusVal::Str(s)) => s.clone(),
                    _ => String::new(),
                };
                return Err(SdbusError::new(err_name, msg));
            }
            return Ok(full.values);
        }
    }

    /// Call the manager; a broken connection is dropped and retried once. A D-Bus error from the manager is never retried.
    pub fn call(&self, member: &str, signature: &str, args: &[DbusVal]) -> Result<Vec<DbusVal>, SdbusError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            match Self::roundtrip(&mut inner, &self.connect, member, signature, args) {
                Ok(values) => return Ok(values),
                Err(err) => {
                    if !err.is_retryable() {
                        return Err(err);
                    }
                    inner.sock = None;
                    inner.buf.clear();
                    if attempt == 1 {
                        return Err(err);
                    }
                }
            }
        }
        Err(SdbusError::disconnected("exhausted attempts"))
    }

    /// `StartTransientUnit(unit, mode, [(name, (sig, value))], [])` -> job object path.
    pub fn start_transient_unit(
        &self,
        unit: &str,
        props: &[ScopeProp],
        mode: &str,
    ) -> Result<Option<String>, SdbusError> {
        let encoded_props: Vec<DbusVal> = props
            .iter()
            .map(|p| {
                DbusVal::Struct(vec![
                    DbusVal::Str(p.name.clone()),
                    DbusVal::Variant(p.sig.clone(), Box::new(p.value.clone())),
                ])
            })
            .collect();
        let out = self.call(
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &[
                DbusVal::Str(unit.into()),
                DbusVal::Str(mode.into()),
                DbusVal::Array(encoded_props),
                DbusVal::Array(Vec::new()),
            ],
        )?;
        Ok(match out.into_iter().next() {
            Some(DbusVal::Str(s)) => Some(s),
            _ => None,
        })
    }
}
