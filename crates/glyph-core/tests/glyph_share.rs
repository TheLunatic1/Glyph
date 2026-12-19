//! Sharing servers through a `.glyph` file: every test exports from one vault and imports
//! into a different, empty one, as when the file is opened on another person's computer.

use glyph_core::crypto::encrypt_glyph_export;
use glyph_core::models::{
    describe_export, AuthMethod, HostGroup, IdentityInput, ImportReport, ServerConfigInput,
    ServerSummary, SshKeyAlgorithm,
};
use glyph_core::vault::VaultManager;
use std::path::PathBuf;
use uuid::Uuid;

const FILE_PASS: &str = "share-pass";
const MISSING_KEY_PATH: &str = "/nonexistent-glyph-test/id_ed25519";

/// The sender's vault and the receiver's, in separate folders with separate keys.
struct Pair {
    dir: PathBuf,
    sender: VaultManager,
    receiver: VaultManager,
}

impl Pair {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("glyph_share_{}", Uuid::new_v4()));
        let sender = VaultManager::open_for_test(dir.join("sender"), [1u8; 32]).unwrap();
        let receiver = VaultManager::open_for_test(dir.join("receiver"), [2u8; 32]).unwrap();
        Self {
            dir,
            sender,
            receiver,
        }
    }

    fn key(&mut self) -> String {
        self.sender
            .generate_ssh_key("sender-key", SshKeyAlgorithm::Ed25519, None)
            .unwrap()
            .id
    }

    fn share(&mut self, ids: Option<&[String]>) -> ImportReport {
        let blob = self
            .sender
            .export_servers_encrypted(FILE_PASS, ids)
            .unwrap();
        self.import(&blob)
    }

    fn import(&mut self, blob: &str) -> ImportReport {
        let list = self
            .receiver
            .decode_import_servers(blob, FILE_PASS)
            .unwrap();
        self.receiver.import_servers(list).unwrap()
    }

    /// Every note of the report, as "name: note".
    fn notes(report: &ImportReport) -> Vec<String> {
        report
            .missing
            .iter()
            .flat_map(|m| m.notes.iter().map(move |n| format!("{}: {n}", m.name)))
            .collect()
    }

    /// The method the receiver's list shows for the server.
    fn shown_method(&self, name: &str) -> AuthMethod {
        self.receiver
            .list_servers_effective()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
            .auth_method
    }

    fn received(&self, name: &str) -> ServerSummary {
        self.receiver
            .list_servers()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn server(name: &str) -> ServerConfigInput {
    ServerConfigInput {
        name: name.into(),
        host: "10.0.0.5".into(),
        username: "ops".into(),
        password: Some("pw-1".into()),
        ..Default::default()
    }
}

fn identity(password: &str) -> IdentityInput {
    IdentityInput {
        name: "Team login".into(),
        username: "deploy".into(),
        password: Some(password.into()),
        ..Default::default()
    }
}

#[test]
fn password_server_with_a_leftover_vault_key_connects_with_its_password() {
    let mut p = Pair::new();
    let key = p.key();
    p.sender
        .add_server(ServerConfigInput {
            ssh_key_id: Some(key),
            ..server("web")
        })
        .unwrap();
    let report = p.share(None);
    assert_eq!(report.added, 1);
    assert_eq!(
        Pair::notes(&report),
        [
            "web: This server had an SSH key that is not in the file. It will sign in with its \
          saved password."
        ]
    );
    assert_eq!(p.shown_method("web"), AuthMethod::Password);

    let got = p.received("web");
    assert_eq!(got.ssh_key_id, None, "the key exists only at the sender");
    let cfg = p.receiver.get_connection_config(&got.id).unwrap();
    assert_eq!(cfg.auth_method, AuthMethod::Password);
    assert_eq!(cfg.password.as_deref(), Some("pw-1"));
}

#[test]
fn existing_password_server_with_a_dangling_key_works_without_editing() {
    let mut p = Pair::new();
    // What earlier versions stored after importing such a file.
    let id = p
        .receiver
        .add_server(ServerConfigInput {
            ssh_key_id: Some("key-from-another-vault".into()),
            ..server("old-import")
        })
        .unwrap();
    let cfg = p.receiver.get_connection_config(&id).unwrap();
    assert_eq!(cfg.password.as_deref(), Some("pw-1"));
    assert!(cfg.private_key_pem.is_none());
}

#[test]
fn password_from_an_identity_travels_with_the_server() {
    let mut p = Pair::new();
    let ident = p.sender.add_identity(identity("ident-pw")).unwrap();
    p.sender
        .add_server(ServerConfigInput {
            username: String::new(),
            password: None,
            identity_id: Some(ident),
            ..server("via-identity")
        })
        .unwrap();
    let report = p.share(None);
    assert_eq!(
        report.missing,
        [],
        "nothing is missing: the login is in the file"
    );

    let got = p.received("via-identity");
    assert_eq!(got.identity_id, None);
    let cfg = p.receiver.get_connection_config(&got.id).unwrap();
    assert_eq!(cfg.username, "deploy");
    assert_eq!(cfg.password.as_deref(), Some("ident-pw"));
}

#[test]
fn login_and_port_from_a_group_travel_with_the_server() {
    let mut p = Pair::new();
    let ident = p.sender.add_identity(identity("group-pw")).unwrap();
    let group = p
        .sender
        .add_group(HostGroup {
            id: String::new(),
            name: "Prod".into(),
            parent_id: None,
            identity_id: Some(ident),
            proxy_jump_id: None,
            default_port: Some(2222),
            tags: Vec::new(),
        })
        .unwrap();
    p.sender
        .add_server(ServerConfigInput {
            username: String::new(),
            password: None,
            port: 0,
            group_id: Some(group),
            ..server("via-group")
        })
        .unwrap();
    p.share(None);

    let got = p.received("via-group");
    assert_eq!((&got.group_id, &got.identity_id), (&None, &None));
    let cfg = p.receiver.get_connection_config(&got.id).unwrap();
    assert_eq!(cfg.username, "deploy");
    assert_eq!(cfg.port, 2222);
    assert_eq!(cfg.password.as_deref(), Some("group-pw"));
}

#[test]
fn key_server_whose_key_is_missing_keeps_a_clear_error() {
    let mut p = Pair::new();
    let key = p.key();
    p.sender
        .add_server(ServerConfigInput {
            auth_method: AuthMethod::VaultKey,
            ssh_key_id: Some(key),
            password: None,
            ..server("key-only")
        })
        .unwrap();
    let report = p.share(None);
    assert_eq!(
        Pair::notes(&report),
        ["key-only: This server used an SSH key that is not in the file. Add the key or enter a \
          password."]
    );
    assert_eq!(p.shown_method("key-only"), AuthMethod::VaultKey);

    let got = p.received("key-only");
    assert_eq!(got.ssh_key_id, None);
    assert_eq!(got.auth_method, AuthMethod::VaultKey);
    let err = p
        .receiver
        .get_connection_config(&got.id)
        .unwrap_err()
        .to_string();
    assert!(err.contains("key-only") && err.contains("SSH key"), "{err}");
}

#[test]
fn jump_host_in_the_file_is_linked_to_the_imported_server() {
    let mut p = Pair::new();
    let bastion = p.sender.add_server(server("bastion")).unwrap();
    p.sender
        .add_server(ServerConfigInput {
            proxy_jump_id: Some(bastion),
            ..server("inner")
        })
        .unwrap();
    assert_eq!(p.share(None).missing, []);

    let inner = p.received("inner");
    assert_eq!(inner.proxy_jump_id, Some(p.received("bastion").id));
    let cfg = p.receiver.get_connection_config(&inner.id).unwrap();
    assert!(cfg.proxy_jump.is_some());
}

#[test]
fn jump_host_not_in_the_file_is_unlinked() {
    let mut p = Pair::new();
    let bastion = p.sender.add_server(server("bastion")).unwrap();
    let inner = p
        .sender
        .add_server(ServerConfigInput {
            proxy_jump_id: Some(bastion),
            ..server("inner")
        })
        .unwrap();
    let report = p.share(Some(&[inner]));
    assert!(
        Pair::notes(&report)[0].contains("jump host that was not imported"),
        "{report:?}"
    );

    let inner = p.received("inner");
    assert_eq!(inner.proxy_jump_id, None);
    assert!(p.receiver.get_connection_config(&inner.id).is_ok());
}

#[test]
fn old_file_without_auth_method_keeps_its_key_path() {
    let mut p = Pair::new();
    let blob = encrypt_glyph_export(
        &format!(
            r#"[{{"id":"1","name":"v2","host":"h","username":"u","password":"pw","privateKeyPath":"{MISSING_KEY_PATH}"}}]"#
        ),
        FILE_PASS,
    )
    .unwrap();
    let report = p.import(&blob);
    let notes = Pair::notes(&report);
    assert!(
        notes.len() == 1 && notes[0].contains(MISSING_KEY_PATH),
        "{notes:?}"
    );
    assert_eq!(p.shown_method("v2"), AuthMethod::Password);
    let cfg = p
        .receiver
        .get_connection_config(&p.received("v2").id)
        .unwrap();
    assert_eq!(cfg.auth_method, AuthMethod::Password);
    assert_eq!(cfg.password.as_deref(), Some("pw"));
    assert_eq!(cfg.private_key_path.as_deref(), Some(MISSING_KEY_PATH));
}

#[test]
fn old_file_with_only_a_key_path_is_shown_as_a_key_server() {
    let mut p = Pair::new();
    let key_file = p.dir.join("id_test");
    std::fs::write(&key_file, "placeholder").unwrap();
    let entry = serde_json::json!([{
        "id": "1", "name": "mobile", "host": "h", "username": "u",
        "privateKey": key_file.display().to_string(),
    }]);
    let blob = encrypt_glyph_export(&entry.to_string(), FILE_PASS).unwrap();
    let report = p.import(&blob);
    assert_eq!(report.missing, [], "the key file is on this computer");
    assert_eq!(p.shown_method("mobile"), AuthMethod::KeyFile);
}

#[test]
fn links_that_exist_in_the_receiving_vault_are_kept() {
    let mut p = Pair::new();
    let key = p.key();
    let ident = p.sender.add_identity(identity("pw")).unwrap();
    p.sender
        .add_server(ServerConfigInput {
            auth_method: AuthMethod::VaultKey,
            ssh_key_id: Some(key.clone()),
            identity_id: Some(ident.clone()),
            ..server("restored")
        })
        .unwrap();
    let blob = p.sender.export_servers_encrypted(FILE_PASS, None).unwrap();
    let list = p.sender.decode_import_servers(&blob, FILE_PASS).unwrap();
    let report = p.sender.import_servers(list).unwrap();
    assert_eq!(report.missing, []);
    let servers = p.sender.list_servers();
    assert_eq!(servers.len(), 2);
    assert!(servers
        .iter()
        .all(|s| s.ssh_key_id == Some(key.clone()) && s.identity_id == Some(ident.clone())));
}

#[test]
fn export_says_what_the_file_holds_and_never_holds_a_private_key() {
    let mut p = Pair::new();
    let key = p.key();
    let pem = p.sender.get_decrypted_ssh_key(&key).unwrap();
    let bastion = p.sender.add_server(server("bastion")).unwrap();
    p.sender
        .add_server(ServerConfigInput {
            auth_method: AuthMethod::VaultKey,
            ssh_key_id: Some(key),
            password: None,
            proxy_jump_id: Some(bastion),
            ..server("vault-key")
        })
        .unwrap();
    // Some profiles hold the key itself in the path field.
    p.sender
        .add_server(ServerConfigInput {
            private_key_path: pem.clone(),
            password: None,
            ..server("pasted-key")
        })
        .unwrap();

    let items = p.sender.export_contents().unwrap();
    let all = describe_export(&items.iter().collect::<Vec<_>>());
    assert_eq!(all.len(), 2, "{all:?}");
    assert!(all[0].contains("passwords of 1 server"), "{all:?}");
    assert!(all[1].contains("vault-key, pasted-key"), "{all:?}");
    let without_bastion = describe_export(
        &items
            .iter()
            .filter(|i| i.name == "vault-key")
            .collect::<Vec<_>>(),
    );
    assert!(
        without_bastion[1].contains("jump host bastion"),
        "{without_bastion:?}"
    );

    let blob = p.sender.export_servers_encrypted(FILE_PASS, None).unwrap();
    let plain = glyph_core::crypto::decrypt_glyph_export(&blob, FILE_PASS).unwrap();
    assert!(!plain.contains("PRIVATE KEY"));
    let notes = Pair::notes(&p.import(&blob));
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes.iter().all(|n| n.contains("Add the key")), "{notes:?}");
}
