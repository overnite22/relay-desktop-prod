//! Historique des identifiants : mêmes règles pour la base locale et le serveur.

use relay_desktop_core::history::Recycle;
use relay_desktop_core::{backup, CredentialInput, DataSource, Error, LocalSource, SecretField, ServerSource};

fn input(user: &str, password: Option<&str>) -> CredentialInput {
    CredentialInput {
        name: "compte-lab".into(),
        username: user.into(),
        domain: "LAB".into(),
        password: password.map(Into::into),
        ..Default::default()
    }
}

fn scenario(src: &dyn DataSource) {
    let c = src.save_credential(None, &input("ancien", Some("secret-1"))).unwrap();
    let id = c.id.as_str();
    // Compte modifié, même secret ou secret ajouté : rien n'est perdu, pas de version.
    src.save_credential(Some(id), &input("ancien2", None)).unwrap();
    src.save_credential(Some(id), &input("ancien", Some("secret-1"))).unwrap();
    let mut totp = input("ancien", None);
    totp.totp = Some("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".into());
    src.save_credential(Some(id), &totp).unwrap();
    assert!(src.credential_history(id).unwrap().is_empty());

    src.save_credential(Some(id), &input("nouveau", Some("secret-2"))).unwrap();
    let h = src.credential_history(id).unwrap();
    assert_eq!((h.len(), h[0].username.as_str(), h[0].domain.as_str()), (1, "ancien", "LAB"));
    assert_eq!(h[0].changed, ["password"]);
    assert_eq!(h[0].fields(), [SecretField::Password, SecretField::Totp]);
    assert!(!h[0].created_at.is_empty());
    let first = h[0].id.as_str();
    assert_eq!(src.reveal_version(id, first, SecretField::Password).unwrap(), "secret-1");

    let restored = src.restore_credential_version(id, first).unwrap();
    assert_eq!((restored.username.as_str(), restored.name.as_str()), ("ancien", "compte-lab"));
    assert_eq!(src.reveal(id, SecretField::Password).unwrap(), "secret-1");
    let h = src.credential_history(id).unwrap();
    assert_eq!((h.len(), h[0].username.as_str()), (1, "nouveau"));
    assert_eq!(src.reveal_version(id, &h[0].id, SecretField::Password).unwrap(), "secret-2");
    assert!(matches!(src.restore_credential_version(id, first), Err(Error::NotFound)));

    for i in 0..14 {
        src.save_credential(Some(id), &input("nouveau", Some(&format!("secret-r{i}"))))
            .unwrap();
    }
    let h = src.credential_history(id).unwrap();
    assert_eq!(h.len(), 10);
    assert_eq!(src.reveal_version(id, &h[9].id, SecretField::Password).unwrap(), "secret-r3");
    let other = src.save_credential(None, &input("autre", Some("x"))).unwrap();
    assert!(matches!(
        src.reveal_version(&other.id, &h[0].id, SecretField::Password),
        Err(Error::NotFound)
    ));

    src.purge_history(id).unwrap();
    assert!(src.credential_history(id).unwrap().is_empty());
    src.save_credential(Some(id), &input("nouveau", Some("dernier"))).unwrap();
    src.delete_credential(id).unwrap();
    src.delete_credential(&other.id).unwrap();
    assert!(src.credential_history(id).is_err());
}

#[test]
fn local_history_is_encrypted_and_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rdb");
    let src = LocalSource::create(&path, "mot-de-passe").unwrap();
    scenario(&src);
    let c = src.save_credential(None, &input("ancien", Some("secret-visible"))).unwrap();
    src.save_credential(Some(&c.id), &input("ancien", Some("autre"))).unwrap();
    drop(src);
    let raw = std::fs::read(&path).unwrap();
    assert!(!raw.windows(14).any(|w| w == b"secret-visible"), "ancien secret en clair");
    let src = LocalSource::open(&path, "mot-de-passe").unwrap();
    let h = src.credential_history(&c.id).unwrap();
    assert_eq!(
        src.reveal_version(&c.id, &h[0].id, SecretField::Password).unwrap(),
        "secret-visible"
    );
    // Une version déplacée sur un autre identifiant ne se déchiffre pas.
    let other = src.save_credential(None, &input("autre", Some("x"))).unwrap();
    drop(src);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute("UPDATE credential_versions SET credential_id = ?1", [&other.id])
        .unwrap();
    drop(db);
    let src = LocalSource::open(&path, "mot-de-passe").unwrap();
    assert!(matches!(
        src.reveal_version(&other.id, &h[0].id, SecretField::Password),
        Err(Error::Database(_))
    ));
    drop(src);
    // Base d'une version antérieure, sans la table.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("DROP TABLE credential_versions").unwrap();
    drop(db);
    let src = LocalSource::open(&path, "mot-de-passe").unwrap();
    assert!(src.credential_history(&c.id).unwrap().is_empty());
    src.save_credential(Some(&c.id), &input("ancien", Some("encore"))).unwrap();
    assert_eq!(src.credential_history(&c.id).unwrap().len(), 1);
}

/// Contre un serveur Relay de dev : RELAY_TEST_SERVER, RELAY_TEST_TOKEN.
#[test]
#[ignore]
fn server_history() {
    let var = |k| std::env::var(k).unwrap();
    let src = ServerSource::connect(&var("RELAY_TEST_SERVER"), &var("RELAY_TEST_TOKEN"), "relay-desktop-test").unwrap();
    scenario(&src);
}

/// L'historique suit l'identifiant en corbeille, invisible, et ne disparaît
/// qu'à la suppression définitive.
#[test]
fn local_history_survives_the_trash() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.rdb");
    let src = LocalSource::create(&path, "mot-de-passe").unwrap();
    let count = |path: &std::path::Path| -> i64 {
        let db = rusqlite::Connection::open(path).unwrap();
        db.query_row("SELECT count(*) FROM credential_versions", [], |r| r.get(0)).unwrap()
    };
    let make = |name: &str| {
        let c = src.save_credential(None, &input(name, Some("secret-1"))).unwrap();
        src.save_credential(Some(&c.id), &input(name, Some("secret-2"))).unwrap();
        let v = src.credential_history(&c.id).unwrap().remove(0);
        (c.id, v.id)
    };
    let trash = |id: &str| src.trash().unwrap().items.into_iter().find(|t| t.item_id == id).unwrap().id;

    let (kept, version) = make("garde");
    let (gone, _) = make("jete");
    let (emptied, _) = make("vide");
    for id in [&kept, &gone, &emptied] {
        src.delete_credential(id).unwrap();
        assert!(src.credential_history(id).is_err());
    }
    assert!(matches!(
        src.reveal_version(&kept, &version, SecretField::Password),
        Err(Error::NotFound)
    ));
    assert_eq!(count(&path), 3);

    // Sauvegarde : l'historique d'un identifiant en corbeille en fait partie.
    let copy = dir.path().join("copie.rdb");
    let sealed = src.export_backup("sauvegarde 1").unwrap();
    std::fs::write(&copy, &*backup::open(&sealed, "sauvegarde 1").unwrap()).unwrap();
    assert_eq!(count(&copy), 3);

    src.restore_trash(&trash(&kept)).unwrap();
    let h = src.credential_history(&kept).unwrap();
    assert_eq!((h.len(), h[0].id.as_str()), (1, version.as_str()));
    assert_eq!(src.reveal_version(&kept, &version, SecretField::Password).unwrap(), "secret-1");

    src.delete_trash(&trash(&gone)).unwrap();
    assert_eq!(count(&path), 2);
    src.empty_trash().unwrap();
    assert_eq!(count(&path), 1);
    src.delete_credential(&kept).unwrap();
    src.empty_trash().unwrap();
    assert_eq!(count(&path), 0);
}
