//! What a host really connects with once its group and identity are applied,
//! and what else in the vault depends on an item that is about to be deleted.
//!
//! The rules mirror `VaultManager::build_connection_config` in glyph-core: a
//! blank username is taken from the host's identity, then from the identities
//! of its groups (nearest first), then "root"; port 0 means "use the group's
//! default port", then 22. The list views use these so that a card never shows
//! `root@host:0` for a host that connects as `deploy@host:2222`.

use glyph_core::models::{HostGroup, IdentitySummary, ServerSummary, SshKeySummary};
use std::collections::HashSet;

/// Port stored for a host that takes its port from its group.
pub const INHERIT_PORT: u16 = 0;
const FALLBACK_USER: &str = "root";
const FALLBACK_PORT: u16 = 22;

/// The group with this id and its parents, nearest first. Stops at a missing
/// parent or at a cycle.
pub fn group_chain<'a>(groups: &'a [HostGroup], group_id: Option<&str>) -> Vec<&'a HostGroup> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = group_id;
    while let Some(gid) = cur {
        if !seen.insert(gid) {
            break;
        }
        let Some(grp) = groups.iter().find(|g| g.id == gid) else {
            break;
        };
        chain.push(grp);
        cur = grp.parent_id.as_deref();
    }
    chain
}

/// Username given by the identities that apply to a host with this identity
/// and group: the host's own identity first, then its groups' identities.
pub fn inherited_username<'a>(
    identity_id: Option<&str>,
    group_id: Option<&str>,
    groups: &[HostGroup],
    identities: &'a [IdentitySummary],
) -> Option<&'a str> {
    let own = identity_id.into_iter();
    let chain = group_chain(groups, group_id);
    let from_groups = chain.iter().filter_map(|g| g.identity_id.as_deref());
    own.chain(from_groups)
        .filter_map(|id| identities.iter().find(|i| i.id == id))
        .map(|i| i.username.trim())
        .find(|u| !u.is_empty())
}

/// Default port given by the groups of a host, nearest first.
pub fn inherited_port(group_id: Option<&str>, groups: &[HostGroup]) -> Option<u16> {
    group_chain(groups, group_id)
        .iter()
        .filter_map(|g| g.default_port)
        .find(|&p| p > 0)
}

/// The username the host logs in with.
pub fn effective_username(
    server: &ServerSummary,
    groups: &[HostGroup],
    identities: &[IdentitySummary],
) -> String {
    let own = server.username.trim();
    if !own.is_empty() {
        return own.to_string();
    }
    inherited_username(
        server.identity_id.as_deref(),
        server.group_id.as_deref(),
        groups,
        identities,
    )
    .unwrap_or(FALLBACK_USER)
    .to_string()
}

/// The port the host is reached on.
pub fn effective_port(server: &ServerSummary, groups: &[HostGroup]) -> u16 {
    if server.port != INHERIT_PORT {
        return server.port;
    }
    inherited_port(server.group_id.as_deref(), groups).unwrap_or(FALLBACK_PORT)
}

/// `user@host:port` as the host will actually be contacted.
pub fn endpoint_label(
    server: &ServerSummary,
    groups: &[HostGroup],
    identities: &[IdentitySummary],
) -> String {
    format!(
        "{}@{}:{}",
        effective_username(server, groups, identities),
        server.host,
        effective_port(server, groups)
    )
}

/// The host's own tags followed by the tags of its groups, without repeats.
pub fn effective_tags(server: &ServerSummary, groups: &[HostGroup]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let chain = group_chain(groups, server.group_id.as_deref());
    let inherited = chain.iter().flat_map(|g| g.tags.iter());
    for tag in server.tags.iter().chain(inherited) {
        if !out.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            out.push(tag.clone());
        }
    }
    out
}

/// True when the host carries the tag itself or through one of its groups.
pub fn has_tag(server: &ServerSummary, groups: &[HostGroup], tag: &str) -> bool {
    effective_tags(server, groups)
        .iter()
        .any(|t| t.eq_ignore_ascii_case(tag))
}

/// Names of what stops working, or changes, when something is deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dependants {
    pub hosts: Vec<String>,
    pub groups: Vec<String>,
    pub identities: Vec<String>,
}

impl Dependants {
    /// "3 hosts (a, b, c) and 1 group (prod)", or `None` when nothing depends on it.
    pub fn describe(&self) -> Option<String> {
        let mut parts = Vec::new();
        for (items, one, many) in [
            (&self.hosts, "host", "hosts"),
            (&self.groups, "group", "groups"),
            (&self.identities, "identity", "identities"),
        ] {
            if !items.is_empty() {
                parts.push(format!(
                    "{} {} ({})",
                    items.len(),
                    if items.len() == 1 { one } else { many },
                    name_list(items)
                ));
            }
        }
        (!parts.is_empty()).then(|| parts.join(" and "))
    }
}

/// Up to four names, then "+N more".
fn name_list(names: &[String]) -> String {
    const SHOWN: usize = 4;
    let mut out = names
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        out.push_str(&format!(", +{} more", names.len() - SHOWN));
    }
    out
}

fn host_name(s: &ServerSummary) -> String {
    if s.name.trim().is_empty() {
        s.host.clone()
    } else {
        s.name.clone()
    }
}

/// Hosts and groups that connect through this host as their jump host.
pub fn jump_dependants(
    server_id: &str,
    servers: &[ServerSummary],
    groups: &[HostGroup],
) -> Dependants {
    Dependants {
        hosts: servers
            .iter()
            .filter(|s| s.id != server_id && s.proxy_jump_id.as_deref() == Some(server_id))
            .map(host_name)
            .collect(),
        groups: groups
            .iter()
            .filter(|g| g.proxy_jump_id.as_deref() == Some(server_id))
            .map(|g| g.name.clone())
            .collect(),
        identities: Vec::new(),
    }
}

/// Hosts and groups that take their credentials from this identity.
pub fn identity_dependants(
    identity_id: &str,
    servers: &[ServerSummary],
    groups: &[HostGroup],
) -> Dependants {
    Dependants {
        hosts: servers
            .iter()
            .filter(|s| s.identity_id.as_deref() == Some(identity_id))
            .map(host_name)
            .collect(),
        groups: groups
            .iter()
            .filter(|g| g.identity_id.as_deref() == Some(identity_id))
            .map(|g| g.name.clone())
            .collect(),
        identities: Vec::new(),
    }
}

/// Hosts and identities that sign in with this vault key.
pub fn key_dependants(
    key_id: &str,
    servers: &[ServerSummary],
    identities: &[IdentitySummary],
) -> Dependants {
    Dependants {
        hosts: servers
            .iter()
            .filter(|s| s.ssh_key_id.as_deref() == Some(key_id))
            .map(host_name)
            .collect(),
        groups: Vec::new(),
        identities: identities
            .iter()
            .filter(|i| i.ssh_key_id.as_deref() == Some(key_id))
            .map(|i| i.name.clone())
            .collect(),
    }
}

/// Hosts directly in this group and its direct sub-groups. Deleting the group
/// keeps them; they lose what the group gave them.
pub fn group_dependants(
    group_id: &str,
    servers: &[ServerSummary],
    groups: &[HostGroup],
) -> Dependants {
    Dependants {
        hosts: servers
            .iter()
            .filter(|s| s.group_id.as_deref() == Some(group_id))
            .map(host_name)
            .collect(),
        groups: groups
            .iter()
            .filter(|g| g.parent_id.as_deref() == Some(group_id))
            .map(|g| g.name.clone())
            .collect(),
        identities: Vec::new(),
    }
}

/// Name of a vault key for messages, falling back to its id.
pub fn key_name<'a>(keys: &'a [SshKeySummary], key_id: &'a str) -> &'a str {
    keys.iter()
        .find(|k| k.id == key_id)
        .map(|k| k.name.as_str())
        .unwrap_or(key_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_core::models::AuthMethod;

    fn group(id: &str, parent: Option<&str>) -> HostGroup {
        HostGroup {
            id: id.into(),
            name: format!("grp-{id}"),
            parent_id: parent.map(Into::into),
            identity_id: None,
            proxy_jump_id: None,
            default_port: None,
            tags: Vec::new(),
        }
    }

    fn identity(id: &str, username: &str) -> IdentitySummary {
        IdentitySummary {
            id: id.into(),
            name: format!("ident-{id}"),
            username: username.into(),
            auth_method: AuthMethod::Password,
            ssh_key_id: None,
            private_key_path: String::new(),
            has_password: true,
            has_passphrase: false,
        }
    }

    fn server(id: &str) -> ServerSummary {
        let json = serde_json::json!({
            "id": id,
            "name": format!("srv-{id}"),
            "host": "10.0.0.1",
            "username": "",
            "port": 22,
            "os": null,
            "zerotier": "",
            "privateKeyPath": "",
            "authMethod": serde_json::to_value(AuthMethod::Password).expect("auth"),
            "sshKeyId": null,
            "proxyJumpId": null,
            "tags": [],
            "hasPassword": false,
        });
        serde_json::from_value(json).expect("server summary")
    }

    #[test]
    fn a_blank_username_comes_from_the_identity_not_root() {
        let idents = [identity("i1", "deploy")];
        let mut s = server("a");
        s.identity_id = Some("i1".into());
        assert_eq!(effective_username(&s, &[], &idents), "deploy");
        // An explicit username always wins.
        s.username = "admin".into();
        assert_eq!(effective_username(&s, &[], &idents), "admin");
        // No identity anywhere: the core's fallback.
        let plain = server("b");
        assert_eq!(effective_username(&plain, &[], &idents), "root");
    }

    #[test]
    fn the_hosts_identity_beats_the_groups_and_near_groups_beat_far_ones() {
        let idents = [
            identity("i1", "own"),
            identity("i2", "near"),
            identity("i3", "far"),
        ];
        let mut near = group("g1", Some("g2"));
        near.identity_id = Some("i2".into());
        let mut far = group("g2", None);
        far.identity_id = Some("i3".into());
        let groups = [near, far];

        let mut s = server("a");
        s.group_id = Some("g1".into());
        assert_eq!(effective_username(&s, &groups, &idents), "near");
        s.identity_id = Some("i1".into());
        assert_eq!(effective_username(&s, &groups, &idents), "own");
        // An identity without a username is skipped, as the core does.
        let blank = [identity("i1", "  "), identity("i2", "near")];
        assert_eq!(effective_username(&s, &groups, &blank), "near");
    }

    #[test]
    fn port_zero_takes_the_group_default_port() {
        let mut g = group("g1", Some("g2"));
        let mut parent = group("g2", None);
        parent.default_port = Some(2222);
        let mut s = server("a");
        s.group_id = Some("g1".into());

        // An explicit port is kept, whatever the group says.
        assert_eq!(effective_port(&s, &[g.clone(), parent.clone()]), 22);
        s.port = INHERIT_PORT;
        assert_eq!(effective_port(&s, &[g.clone(), parent.clone()]), 2222);
        g.default_port = Some(2200);
        assert_eq!(effective_port(&s, &[g, parent]), 2200);
        // Nothing to inherit from: 22.
        assert_eq!(effective_port(&s, &[]), 22);
        assert_eq!(inherited_port(None, &[]), None);
    }

    #[test]
    fn endpoint_label_shows_what_is_really_used() {
        let idents = [identity("i1", "deploy")];
        let mut g = group("g1", None);
        g.default_port = Some(2222);
        g.identity_id = Some("i1".into());
        let mut s = server("a");
        s.group_id = Some("g1".into());
        s.port = INHERIT_PORT;
        assert_eq!(endpoint_label(&s, &[g], &idents), "deploy@10.0.0.1:2222");
    }

    #[test]
    fn group_tags_count_for_the_tag_filter() {
        let mut g = group("g1", Some("g2"));
        g.tags = vec!["prod".into()];
        let mut parent = group("g2", None);
        parent.tags = vec!["aws".into(), "PROD".into()];
        let groups = [g, parent];
        let mut s = server("a");
        s.tags = vec!["web".into()];
        // Not in the group: only its own tags.
        assert!(has_tag(&s, &groups, "web"));
        assert!(!has_tag(&s, &groups, "prod"));
        s.group_id = Some("g1".into());
        assert!(has_tag(&s, &groups, "prod"));
        assert!(has_tag(&s, &groups, "AWS"));
        assert_eq!(effective_tags(&s, &groups), ["web", "prod", "aws"]);
    }

    #[test]
    fn group_chain_survives_cycles_and_missing_parents() {
        let groups = [group("a", Some("b")), group("b", Some("a"))];
        assert_eq!(group_chain(&groups, Some("a")).len(), 2);
        let orphan = [group("a", Some("gone"))];
        assert_eq!(group_chain(&orphan, Some("a")).len(), 1);
        assert!(group_chain(&orphan, Some("nope")).is_empty());
        assert!(group_chain(&orphan, None).is_empty());
    }

    #[test]
    fn deleting_a_jump_host_names_what_goes_through_it() {
        let mut a = server("a");
        a.proxy_jump_id = Some("bastion".into());
        let mut b = server("b");
        b.proxy_jump_id = Some("other".into());
        let bastion = server("bastion");
        let mut g = group("g1", None);
        g.proxy_jump_id = Some("bastion".into());
        let deps = jump_dependants("bastion", &[a, b, bastion], &[g]);
        assert_eq!(deps.hosts, ["srv-a"]);
        assert_eq!(deps.groups, ["grp-g1"]);
        assert_eq!(
            deps.describe().as_deref(),
            Some("1 host (srv-a) and 1 group (grp-g1)")
        );
        assert_eq!(jump_dependants("nobody", &[], &[]), Dependants::default());
        assert_eq!(jump_dependants("nobody", &[], &[]).describe(), None);
    }

    #[test]
    fn dependants_of_identities_keys_and_groups() {
        let mut a = server("a");
        a.identity_id = Some("i1".into());
        a.ssh_key_id = Some("k1".into());
        a.group_id = Some("g1".into());
        let mut ident = identity("i9", "u");
        ident.ssh_key_id = Some("k1".into());
        let mut g = group("g1", None);
        g.identity_id = Some("i1".into());
        let child = group("g2", Some("g1"));
        let servers = [a];
        let groups = [g, child];

        let d = identity_dependants("i1", &servers, &groups);
        assert_eq!((d.hosts.len(), d.groups.len()), (1, 1));
        let d = key_dependants("k1", &servers, &[ident]);
        assert_eq!(d.hosts, ["srv-a"]);
        assert_eq!(d.identities, ["ident-i9"]);
        let d = group_dependants("g1", &servers, &groups);
        assert_eq!(d.hosts, ["srv-a"]);
        assert_eq!(d.groups, ["grp-g2"]);
    }

    #[test]
    fn long_lists_are_shortened() {
        let d = Dependants {
            hosts: (1..=6).map(|i| format!("h{i}")).collect(),
            ..Default::default()
        };
        assert_eq!(
            d.describe().as_deref(),
            Some("6 hosts (h1, h2, h3, h4, +2 more)")
        );
    }
}
