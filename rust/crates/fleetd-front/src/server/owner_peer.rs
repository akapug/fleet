//! Socket peer metadata only. Neither request headers nor a cached IP-to-user mapping are evidence.
use super::{normalize_ip, tailnet_name_from_status, validate_name, TAILNET_NAME_SUFFIX};
use fleetd_console::listen::is_tailnet_ip;
use fleetd_infra::time::UtcTimestamp;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

type Identity = (String, String, String);

/// The stable node ID and operating system of the device behind `peer`, as its tailscale client reported them to the
/// daemon: no browser word. It admits nothing; the caller has the device's identity already.
pub(super) fn os(peer: SocketAddr, bind: IpAddr, limit: usize, timeout: Duration) -> Option<(String, String)> {
    let deadline = Instant::now().checked_add(timeout)?;
    let fetch = daemon(peer, bind, limit, timeout, deadline)?.1;
    system_of(&fetch(&format!("whois?addr={}&proto=tcp", SocketAddr::new(normalize_ip(peer.ip()), peer.port())))?)
}

fn system_of(who: &Value) -> Option<(String, String)> {
    let node = who.get("Node")?;
    Some((text(node, "StableID")?.to_owned(), node["Hostinfo"]["OS"].as_str()?.to_owned()))
}

pub(super) fn identity(
    peer: SocketAddr,
    bind: IpAddr,
    limit: usize,
    timeout: Duration,
) -> Option<Identity> {
    let deadline = Instant::now().checked_add(timeout)?;
    let (peer, fetch) = daemon(peer, bind, limit, timeout, deadline)?;
    let who = fetch(&format!("whois?addr={peer}&proto=tcp"))?;
    let status = fetch("status?peers=true")?;
    proof(&who, &status, peer.ip(), normalize_ip(bind))
}

/// The two tailnet addresses checked and the system daemon ready to be asked: the normalized peer and the asker.
fn daemon(
    peer: SocketAddr,
    bind: IpAddr,
    limit: usize,
    timeout: Duration,
    deadline: Instant,
) -> Option<(SocketAddr, impl Fn(&str) -> Option<Value>)> {
    let peer = SocketAddr::new(normalize_ip(peer.ip()), peer.port());
    let bind = normalize_ip(bind);
    if !is_tailnet_ip(peer.ip())
        || !is_tailnet_ip(bind)
        || peer.ip() == bind
        || peer.port() == 0
        || limit == 0
        || timeout.is_zero()
    {
        return None;
    }
    let path = socket()?;
    let fetch = move |target: &str| {
        deadline.checked_duration_since(Instant::now())?;
        request(UnixStream::connect(path).ok()?, target, limit, deadline)
    };
    Some((peer, fetch))
}

/// Only the system daemon, never a caller-supplied socket. The console's
/// bounded worker pool also limits time spent waiting for connect itself.
fn socket() -> Option<&'static str> {
    let path = "/var/run/tailscale/tailscaled.sock";
    let meta = std::fs::symlink_metadata(path).ok()?;
    (meta.file_type().is_socket() && meta.uid() == 0).then_some(path)
}

/// The system daemon's own status with every device of the network, or None where no daemon answers.
pub(crate) fn status(limit: usize, timeout: Duration) -> Option<Value> {
    request(UnixStream::connect(socket()?).ok()?, "status?peers=true", limit, Instant::now().checked_add(timeout)?)
}

fn request(mut socket: UnixStream, path: &str, limit: usize, deadline: Instant) -> Option<Value> {
    let wire = format!("GET /localapi/v0/{path} HTTP/1.0\r\nHost: local-tailscaled.sock\r\nConnection: close\r\n\r\n");
    socket
        .set_write_timeout(Some(deadline.checked_duration_since(Instant::now())?))
        .ok()?;
    socket.write_all(wire.as_bytes()).ok()?;
    let mut response = Vec::new();
    let mut buf = [0; 4096];
    loop {
        socket
            .set_read_timeout(Some(deadline.checked_duration_since(Instant::now())?))
            .ok()?;
        let cap = buf.len().min((limit - response.len()).saturating_add(1));
        let n = socket.read(&mut buf[..cap]).ok()?;
        if n == 0 {
            break;
        }
        if n > limit - response.len() {
            return None;
        }
        response.extend_from_slice(&buf[..n]);
    }
    let (head, body) = std::str::from_utf8(&response)
        .ok()?
        .split_once("\r\n\r\n")?;
    let mut lines = head.split("\r\n");
    if !matches!(lines.next()?, "HTTP/1.0 200 OK" | "HTTP/1.1 200 OK") {
        return None;
    }
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("transfer-encoding") || name.trim() != name {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length")
            && length
                .replace(value.trim().parse::<usize>().ok()?)
                .is_some()
        {
            return None;
        }
    }
    if length.is_some_and(|n| n != body.len()) {
        return None;
    }
    serde_json::from_str(body).ok()
}

fn text<'a>(obj: &'a Value, field: &str) -> Option<&'a str> {
    let s = obj.get(field)?.as_str()?;
    (!s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control())).then_some(s)
}

fn current(row: &Value, now: UtcTimestamp) -> bool {
    !row.get("Expired").is_some_and(|v| v != false)
        && match row.get("KeyExpiry") {
            None => true,
            Some(v) if v == "0001-01-01T00:00:00Z" => true, // Go zero time: no expiry
            Some(v) => v
                .as_str()
                .and_then(UtcTimestamp::parse_rfc3339)
                .is_some_and(|expiry| expiry > now),
        }
}

fn personal(row: &Value) -> bool {
    ["ShareeNode", "UnsignedPeerAPIOnly", "IsWireGuardOnly"]
        .iter()
        .all(|k| row.get(*k).is_none_or(|v| v == false))
        && ["Sharer", "AltSharerUserID"]
            .iter()
            .all(|k| row.get(*k).is_none_or(|v| v.as_u64() == Some(0)))
        && row
            .get("Tags")
            .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty))
}

fn contains(row: &Value, ip: IpAddr) -> Option<bool> {
    let mut found = false;
    for addr in row.get("TailscaleIPs")?.as_array()? {
        found |= normalize_ip(addr.as_str()?.parse().ok()?) == ip;
    }
    Some(found)
}

fn proof(who: &Value, status: &Value, ip: IpAddr, bind: IpAddr) -> Option<Identity> {
    let now = UtcTimestamp::now()?;
    let this = status.get("Self")?;
    let local = tailnet_name_from_status(status, bind)?;
    let suffix = text(status.get("CurrentTailnet")?, "MagicDNSSuffix")?;
    let node = who.get("Node")?;
    let user = who.get("UserProfile")?;
    let id = text(node, "StableID")?;
    let uid = node.get("User")?.as_u64()?;
    let login = text(user, "LoginName")?;
    let name = text(node, "Name")?.strip_suffix('.')?.to_ascii_lowercase();
    validate_name("peer DNS name", &name, TAILNET_NAME_SUFFIX).ok()?;
    let (device, domain) = name.split_once('.')?;
    if status["BackendState"] != "Running"
        || !current(this, now)
        || contains(this, ip)?
        || text(this, "ID")? == id
        || local == name
        || local.split_once('.')?.1 != suffix
        || domain != suffix
        || !personal(node)
        || !current(node, now)
        // Peer responses omit this bool in tailscaled 1.98.4. Absence grants
        // nothing: the current network map must independently confirm the peer.
        || node.get("MachineAuthorized").is_some_and(|v| v != true)
        || node["Hostinfo"]["ShareeNode"].as_bool() == Some(true)
        || uid == 0
        || user["ID"].as_u64()? != uid
        || login == "tagged-devices"
    {
        return None;
    }
    // tailcfg.Node.Addresses are host prefixes. AllowedIPs may instead name routed subnets.
    let address = format!("{ip}/{}", if ip.is_ipv4() { 32 } else { 128 });
    if !node["Addresses"]
        .as_array()?
        .iter()
        .any(|a| a == address.as_str())
    {
        return None;
    }
    // ipnstate.PeerStatus.ID is the stable ID, NOT tailcfg.Node.ID. Require one and
    // only one row by either address or ID, with both matching the same current node.
    let mut matched = None;
    for (key, row) in status["Peer"].as_object()? {
        let at_ip = contains(row, ip)?;
        let same_id = row["ID"] == id;
        if at_ip || same_id {
            if !at_ip || !same_id || matched.is_some() || text(node, "Key")? != key {
                return None;
            }
            matched = Some(row);
        }
    }
    let row = matched?;
    let profile = status["User"].get(uid.to_string())?;
    if row["InNetworkMap"] != true
        || text(row, "PublicKey")? != text(node, "Key")?
        || !personal(row)
        || !current(row, now)
        || row["UserID"].as_u64()? != uid
        || row["DNSName"] != node["Name"]
        || profile["ID"].as_u64()? != uid
        || profile["LoginName"] != login
    {
        return None;
    }
    Some((login.to_owned(), id.to_owned(), device.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::net::Shutdown;

    fn peer_ip(n: u8) -> IpAddr {
        IpAddr::from([100, 64, 0, n])
    }

    fn fixture() -> (Value, Value, IpAddr, IpAddr) {
        let ip = peer_ip(2);
        let bind = peer_ip(1);
        let profile = json!({"ID":7,"LoginName":"person@example.invalid"});
        let suffix = format!("example{TAILNET_NAME_SUFFIX}");
        let dns = format!("phone.{suffix}.");
        let who = json!({"UserProfile":profile,"Node":{
            "ID":91,"StableID":"nPhone","User":7,"Name":dns,"Key":"nodekey:a",
            "Addresses":[format!("{ip}/32")],"Online":true,"Hostinfo":{"OS":"linux"},
            "KeyExpiry":"2099-01-01T00:00:00Z"
        }});
        let status = json!({"BackendState":"Running","CurrentTailnet":{"MagicDNSSuffix":suffix},
            "Self":{"ID":"nHub","TailscaleIPs":[bind],"DNSName":format!("hub.{suffix}.")},
            "Peer":{"nodekey:a":{"ID":"nPhone","UserID":7,"DNSName":dns,"PublicKey":"nodekey:a",
                "Online":true,"InNetworkMap":true,"TailscaleIPs":[ip],"KeyExpiry":"2099-01-01T00:00:00Z"}},
            "User":{"7":profile}});
        (who, status, ip, bind)
    }

    #[test]
    fn stable_peer_not_node_number_or_key() {
        let (mut who, mut status, ip, bind) = fixture();
        let expected = Some((
            "person@example.invalid".into(),
            "nPhone".into(),
            "phone".into(),
        ));
        assert_eq!(proof(&who, &status, ip, bind), expected);
        let v6 = IpAddr::from([0xfd7a_u16, 0x115c, 0xa1e0, 0, 0, 0, 0, 2]);
        who["Node"]["Addresses"] = json!([format!("{v6}/128")]);
        status["Peer"]["nodekey:a"]["TailscaleIPs"] = json!([v6]);
        assert_eq!(proof(&who, &status, v6, bind), expected);
    }

    #[test]
    fn the_system_is_the_daemons_word_for_the_named_node() {
        let (mut who, ..) = fixture();
        assert_eq!(system_of(&who), Some(("nPhone".into(), "linux".into())));
        who["Node"]["Hostinfo"] = json!({});
        assert_eq!(system_of(&who), None);
    }

    #[test]
    fn peer_wire_shape_1_98_4_omits_machine_authorized() {
        // Synthetic identifiers; mirror the omission on peer nodes in v1.98.4.
        let (who, mut status, ip, bind) = fixture();
        assert!(who["Node"].get("MachineAuthorized").is_none());
        assert_eq!(proof(&who, &status, ip, bind).unwrap().1, "nPhone");
        status["Peer"]["nodekey:a"]
            .as_object_mut()
            .unwrap()
            .remove("InNetworkMap");
        assert!(proof(&who, &status, ip, bind).is_none());
        status["Peer"]["nodekey:a"]["InNetworkMap"] = json!(true);
        status["Peer"]["nodekey:a"]["PublicKey"] = json!("nodekey:b");
        assert!(proof(&who, &status, ip, bind).is_none());
    }

    #[test]
    fn conflicting_or_ineligible_metadata_has_no_identity() {
        for (path, value) in [
            ("/Node/StableID", Value::Null),
            ("/Node/User", json!(8)),
            ("/Node/Key", json!("nodekey:b")),
            ("/Node/Tags", json!(["tag:test"])),
            ("/Node/Sharer", json!(7)),
            ("/Node/Expired", json!(true)),
            ("/Node/UnsignedPeerAPIOnly", json!(true)),
            ("/Node/Hostinfo", json!({"ShareeNode":true})),
            ("/Node/KeyExpiry", json!("2000-01-01T00:00:00Z")),
            ("/Node/MachineAuthorized", json!(false)),
            ("/Node/MachineAuthorized", Value::Null),
            ("/Peer/nodekey:a/ID", json!("nOther")),
            ("/Peer/nodekey:a/UserID", json!(8)),
            ("/Node/Addresses", json!([format!("{}/24", peer_ip(2))])),
            ("/UserProfile/LoginName", json!("")),
            ("/Self/ID", json!("nPhone")),
            ("/Self/TailscaleIPs", json!([peer_ip(1), peer_ip(2)])),
            ("/CurrentTailnet/MagicDNSSuffix", json!("other.invalid")),
            ("/User/7/LoginName", json!("other")),
            ("/Peer/nodekey:a/ShareeNode", json!(true)),
            ("/Peer/nodekey:a/AltSharerUserID", json!(8)),
            ("/Peer/nodekey:a/Expired", json!(true)),
            ("/Peer/nodekey:a/Tags", json!(["tag:test"])),
            ("/Peer/nodekey:a/InNetworkMap", json!(false)),
            ("/Peer/nodekey:a/TailscaleIPs", json!([peer_ip(0)])),
            (
                "/Peer/nodekey:b",
                json!({"ID":"other","TailscaleIPs":[peer_ip(2)]}),
            ),
            (
                "/Peer/nodekey:b",
                json!({"ID":"nPhone","TailscaleIPs":[peer_ip(0)]}),
            ),
        ] {
            let (mut who, mut status, ip, bind) = fixture();
            let (parent, key) = path.rsplit_once('/').unwrap();
            let root = if path.starts_with("/Node/") || path.starts_with("/UserProfile/") {
                &mut who
            } else {
                &mut status
            };
            root.pointer_mut(parent).unwrap()[key] = value;
            assert_eq!(proof(&who, &status, ip, bind), None, "{path}");
        }
    }

    #[test]
    fn local_http_is_close_delimited_capped_and_never_follows_redirects() {
        let peer = SocketAddr::new(peer_ip(2), 123);
        let exchange = |reply: &[u8], limit| {
            let (client, mut mock) = UnixStream::pair().unwrap();
            mock.write_all(reply).unwrap();
            mock.shutdown(Shutdown::Write).unwrap();
            let result = request(
                client,
                &format!("whois?addr={peer}&proto=tcp"),
                limit,
                Instant::now() + Duration::from_secs(1),
            );
            let mut sent = String::new();
            mock.read_to_string(&mut sent).unwrap();
            assert_eq!(sent, format!("GET /localapi/v0/whois?addr={peer}&proto=tcp HTTP/1.0\r\nHost: local-tailscaled.sock\r\nConnection: close\r\n\r\n"));
            result
        };
        let ok = b"HTTP/1.0 200 OK\r\n\r\n{}";
        assert_eq!(exchange(ok, ok.len()), Some(json!({})));
        assert_eq!(exchange(ok, ok.len() - 1), None);
        assert_eq!(
            exchange(b"HTTP/1.0 302 Found\r\nLocation: /\r\n\r\n{}", 100),
            None
        );
        assert_eq!(
            exchange(b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\n{}", 100),
            None
        );
        let (client, _silent) = UnixStream::pair().unwrap();
        assert_eq!(
            request(
                client,
                "status",
                100,
                Instant::now() + Duration::from_millis(10)
            ),
            None
        );
    }
}
