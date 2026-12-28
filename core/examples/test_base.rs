//! Creates a local database for manual tests:
//! `RDP_PASSWORD_FILE=… cargo run --example test_base -- out.rdb <master password> <rdp host> <rdp user>`
//! Entries: RDP with a saved password, RDP without credentials, two SSH, and web
//! pages of a test server on 127.0.0.1 (HTTPS 18443, HTTP 18445).
use relay_desktop_core::{CredentialInput, DataSource, Entry, Folder, Kind, LocalSource};
use std::path::Path;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let [_, out, master, host, user] = a.as_slice() else {
        panic!("usage: test_base out.rdb master host user")
    };
    let _ = std::fs::remove_file(out);
    let src = LocalSource::create(Path::new(out), master).expect("base");
    let pw = std::fs::read_to_string(std::env::var("RDP_PASSWORD_FILE").expect("RDP_PASSWORD_FILE")).expect("mot de passe");
    let cred = |name: &str, user: &str, pw: &str| {
        let input = CredentialInput {
            name: name.into(),
            username: user.into(),
            password: Some(pw.into()),
            ..Default::default()
        };
        src.save_credential(None, &input).expect("identifiant").id
    };
    let (rdp, ssh) = (cred("RDP test", user, pw.trim()), cred("SSH test", "demo", "test"));
    let folder = src
        .save_folder(&Folder {
            name: "Tests".into(),
            ..Default::default()
        })
        .expect("dossier")
        .id;
    let add = |name: &str, kind: Kind, host: &str, port: u16, cred: Option<&String>| {
        let mut e = Entry::new(kind);
        (e.name, e.host, e.port, e.credential_id) = (name.into(), host.into(), port, cred.cloned());
        e.folder_id = name.starts_with("srv-").then(|| folder.clone());
        if kind == Kind::Rdp {
            e.settings.insert("ignoreCert".into(), true.into());
        }
        src.save_entry(&e).expect("entrée");
    };
    add("rdp-enregistre", Kind::Rdp, host, 3389, Some(&rdp));
    add("rdp-sans-identifiant", Kind::Rdp, host, 3389, None);
    add("ssh-un", Kind::Ssh, "127.0.0.1", 2222, Some(&ssh));
    add("ssh-deux", Kind::Ssh, "127.0.0.1", 2222, Some(&ssh));
    for i in 1..=12 {
        add(&format!("srv-lab-{i:02}"), Kind::Ssh, &format!("203.0.113.{i}"), 22, None);
    }
    let web = |name: &str, user: &str, domain: &str| {
        let input = CredentialInput {
            name: name.into(),
            username: user.into(),
            domain: domain.into(),
            password: Some("mdp-Test\"é\\1".into()),
            ..Default::default()
        };
        src.save_credential(None, &input).expect("identifiant").id
    };
    let (demo, pam, lab) = (
        web("Web demo", "demo", ""),
        web("Web pam", "root@pam", ""),
        web("Web lab", "bob", "LAB"),
    );
    let pages = [
        ("web-simple", "https://127.0.0.1:18443/login", &demo, serde_json::json!({})),
        (
            "web-auto",
            "https://127.0.0.1:18443/login",
            &demo,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-deux",
            "https://127.0.0.1:18443/two",
            &demo,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-spa",
            "https://127.0.0.1:18443/spa",
            &demo,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-basic",
            "https://127.0.0.1:18443/basic",
            &demo,
            serde_json::json!({"webPrivate": true}),
        ),
        ("web-ntlm", "http://127.0.0.1:18445/ntlm", &lab, serde_json::json!({})),
        (
            "web-ext",
            "https://127.0.0.1:18443/ext",
            &pam,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-cadres",
            "https://127.0.0.1:18443/frames",
            &demo,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-cadre-ok",
            "https://127.0.0.1:18443/sameframe",
            &demo,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-change",
            "https://127.0.0.1:18443/change",
            &demo,
            serde_json::json!({"webAutoFill": true}),
        ),
        (
            "web-selecteur",
            "https://127.0.0.1:18443/login",
            &demo,
            serde_json::json!({"webUserSelector": "input[name=q]"}),
        ),
        (
            "web-navigateur",
            "https://127.0.0.1:18443/login",
            &demo,
            serde_json::json!({"webOpen": "browser"}),
        ),
    ];
    for (name, url, cred, settings) in pages {
        let mut e = Entry::new(Kind::Web);
        (e.name, e.url, e.credential_id) = (name.into(), url.into(), Some(cred.clone()));
        e.settings = settings.as_object().cloned().unwrap_or_default();
        src.save_entry(&e).expect("entrée");
    }
}
