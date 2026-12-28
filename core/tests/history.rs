//! Corbeille et historique des versions : coffre local, puis serveur réel
//! (tests ignorés par défaut, voir `server_*`).

use relay_desktop_core::history::{blocks, content, TrashItem, Version, VersionField};
use relay_desktop_core::moves::Item;
use relay_desktop_core::*;
use serde_json::json;
use std::path::Path;

const PW: &str = "mot de passe maître";

fn settings(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().cloned().unwrap()
}

fn folder(src: &dyn DataSource, name: &str, parent: Option<&Folder>) -> Folder {
    let f = Folder {
        name: name.into(),
        parent_id: parent.map(|p| p.id.clone()),
        ..Default::default()
    };
    src.save_folder(&f).unwrap()
}

fn entry(src: &dyn DataSource, name: &str, host: &str, parent: Option<&Folder>, cred: Option<&Credential>) -> Entry {
    let mut e = Entry::new(Kind::Ssh);
    e.name = name.into();
    e.host = host.into();
    e.folder_id = parent.map(|p| p.id.clone());
    e.credential_id = cred.map(|c| c.id.clone());
    src.save_entry(&e).unwrap()
}

fn credential(src: &dyn DataSource, name: &str) -> Credential {
    let input = CredentialInput {
        name: name.into(),
        username: "root".into(),
        password: Some("Mdp-Synth-1".into()),
        ..Default::default()
    };
    src.save_credential(None, &input).unwrap()
}

fn trashed(src: &dyn DataSource, id: &str) -> TrashItem {
    src.trash()
        .unwrap()
        .items
        .into_iter()
        .find(|t| t.item_id == id)
        .expect("en corbeille")
}

fn restore(src: &dyn DataSource, id: &str) -> history::Restored {
    src.restore_trash(&trashed(src, id).id).unwrap()
}

fn get(src: &dyn DataSource, id: &str) -> Option<Entry> {
    src.tree().unwrap().entries.into_iter().find(|e| e.id == id)
}

fn field<'a>(v: &'a Version, label: &str) -> &'a VersionField {
    v.fields
        .iter()
        .find(|f| f.label == label)
        .unwrap_or_else(|| panic!("{label} : {v:?}"))
}

/// Même scénario sur le coffre local et sur un serveur.
fn trash_scenario(src: &dyn DataSource) {
    assert!(src.has_trash());
    src.empty_trash().unwrap();
    let cred = credential(src, "root poubelle");
    let site = folder(src, "Site poubelle", None);
    let room = folder(src, "Baie poubelle", Some(&site));
    src.set_folder_credentials(&site.id, &[("ssh".to_string(), Some(cred.id.clone()))].into())
        .unwrap();
    let kept = entry(src, "srv-reste", "203.0.113.7", None, None);
    let e1 = entry(src, "srv-poubelle-1", "203.0.113.7", Some(&site), None);
    let e2 = entry(src, "srv-poubelle-2", "203.0.113.8", Some(&room), None);
    let att = src.add_attachment(&e2.id, "procedure.txt", b"contenu").unwrap();
    let ws = src
        .save_workspace(&Workspace {
            name: "matin".into(),
            entry_ids: vec![e1.id.clone(), kept.id.clone()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(content(&src.tree().unwrap(), &site.id), (2, 1));
    assert!(src.duplicates().unwrap().iter().any(|g| g.entries.iter().any(|e| e.id == e1.id)));

    src.delete_folder(&site.id).unwrap();
    src.delete_credential(&cred.id).unwrap();
    // Nulle part ailleurs : arbre (donc recherche, disponibilité, commandes et
    // sessions du poste), doublons, espaces, exports, pièces jointes, coffre.
    let tree = src.tree().unwrap();
    assert!(!format!("{tree:?}").contains("poubelle"));
    assert!(!src.duplicates().unwrap().iter().any(|g| g.entries.iter().any(|e| e.id == e1.id)));
    let find_ws = |id: &str| src.workspaces().unwrap().into_iter().find(|w| w.id == id).unwrap();
    assert_eq!(find_ws(&ws.id).entry_ids, std::slice::from_ref(&kept.id));
    for format in ["csv", "json"] {
        let out = String::from_utf8(src.export_inventory(format, false).unwrap()).unwrap();
        assert!(out.contains("srv-reste") && !out.contains("poubelle"), "{format}");
    }
    assert!(matches!(src.attachments(&e2.id), Err(Error::NotFound)));
    assert!(matches!(src.attachment_data(&e2.id, &att.id), Err(Error::NotFound)));
    assert!(src.add_attachment(&e2.id, "x.txt", b"x").is_err());
    assert!(src.credentials().unwrap().iter().all(|c| c.id != cred.id));
    assert!(matches!(src.reveal(&cred.id, SecretField::Password), Err(Error::NotFound)));
    assert!(src.save_entry(&e1).is_err());
    assert!(matches!(src.delete_entry(&e1.id), Err(Error::NotFound)));
    assert!(matches!(src.versions(&Item::Entry(e1.id.clone())), Err(Error::NotFound)));

    let t = src.trash().unwrap();
    assert_eq!((t.items.len(), t.retention_days), (2, history::DEFAULT_TRASH_DAYS));
    let item = trashed(src, &site.id);
    assert_eq!(
        (item.kind.as_str(), item.detail.as_str(), item.attachments),
        ("folder", "2 entrée(s), 1 sous-dossier(s)", 1)
    );
    assert!(item.origin.is_empty() && item.origin_exists && item.expires_at.is_some());
    assert!(!format!("{t:?}").contains("Synth"));

    // Dossier restauré d'un bloc, puis identifiant : le lien est rétabli.
    assert!(!restore(src, &site.id).at_root);
    let tree = src.tree().unwrap();
    let back = tree.entries.iter().find(|e| e.id == e2.id).unwrap();
    assert_eq!(back.folder_id.as_deref(), Some(room.id.as_str()));
    assert_eq!(effective_credential(&tree, back), None);
    assert_eq!(src.attachment_data(&e2.id, &att.id).unwrap(), b"contenu");
    assert_eq!(find_ws(&ws.id).entry_ids, ws.entry_ids);
    restore(src, &cred.id);
    let tree = src.tree().unwrap();
    assert_eq!(effective_credential(&tree, &e2), Some(cred.id.clone()));
    assert_eq!(src.reveal(&cred.id, SecretField::Password).unwrap(), "Mdp-Synth-1");

    // Entrée seule dont le dossier a disparu : à la racine.
    src.delete_entry(&e2.id).unwrap();
    assert_eq!(trashed(src, &e2.id).origin, "Site poubelle / Baie poubelle");
    src.delete_folder(&room.id).unwrap();
    assert!(!trashed(src, &e2.id).origin_exists);
    assert!(restore(src, &e2.id).at_root);
    assert_eq!(get(src, &e2.id).unwrap().folder_id, None);

    // Suppression définitive.
    let id = trashed(src, &room.id).id;
    src.delete_trash(&id).unwrap();
    assert!(matches!(src.restore_trash(&id), Err(Error::NotFound)));
    for id in [&kept.id, &e2.id] {
        src.delete_entry(id).unwrap();
    }
    src.delete_folder(&site.id).unwrap();
    src.delete_credential(&cred.id).unwrap();
    src.delete_workspace(&ws.id).unwrap();
    src.set_trash_days(0).unwrap();
    assert!(src.trash().unwrap().items.iter().all(|t| t.expires_at.is_none()));
    assert!(src.set_trash_days(99_999).is_err());
    src.set_trash_days(history::DEFAULT_TRASH_DAYS).unwrap();
    src.empty_trash().unwrap();
    assert!(src.trash().unwrap().items.is_empty());
}

fn versions_scenario(src: &dyn DataSource) {
    let cred = credential(src, "root lab");
    let a = folder(src, "A", None);
    let b = folder(src, "B", Some(&a));
    let mut e = entry(src, "srv-lab-01", "203.0.113.1", Some(&a), Some(&cred));
    let item = Item::Entry(e.id.clone());
    e.settings = settings(json!({"tags": ["prod", "web"], "customFields": [{"name": "code", "value": "Code-Synth", "hidden": true}]}));
    e = src.save_entry(&e).unwrap();
    let base = src.versions(&item).unwrap().len();
    src.save_entry(&e).unwrap();
    assert_eq!(src.versions(&item).unwrap().len(), base, "version sans changement");

    let first = e.clone();
    e.host = "203.0.113.2".into();
    e.folder_id = Some(b.id.clone());
    e.credential_id = None;
    e.settings = settings(json!({"tags": ["prod"], "customFields": [{"name": "code", "value": "Code-Synth-2", "hidden": true}]}));
    e = src.save_entry(&e).unwrap();
    let v = src.versions(&item).unwrap();
    assert_eq!(v.len(), base + 1);
    assert_eq!(v[0].changed, ["Dossier", "Hôte", "Identifiant", "Champ « code »", "Étiquettes"]);
    assert!(!v[0].at.is_empty() && !format!("{v:?}").contains("Synth"));
    for (label, old, current, changed) in [
        ("Hôte", "203.0.113.1", "203.0.113.2", true),
        ("Dossier", "A", "A / B", true),
        ("Identifiant", "root lab", "", true),
        ("Étiquettes", "prod, web", "prod", true),
        ("Nom", "srv-lab-01", "srv-lab-01", false),
    ] {
        let f = field(&v[0], label);
        assert_eq!((f.old.as_str(), f.current.as_str(), f.changed), (old, current, changed), "{label}");
    }
    assert!(!field(&v[0], "Champ « code »").changed);
    src.restore_version(&item, v[0].id).unwrap();
    let back = get(src, &e.id).unwrap();
    assert_eq!(
        (&back.host, &back.folder_id, &back.credential_id),
        (&first.host, &first.folder_id, &first.credential_id)
    );
    // Le secret actuel est gardé, l'ancien n'est pas dans l'historique.
    assert_eq!(organize::custom_fields(&back.settings)[0].value, "Code-Synth-2");
    assert_eq!(src.versions(&item).unwrap().len(), base + 2);
    assert!(matches!(src.restore_version(&item, i64::MAX), Err(Error::NotFound)));

    let mut last = back;
    for i in 0..25 {
        last.name = format!("srv-lab-{i:02}");
        last = src.save_entry(&last).unwrap();
    }
    let v = src.versions(&item).unwrap();
    assert_eq!((v.len(), field(&v[0], "Nom").old.as_str()), (history::MAX_VERSIONS, "srv-lab-23"));

    // Dossier : nom, emplacement et identifiants par défaut.
    let item = Item::Folder(b.id.clone());
    src.set_folder_credentials(&b.id, &[("ssh".to_string(), Some(cred.id.clone()))].into())
        .unwrap();
    let mut moved = src.tree().unwrap().folders.into_iter().find(|f| f.id == b.id).unwrap();
    moved.name = "B2".into();
    moved.parent_id = None;
    src.save_folder(&moved).unwrap();
    let v = src.versions(&item).unwrap();
    assert_eq!(v[0].changed, ["Nom", "Dossier parent"]);
    assert_eq!(v[1].changed, ["Identifiant SSH par défaut"]);
    src.restore_version(&item, v[0].id).unwrap();
    let back = src.tree().unwrap().folders.into_iter().find(|f| f.id == b.id).unwrap();
    assert_eq!((back.name.as_str(), &back.parent_id), ("B", &Some(a.id.clone())));
    assert_eq!(back.credentials.get("ssh"), Some(&Some(cred.id.clone())));

    src.delete_entry(&last.id).unwrap();
    src.delete_folder(&a.id).unwrap();
    src.delete_credential(&cred.id).unwrap();
    src.empty_trash().unwrap();
}

fn local(path: &Path) -> LocalSource {
    LocalSource::create(path, PW).unwrap()
}

#[test]
fn local_trash_and_versions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.rdb");
    let src = local(&path);
    trash_scenario(&src);
    versions_scenario(&src);
    drop(src);
    // Rien ne reste après la suppression définitive.
    let raw = rusqlite::Connection::open(&path).unwrap();
    for table in [
        "trash_items",
        "trash_entries",
        "trash_folders",
        "trash_attachments",
        "trash_credentials",
        "item_versions",
    ] {
        let n: i64 = raw.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

#[test]
fn local_credential_links_follow_trashed_items() {
    let dir = tempfile::tempdir().unwrap();
    let src = local(&dir.path().join("t.rdb"));
    let cred = credential(&src, "root lab");
    let e = entry(&src, "srv-lab-01", "203.0.113.1", None, Some(&cred));
    // Utilisé par une entrée vivante : refusé, comme avant ; en corbeille : accepté.
    assert!(src.delete_credential(&cred.id).is_err());
    src.delete_entry(&e.id).unwrap();
    src.delete_credential(&cred.id).unwrap();
    restore(&src, &e.id);
    assert_eq!(get(&src, &e.id).unwrap().credential_id, None);
    restore(&src, &cred.id);
    assert_eq!(get(&src, &e.id).unwrap().credential_id, Some(cred.id));
}

#[test]
fn local_purge_hidden_fields_and_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.rdb");
    let src = local(&path);
    let old = entry(&src, "srv-lab-01", "203.0.113.1", None, None);
    let recent = entry(&src, "srv-lab-02", "203.0.113.2", None, None);
    let mut e = entry(&src, "srv-lab-03", "203.0.113.3", None, None);
    e.url = "https://bob:Url-Synth@web.example.com/".into();
    e.settings =
        settings(json!({"customFields": [{"name": "baie", "value": "Baie-Synth", "hidden": false}], "gatewayPassword": "Gw-Synth"}));
    let mut e = src.save_entry(&e).unwrap();
    e.name = "srv-lab-03b".into();
    let mut e = src.save_entry(&e).unwrap();
    let raw = || {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.query_row("SELECT group_concat(data) FROM item_versions", [], |r| r.get::<_, String>(0))
            .unwrap()
    };
    assert!(raw().contains("Baie-Synth") && !raw().contains("Url-Synth") && !raw().contains("Gw-Synth"));
    // Champ déclaré masqué après coup : effacé des versions existantes.
    e.settings =
        settings(json!({"customFields": [{"name": "baie", "value": "Baie-Synth", "hidden": true}], "gatewayPassword": "Gw-Synth"}));
    let e = src.save_entry(&e).unwrap();
    assert!(!raw().contains("Synth"));
    let item = Item::Entry(e.id.clone());
    src.restore_version(&item, src.versions(&item).unwrap()[0].id).unwrap();
    let back = get(&src, &e.id).unwrap();
    assert_eq!((&back.url, &back.settings["gatewayPassword"]), (&e.url, &json!("Gw-Synth")));
    assert_eq!(organize::custom_fields(&back.settings)[0].value, "Baie-Synth");

    // Sauvegarde : corbeille et historique inclus.
    src.delete_entry(&old.id).unwrap();
    src.delete_entry(&recent.id).unwrap();
    let copy = dir.path().join("copie.rdb");
    let sealed = src.export_backup("sauvegarde 1").unwrap();
    std::fs::write(&copy, &*backup::open(&sealed, "sauvegarde 1").unwrap()).unwrap();
    let copied = LocalSource::open(&copy, PW).unwrap();
    assert_eq!(copied.trash().unwrap().items.len(), 2);
    assert!(!copied.versions(&item).unwrap().is_empty());

    // Purge à l'ouverture, sauf si la durée vaut 0.
    drop(src);
    let age = |days: i64| {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute(
            "UPDATE trash_items SET deleted_at = deleted_at - ?1 WHERE item_id = ?2",
            rusqlite::params![days * 86_400_000, old.id],
        )
        .unwrap();
    };
    let src = LocalSource::open(&path, PW).unwrap();
    src.set_trash_days(0).unwrap();
    drop(src);
    age(31);
    let src = LocalSource::open(&path, PW).unwrap();
    assert_eq!(src.trash().unwrap().items.len(), 2);
    src.set_trash_days(30).unwrap();
    let left = src.trash().unwrap().items;
    assert_eq!(left.iter().map(|t| &t.item_id).collect::<Vec<_>>(), [&recent.id]);
}

/// Base d'une version sans corbeille ni historique (0.1.x).
#[test]
fn local_migration_from_previous_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.rdb");
    let src = local(&path);
    let e = entry(&src, "srv-lab-01", "203.0.113.1", None, None);
    drop(src);
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(
        "DROP TABLE trash_credential_links; DROP TABLE trash_credentials; DROP TABLE trash_attachments; DROP TABLE trash_entries;
         DROP TABLE trash_folders; DROP TABLE trash_items; DROP TABLE item_versions;",
    )
    .unwrap();
    drop(raw);
    drop(LocalSource::open(&path, PW).unwrap());
    let src = LocalSource::open(&path, PW).unwrap();
    assert_eq!(get(&src, &e.id).unwrap(), e);
    src.delete_entry(&e.id).unwrap();
    restore(&src, &e.id);
    assert_eq!(get(&src, &e.id).unwrap(), e);
}

#[test]
fn selection_is_deleted_by_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let src = local(&dir.path().join("t.rdb"));
    let a = folder(&src, "A", None);
    let b = folder(&src, "B", Some(&a));
    let x = entry(&src, "x", "203.0.113.1", Some(&b), None);
    let y = entry(&src, "y", "203.0.113.2", None, None);
    let items = [
        Item::Entry(x.id),
        Item::Folder(b.id),
        Item::Folder(a.id.clone()),
        Item::Entry(y.id.clone()),
    ];
    assert_eq!(blocks(&src.tree().unwrap(), &items), [Item::Folder(a.id), Item::Entry(y.id)]);
}

fn server() -> ServerSource {
    let var = |k| std::env::var(k).unwrap();
    ServerSource::connect(&var("RELAY_TEST_SERVER"), &var("RELAY_TEST_TOKEN"), "test").unwrap()
}

/// Serveur réel : RELAY_TEST_SERVER=http://127.0.0.1:port RELAY_TEST_TOKEN=rlt_…
#[test]
#[ignore]
fn server_trash_and_versions() {
    let src = server();
    trash_scenario(&src);
    versions_scenario(&src);
}

/// Serveur antérieur, sans corbeille : fonctions annoncées absentes, suppression comme avant.
#[test]
#[ignore]
fn server_without_trash() {
    let src = server();
    assert!(!src.has_trash());
    assert!(src.trash().is_err());
    let e = entry(&src, "srv-lab-01", "203.0.113.1", None, None);
    src.delete_entry(&e.id).unwrap();
    assert!(get(&src, &e.id).is_none());
}
