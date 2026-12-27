//! Which nodes fabd may open a connection to.
//!
//! The node inventory is the owner's word on which boxes fab uses. When its rendered ssh login went with the row,
//! those logins fell through the config's `Host *` to the default user, his own account. So every ssh fabd starts
//! asks here first (`Dial`): a node the inventory no longer names is not dialed at all, and one whose row states a
//! login is dialed only while the rendered ssh config carries it.
use crate::lent::Lent;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::RwLock;

/// The first words of the ssh config the fabd-node pass renders from the inventory's `login` rows. A config that does not
/// open with them is the operator's own, and its logins are the operator's to state.
pub(crate) const RENDERED_LOGINS: &str = "# Rendered by each fabd-node pass";

/// The `login` an inventory row states: its user, when it names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatedLogin { pub user: Option<String> }

/// One per service: every clone of its FabConfig shares it.
#[derive(Debug, Default)]
pub struct NodeContact {
    /// Each host the inventory names for work, with the login its row states: none of them when its last box was taken out.
    /// None: no inventory names any box, so the records stand in.
    named: RwLock<Option<BTreeMap<String, Option<StatedLogin>>>>,
    /// The machines lent for a time (crate::lent): in no inventory, and dialed by their own rows, each with the ssh words that do.
    lent: RwLock<BTreeMap<String, (Lent, Vec<String>)>>,
    /// Those of them whose folder is being taken away: nothing new is dialed there.
    closed: RwLock<BTreeSet<String>>,
}

impl NodeContact {
    pub(crate) fn learn(&self, rows: Option<BTreeMap<String, Option<StatedLogin>>>) {
        *self.named.write().unwrap_or_else(|e| e.into_inner()) = rows;
    }

    pub(crate) fn learn_lent(&self, rows: BTreeMap<String, (Lent, Vec<String>)>) {
        self.closed.write().unwrap_or_else(|e| e.into_inner()).retain(|name| rows.contains_key(name));
        *self.lent.write().unwrap_or_else(|e| e.into_inner()) = rows;
    }

    pub(crate) fn lent(&self, host: &str) -> Option<Lent> { self.lent.read().unwrap_or_else(|e| e.into_inner()).get(host).map(|(row, _)| row.clone()) }

    /// The ssh words for a lent machine, and its node root.
    pub(crate) fn lent_dial(&self, host: &str) -> Option<(Vec<String>, String)> {
        self.lent.read().unwrap_or_else(|e| e.into_inner()).get(host).map(|(row, words)| (words.clone(), row.root.clone()))
    }

    pub(crate) fn any_lent(&self) -> bool { !self.lent.read().unwrap_or_else(|e| e.into_inner()).is_empty() }

    pub(crate) fn is_closed(&self, host: &str) -> bool { self.closed.read().unwrap_or_else(|e| e.into_inner()).contains(host) }
    pub(crate) fn close_lent(&self, host: &str) { self.closed.write().unwrap_or_else(|e| e.into_inner()).insert(host.to_owned()); }

    /// The inventory has a row for `host`.
    pub(crate) fn has_row(&self, host: &str) -> bool {
        self.named.read().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key(host))
    }

    /// An inventory is read and has no row for `host`.
    pub(crate) fn left(&self, host: &str) -> bool {
        self.lent(host).is_none() && self.named.read().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| !m.contains_key(host))
    }

    /// Why fabd opens no connection to `host` with this ssh argv, or None.
    pub(crate) fn refusal(&self, host: &str, ssh: &[String]) -> Option<String> {
        if self.lent(host).is_some() {
            return self.closed.read().unwrap_or_else(|e| e.into_inner()).contains(host)
                .then(|| format!("{host} is leaving: fab takes its folder away there and dials it for nothing else"));
        }
        if self.left(host) { return Some(left_words(host)); }
        let login = self.named.read().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(host)?.clone()?;
        let whose = login.user.as_ref().map_or_else(String::new, |u| format!(" as {u}"));
        let Some(path) = crate::fabd_node::own_config(ssh) else {
            let names_user = ssh.iter().any(|a| a.starts_with("-l") || a.to_ascii_lowercase().contains("user="));
            return (!names_user).then(|| format!("{host}: the node inventory states its login{whose}, and fabd's ssh reads no config that carries it: not dialed as another user"));
        };
        let text = match fleetd_infra::fs::read_regular(std::path::Path::new(path)) {
            Ok(raw) => String::from_utf8_lossy(&raw).into_owned(),
            Err(e) => return Some(format!("{host}: the node inventory states its login{whose}, and {path} does not read ({e}): not dialed as another user")),
        };
        if !text.starts_with(RENDERED_LOGINS) || rendered(&text, host, &login) { return None; }
        Some(format!("{host}: the node inventory states its login{whose}, and {path} has no such row for it: not dialed as another user (the next fabd-node pass renders it)"))
    }
}

/// What a node reads as once the inventory no longer names it: its probe error, its placement refusal and fabd's log line.
pub(crate) fn left_words(host: &str) -> String {
    format!("the node inventory no longer names {host}: fab neither dials it nor places work there (fab node remove {host} drops its record)")
}

/// `text` has a `Host host` stanza with the stated user, if one is stated.
fn rendered(text: &str, host: &str, login: &StatedLogin) -> bool {
    let (mut here, mut row, mut user) = (false, false, None);
    for line in text.lines() {
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some("Host"), name) => { here = name == Some(host); row |= here; }
            (Some("User"), Some(u)) if here && user.is_none() => user = Some(u),
            _ => {}
        }
    }
    row && (login.user.is_none() || login.user.as_deref() == user)
}

#[cfg(test)]
mod tests {
    use super::*;

    // danger: login: a box taken out of the inventory goes on getting logins, and then as another user.
    #[test]
    fn a_node_is_dialed_only_by_its_row_and_only_with_its_stated_login() {
        let dir = std::env::temp_dir().join(format!("fab-node-contact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ssh_config");
        let ssh: Vec<String> = ["ssh".into(), "-F".into(), path.display().to_string(), "--".into()].to_vec();
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        let fab = || Some(StatedLogin { user: Some("fab".into()) });
        let book = NodeContact::default();
        assert_eq!(book.refusal("any", &ssh), None, "no inventory: the records stand in");
        book.learn(Some(BTreeMap::from([("a".to_owned(), fab()), ("b".to_owned(), None)])));
        assert!(book.refusal("gone", &ssh).unwrap().contains("no longer names gone"));
        let head = format!("{RENDERED_LOGINS} (x).\n");
        write(&format!("{head}Host a\n    User fab\nHost *\nInclude ~/.ssh/config\n"));
        assert_eq!((book.refusal("a", &ssh), book.refusal("b", &ssh)), (None, None), "b states no login");
        write(&format!("{head}Host b\n    User fab\nHost *\n    User me\n"));
        assert!(book.refusal("a", &ssh).unwrap().contains("a: the node inventory states its login as fab"), "the row went");
        write(&format!("{head}Host a\n    User me\n"));
        assert!(book.refusal("a", &ssh).is_some(), "another user");
        write("Host build-*\n    User fab\n");
        assert_eq!(book.refusal("a", &ssh), None, "the operator's own config");
        assert!(book.refusal("a", &["ssh".into(), "--".into()]).is_some(), "no config at all");
        assert_eq!(book.refusal("a", &["ssh".into(), "-l".into(), "fab".into(), "--".into()]), None, "the argv names the user");
        book.learn(None);
        assert_eq!(book.refusal("gone", &ssh), None, "an inventory that names no box: the records stand in");
        std::fs::remove_dir_all(dir).unwrap();
    }
}