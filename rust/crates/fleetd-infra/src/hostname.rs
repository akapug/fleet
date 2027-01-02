
/// This machine's short host name as one DNS label: the kernel's node name up to its first dot, lowercased, every
/// character outside `[a-z0-9-]` dropped. Empty when the name cannot be read.
pub fn machine_short_hostname() -> String {
    machine_hostname_raw().map_or_else(String::new, |raw| short_label(&raw))
}

/// This machine's short host name AS SPELLED: the name up to its first dot, trimmed, with no lowercasing and no
/// character dropped. Empty when the name cannot be read. The readers that compare against a name a person wrote
/// (a setting) or fab named (a node host) call this, so a machine named `Test-Mac-Book-2` matches the setting
/// that names it as that person spelled it; the DNS-label readers call [`machine_short_hostname`].
pub fn machine_short_hostname_as_spelled() -> String {
    machine_hostname_raw().map_or_else(String::new, |raw| short_label_as_spelled(&raw))
}

/// The machine's own name as the system gave it, before any label shaping: None when it cannot be read. The one
/// source both [`machine_short_hostname`] and [`machine_short_hostname_as_spelled`] shape.
fn machine_hostname_raw() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        ["/proc/sys/kernel/hostname", "/etc/hostname"].into_iter()
            .find_map(|path| String::from_utf8(crate::fs::read_regular(path.as_ref()).ok()?).ok())
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::process::Command::new("/bin/hostname")
            .output()
            .or_else(|_| std::process::Command::new("hostname").output())
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()))
    }
}

/// The first dot-free label of `raw`, lowercased, every character outside `[a-z0-9-]` dropped, hyphens at either
/// end trimmed. Pure: the same input always gives the same label.
pub fn short_label(raw: &str) -> String {
    let label: String = short_label_as_spelled(raw)
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    label.trim_matches('-').to_owned()
}

/// The first dot-free label of `raw` AS SPELLED: trimmed, up to its first dot, with no lowercasing and no
/// character dropped. Pure: the same input always gives the same label.
pub fn short_label_as_spelled(raw: &str) -> String {
    raw.trim().split('.').next().unwrap_or("").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_label_is_the_first_dot_free_lower_dns_label() {
        assert_eq!(short_label("Dev-MacBook.example\n"), "dev-macbook");
        assert_eq!(short_label(""), "");
        assert_eq!(short_label("   "), "");
        assert_eq!(short_label("."), "");
        // Characters outside [a-z0-9-] drop out; the case folds; a dot ends the label.
        assert_eq!(short_label("node-a.example"), "node-a");
        assert_eq!(short_label("--node--.example"), "node");
    }

    #[test]
    fn short_label_as_spelled_keeps_case_and_characters_to_the_first_dot() {
        assert_eq!(short_label_as_spelled("Hub-Box.example"), "Hub-Box");
        assert_eq!(short_label_as_spelled("Test-Mac-Book-2.example"), "Test-Mac-Book-2");
        assert_eq!(short_label_as_spelled("dev_box.example\n"), "dev_box");
        assert_eq!(short_label_as_spelled(""), "");
        assert_eq!(short_label_as_spelled("   "), "");
        assert_eq!(short_label_as_spelled("."), "");
        // short_label is short_label_as_spelled shaped into a DNS label.
        assert_eq!(short_label("Hub-Box.example"), short_label(&short_label_as_spelled("Hub-Box.example")));
    }

    /// The label the machine_short_hostname readers produce is always one DNS label (or empty, which is the
    /// callers' own word to give), whatever this machine's name is.
    #[test]
    fn machine_short_hostname_is_a_dns_label_or_empty() {
        let host = machine_short_hostname();
        assert!(
            host.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "machine_short_hostname {host:?} carries a character outside [a-z0-9-]"
        );
        assert!(!host.starts_with('-') && !host.ends_with('-'), "machine_short_hostname {host:?} ends a label with a hyphen");
    }

    /// The as-spelled machine name is the machine's first label as the system spelled it: on Linux it is the
    /// kernel's node name up to its first dot, and shaping it with [`short_label`] gives the DNS label.
    #[cfg(target_os = "linux")]
    #[test]
    fn machine_short_hostname_as_spelled_shapes_into_the_dns_label() {
        let spelled = machine_short_hostname_as_spelled();
        assert_eq!(short_label(&spelled), machine_short_hostname());
    }
}