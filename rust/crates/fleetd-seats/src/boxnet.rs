use serde_json::Value;
use std::net::{Ipv4Addr, SocketAddr};

const KEY: &str = "seats.sandbox_destinations";

#[derive(Clone, Debug)]
pub struct Policy(Vec<(String, u16)>);

impl Policy {
    /// Validate even the words for other projects before keeping this project's destinations.
    pub fn for_project(project: &str, words: &Value) -> Result<Self, String> {
        let mut allowed = Vec::new();
        for (i, word) in words.as_array().ok_or_else(|| format!("{KEY} must be a list"))?.iter().enumerate() {
            let (name, host, port) = word.as_str().and_then(parse).ok_or_else(|| {
                format!("{KEY} word {} must name an allowed project=host:port", i + 1)
            })?;
            if name == project {
                allowed.push((host.to_owned(), port));
            }
        }
        if allowed.is_empty() {
            return Err(format!("{KEY} names no destination for {project}"));
        }
        Ok(Self(allowed))
    }

    /// Connect only to the returned address, never by resolving the name again.
    pub fn destination(&self, host: &str, port: u16,
        resolve: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, String>,
    ) -> Result<SocketAddr, String> {
        let (name, _) = self.0.iter().find(|(h, p)| h == host && *p == port)
            .ok_or_else(|| format!("destination not listed in {KEY}"))?;
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return Ok(SocketAddr::from((ip, port)));
        }
        // IPv6 is never dialled, and most model makers answer with it beside their IPv4.
        let answers: Vec<_> = resolve(name, port)?.into_iter().filter(SocketAddr::is_ipv4).collect();
        if answers.iter().any(|a| !matches!(a, SocketAddr::V4(v) if v.port() == port && public(*v.ip()))) {
            return Err("destination must resolve only to public IPv4 at the listed port".into());
        }
        answers.first().copied().ok_or_else(|| "destination did not resolve".into())
    }
}

fn parse(word: &str) -> Option<(&str, &str, u16)> {
    let (project, target) = word.split_once('=')?;
    // Same component check as sandbox_projects. `folder` only constructs a path.
    crate::ownaccount::folder(std::path::Path::new(""), project)?;
    let (host, digits) = target.split_once(':')?;
    let port = digits.parse::<u16>().ok()?;
    if port == 0 || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let valid = match host.parse::<Ipv4Addr>() {
        // A project's private model server must be named by address, never by DNS.
        Ok(ip) => ip.is_private() || public(ip),
        Err(_) => host.len() <= 253 && host.contains('.') && host.ends_with(|c: char| c.is_ascii_alphabetic())
            && host.split('.').all(|label| (1..=63).contains(&label.len())
                && !label.starts_with('-') && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
    };
    valid.then_some((project, host, port))
}

// Exclude special-use blocks in full, including protocol assignments and former 6to4 relay addresses.
fn public(ip: Ipv4Addr) -> bool {
    !ip.is_private() && !ip.is_documentation() && !ip.is_link_local() && !ip.is_loopback()
        && !matches!(ip.octets(), [0 | 224..=255, ..] | [100, 64..=127, ..] | [192, 0, 0, _]
            | [192, 88, 99, _] | [198, 18..=19, ..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy() -> Policy {
        Policy::for_project("shop", &json!(["shop=api.example:443", "shop=10.0.0.2:80", "shop=172.16.0.1:443", "other=other.example:443"])).unwrap()
    }

    #[test]
    fn requires_a_nonempty_project_and_validates_every_word() {
        for words in [json!(null), json!([]), json!("shop=api.example:443"), json!(["other=api.example:443"]),
            json!(["shop=api.example:443", false])] {
            assert!(Policy::for_project("shop", &words).is_err());
        }
        for bad in ["=api.example:80", "*=api.example:80", "x=*.example:80", "x=a..example:80", "x=:80",
            "x=api.example:0", "x=api.example:+1", "x=api.example:65536", "x=api.example:80/", "x=127.1:80"] {
            assert!(Policy::for_project("shop", &json!(["shop=api.example:443", bad])).is_err(), "{bad}");
        }
    }

    #[test]
    fn exact_before_lookup_and_pins_first_of_one_lookup() {
        let policy = policy();
        for (host, port) in [("other.example", 443), ("api.example", 80), ("sub.api.example", 443),
            ("10.0.0.2", 443), ("10.0.0.3", 80)] {
            assert!(policy.destination(host, port, |_, _| panic!()).is_err());
        }
        let literal = policy.destination("10.0.0.2", 80, |_, _| panic!()).unwrap();
        assert_eq!(literal, SocketAddr::from(([10, 0, 0, 2], 80)));
        let first = SocketAddr::from(([8, 8, 8, 8], 443));
        let mut calls = 0;
        let pinned = policy.destination("api.example", 443, |host, port| {
            calls += 1;
            assert_eq!((host, port), ("api.example", 443));
            Ok(vec![first, SocketAddr::from(([1, 1, 1, 1], port))])
        }).unwrap();
        assert_eq!((calls, pinned), (1, first));
    }

    #[test]
    fn one_bad_answer_denies_all_even_for_an_explicitly_listed_private_ip() {
        let policy = policy();
        assert!(policy.destination("api.example", 443, |_, _| Ok(vec![])).is_err());
        assert!(policy.destination("api.example", 443, |_, _| Err("offline".into())).is_err());
        for bad in ["0.0.0.0", "0.1.2.3", "127.1.2.3", "169.254.1.1", "100.64.0.0", "192.0.0.1", "192.0.2.1",
            "192.88.99.1", "198.19.1.1", "224.0.0.1", "240.0.0.1", "255.255.255.255"] {
            assert!(Policy::for_project("shop", &json!([format!("shop={bad}:443")])).is_err(), "{bad}");
            deny_mixed(&policy, &format!("{bad}:443"));
        }
        assert!(Policy::for_project("shop", &json!(["shop=[::ffff:8.8.8.8]:443"])).is_err());
        for bad in ["10.0.0.2:443", "172.16.0.1:443", "192.168.0.1:443", "8.8.4.4:80"] {
            deny_mixed(&policy, bad);
        }
    }

    #[test]
    fn an_ipv6_answer_is_passed_over_and_never_dialled() {
        let ask = |all: &[&str]| policy().destination("api.example", 443, |_, _| Ok(all.iter().map(|a| a.parse().unwrap()).collect()));
        let v4: SocketAddr = "8.8.8.8:443".parse().unwrap();
        for v6 in ["[2606:4700::1]:443", "[::1]:443", "[::ffff:127.0.0.1]:443", "[::ffff:8.8.4.4]:443"] {
            assert_eq!(ask(&[v6, "8.8.8.8:443"]), Ok(v4), "{v6}");
            assert!(ask(&[v6]).is_err(), "{v6}");
            assert!(ask(&[v6, "10.0.0.2:443"]).is_err(), "{v6}");
        }
    }

    fn deny_mixed(policy: &Policy, bad: &str) {
        let result = policy.destination("api.example", 443, |_, _| Ok(vec!["8.8.8.8:443".parse().unwrap(), bad.parse().unwrap()]));
        assert!(result.is_err(), "{bad}");
    }
}
