//! Corbeille et historique des versions des entrées et des dossiers, sur une
//! source serveur (`/api/trash`, `/api/entries/{id}/history`…) ou dans le
//! coffre local, avec les mêmes règles que le serveur Relay
//! (`internal/store/trash.go` et `history.go`).
//!
//! Un élément supprimé quitte les tables vivantes pour des tables `trash_*` :
//! il n'apparaît donc nulle part ailleurs (arbre, recherche, exports, héritage…)
//! sans filtre à ajouter, et se restaure avec les mêmes identifiants internes.
//! L'historique ne contient aucun secret : les valeurs masquées sont remplacées
//! par un marqueur et complétées par leur valeur actuelle à la restauration.

use crate::local::{db, new_id, LocalSource};
use crate::model::*;
use crate::moves::{carried, is_within, Item};
use crate::organize::{custom_fields, CustomField};
use crate::server::{seg, ServerSource};
use crate::source::{DataSource, Error, Result};
use crate::tunnel::Tunnel;
use rusqlite::{named_params, params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const DEFAULT_TRASH_DAYS: u32 = 30;
pub const MAX_TRASH_DAYS: u32 = 3650;
/// Versions conservées par élément.
pub const MAX_VERSIONS: usize = 20;
const DAY_MS: i64 = 86_400_000;
const MASKED: &str = "•••••• (masqué)";

/// Contenu de la corbeille.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Trash {
    /// Durée de conservation en jours (0 = jamais purgé).
    pub retention_days: u32,
    #[serde(deserialize_with = "nullable")]
    pub items: Vec<TrashItem>,
}

/// Élément de la corbeille ; un dossier compte pour un, avec tout son contenu.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TrashItem {
    pub id: String,
    /// `entry`, `folder` ou `credential`.
    pub kind: String,
    pub item_id: String,
    pub name: String,
    pub detail: String,
    /// Chemin d'origine (« A / B »), vide pour la racine.
    pub origin: String,
    /// Faux : le dossier d'origine a disparu, restauration à la racine.
    pub origin_exists: bool,
    pub deleted_at: String,
    pub deleted_by: String,
    pub expires_at: Option<String>,
    pub attachments: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Restored {
    pub kind: String,
    pub item_id: String,
    pub name: String,
    pub at_root: bool,
    /// Entrées dont la synchronisation n'a pas pu être reprise (serveur).
    pub detached: i64,
}

/// Version antérieure, comparée champ par champ à la version actuelle.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Version {
    pub id: i64,
    /// Date et auteur de la modification qui a remplacé cette version.
    pub at: String,
    pub user: String,
    /// Champs changés par cette modification.
    #[serde(deserialize_with = "nullable")]
    pub changed: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    pub fields: Vec<VersionField>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VersionField {
    pub label: String,
    pub old: String,
    pub current: String,
    pub changed: bool,
}

/// Corbeille et historique d'une source. Un serveur antérieur n'en a pas
/// ([`Recycle::has_trash`]) : la suppression y reste définitive, comme avant.
pub trait Recycle {
    fn has_trash(&self) -> bool;
    fn trash(&self) -> Result<Trash>;
    fn restore_trash(&self, id: &str) -> Result<Restored>;
    /// Suppression définitive d'un élément de la corbeille.
    fn delete_trash(&self, id: &str) -> Result<()>;
    fn empty_trash(&self) -> Result<()>;
    fn set_trash_days(&self, days: u32) -> Result<()>;
    /// Versions antérieures d'une entrée ou d'un dossier, la plus récente d'abord.
    fn versions(&self, item: &Item) -> Result<Vec<Version>>;
    /// Restaure une version ; l'état actuel devient lui-même une version.
    fn restore_version(&self, item: &Item, version: i64) -> Result<()>;
}

/// Éléments à supprimer pour une sélection : ceux contenus dans un dossier
/// sélectionné partent avec lui, d'un bloc.
pub fn blocks(tree: &Tree, items: &[Item]) -> Vec<Item> {
    items.iter().filter(|i| !carried(tree, items, i)).cloned().collect()
}

/// Nombre d'entrées et de sous-dossiers contenus dans un dossier.
pub fn content(tree: &Tree, folder: &str) -> (usize, usize) {
    let inside = |id: &Option<String>| id.as_deref().is_some_and(|id| is_within(tree, id, folder));
    (
        tree.entries.iter().filter(|e| inside(&e.folder_id)).count(),
        tree.folders.iter().filter(|f| inside(&f.parent_id)).count(),
    )
}

// ---------- Source serveur ----------

fn history_path(item: &Item) -> String {
    match item {
        Item::Entry(id) => format!("/api/entries/{}/history", seg(id)),
        Item::Folder(id) => format!("/api/folders/{}/history", seg(id)),
    }
}

impl Recycle for ServerSource {
    fn has_trash(&self) -> bool {
        self.has_feature("trash") && self.has_feature("history")
    }

    fn trash(&self) -> Result<Trash> {
        self.call("GET", "/api/trash", None::<&()>)
    }

    fn restore_trash(&self, id: &str) -> Result<Restored> {
        self.call("POST", &format!("/api/trash/{}/restore", seg(id)), None::<&()>)
    }

    fn delete_trash(&self, id: &str) -> Result<()> {
        self.send("DELETE", &format!("/api/trash/{}", seg(id)), None::<&()>).map(|_| ())
    }

    fn empty_trash(&self) -> Result<()> {
        self.send("DELETE", "/api/trash", None::<&()>).map(|_| ())
    }

    fn set_trash_days(&self, days: u32) -> Result<()> {
        let body = serde_json::json!({ "retentionDays": days });
        self.send("PUT", "/api/trash/settings", Some(&body)).map(|_| ())
    }

    fn versions(&self, item: &Item) -> Result<Vec<Version>> {
        self.call::<Option<Vec<Version>>>("GET", &history_path(item), None::<&()>)
            .map(Option::unwrap_or_default)
    }

    fn restore_version(&self, item: &Item, version: i64) -> Result<()> {
        self.send("POST", &format!("{}/{version}/restore", history_path(item)), None::<&()>)
            .map(|_| ())
    }
}

// ---------- Coffre local : schéma ----------

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS trash_items (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, item_id TEXT NOT NULL, name TEXT NOT NULL, parent_id TEXT,
  origin TEXT NOT NULL, deleted_at INTEGER NOT NULL, deleted_by TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trash_folders (
  id TEXT PRIMARY KEY, trash_id TEXT NOT NULL REFERENCES trash_items(id) ON DELETE CASCADE, parent_id TEXT,
  name TEXT NOT NULL, credentials TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, settings TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trash_entries (
  id TEXT PRIMARY KEY, trash_id TEXT NOT NULL REFERENCES trash_items(id) ON DELETE CASCADE, folder_id TEXT,
  name TEXT NOT NULL, kind TEXT NOT NULL, host TEXT NOT NULL, port INTEGER NOT NULL, url TEXT NOT NULL, username TEXT NOT NULL,
  credential_id TEXT, settings TEXT NOT NULL, notes TEXT NOT NULL, favorite INTEGER NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trash_attachments (
  id TEXT PRIMARY KEY, entry_id TEXT NOT NULL REFERENCES trash_entries(id) ON DELETE CASCADE, name TEXT NOT NULL,
  size INTEGER NOT NULL, data BLOB NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trash_credentials (
  id TEXT PRIMARY KEY, trash_id TEXT NOT NULL REFERENCES trash_items(id) ON DELETE CASCADE, name TEXT NOT NULL,
  username TEXT NOT NULL, domain TEXT NOT NULL, notes TEXT NOT NULL, flags INTEGER NOT NULL, secrets BLOB NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS trash_credential_links (
  credential_id TEXT NOT NULL REFERENCES trash_credentials(id) ON DELETE CASCADE, target_id TEXT NOT NULL,
  protocol TEXT NOT NULL, PRIMARY KEY (credential_id, target_id, protocol));
CREATE TABLE IF NOT EXISTS item_versions (
  id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, item_id TEXT NOT NULL, at INTEGER NOT NULL,
  user TEXT NOT NULL, changed TEXT NOT NULL, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS item_versions_item ON item_versions(kind, item_id, id);
";

const ENTRY_COLS: &str =
    "id, folder_id, name, kind, host, port, url, username, credential_id, settings, notes, favorite, created_at, updated_at";
const FOLDER_COLS: &str = "id, parent_id, name, credentials, created_at, updated_at, settings";
const CRED_COLS: &str = "id, name, username, domain, notes, flags, secrets, created_at, updated_at";
const ATT_COLS: &str = "id, entry_id, name, size, data, created_at";

type Creds = BTreeMap<String, Option<String>>;

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn stamp(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .ok()
        .and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok())
        .unwrap_or_default()
}

/// Auteur des modifications locales : utilisateur de la session Windows.
fn local_user() -> String {
    ["USERNAME", "USER"]
        .into_iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default()
}

fn exists(conn: &Connection, table: &str, id: &str) -> Result<bool> {
    conn.query_row(&format!("SELECT 1 FROM {table} WHERE id = ?1"), [id], |_| Ok(()))
        .optional()
        .map(|o| o.is_some())
        .map_err(db)
}

/// Lignes (id, texte) d'une requête à un paramètre au plus.
fn pairs(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<(String, String)>> {
    conn.prepare(sql)
        .map_err(db)?
        .query_map(args, |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
}

// ---------- Coffre local : mise en corbeille ----------

fn origin(conn: &Connection, mut id: Option<String>) -> Result<String> {
    let mut parts = Vec::new();
    while let Some(cur) = id.filter(|_| parts.len() < 256) {
        let Some((name, parent)) = conn
            .query_row("SELECT name, parent_id FROM folders WHERE id = ?1", [&cur], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()
            .map_err(db)?
        else {
            break;
        };
        parts.insert(0, name);
        id = parent;
    }
    Ok(parts.join(" / "))
}

fn new_item(conn: &Connection, kind: &str, id: &str, name: &str, parent: Option<String>) -> Result<String> {
    let trash = new_id();
    conn.execute(
        "INSERT INTO trash_items(id, kind, item_id, name, parent_id, origin, deleted_at, deleted_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![trash, kind, id, name, parent, origin(conn, parent.clone())?, now_ms(), local_user()],
    )
    .map_err(db)?;
    Ok(trash)
}

/// Exécute `sql` (plusieurs instructions) avec les paramètres `:trash` et `:id`.
fn run(conn: &Connection, trash: &str, id: &str, sql: &[String]) -> Result<()> {
    for q in sql {
        let mut st = conn.prepare(q).map_err(db)?;
        for (name, value) in [(":trash", trash), (":id", id)] {
            if let Some(i) = st.parameter_index(name).map_err(db)? {
                st.raw_bind_parameter(i, value).map_err(db)?;
            }
        }
        st.raw_execute().map_err(db)?;
    }
    Ok(())
}

pub(crate) fn trash_entry(conn: &Connection, id: &str) -> Result<()> {
    let tx = conn.unchecked_transaction().map_err(db)?;
    let (name, folder) = tx
        .query_row("SELECT name, folder_id FROM entries WHERE id = ?1", [id], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?))
        })
        .optional()
        .map_err(db)?
        .ok_or(Error::NotFound)?;
    let trash = new_item(&tx, "entry", id, &name, folder)?;
    run(
        &tx,
        &trash,
        id,
        &[
            format!("INSERT INTO trash_entries(trash_id, {ENTRY_COLS}) SELECT :trash, {ENTRY_COLS} FROM entries WHERE id = :id"),
            format!("INSERT INTO trash_attachments({ATT_COLS}) SELECT {ATT_COLS} FROM attachments WHERE entry_id = :id"),
            "DELETE FROM entries WHERE id = :id".into(),
        ],
    )?;
    tx.commit().map_err(db)
}

/// Dossier et tout son contenu, d'un bloc.
pub(crate) fn trash_folder(conn: &Connection, id: &str) -> Result<()> {
    let tx = conn.unchecked_transaction().map_err(db)?;
    let (name, parent) = tx
        .query_row("SELECT name, parent_id FROM folders WHERE id = ?1", [id], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?))
        })
        .optional()
        .map_err(db)?
        .ok_or(Error::NotFound)?;
    let trash = new_item(&tx, "folder", id, &name, parent)?;
    let inside = "SELECT id FROM trash_folders WHERE trash_id = :trash";
    run(
        &tx,
        &trash,
        id,
        &[
            format!(
                "WITH RECURSIVE sub(id) AS (SELECT :id UNION SELECT f.id FROM folders f JOIN sub ON f.parent_id = sub.id)
                 INSERT INTO trash_folders(trash_id, {FOLDER_COLS}) SELECT :trash, {FOLDER_COLS} FROM folders WHERE id IN (SELECT id FROM sub)"
            ),
            format!(
                "INSERT INTO trash_entries(trash_id, {ENTRY_COLS}) SELECT :trash, {ENTRY_COLS} FROM entries WHERE folder_id IN ({inside})"
            ),
            format!(
                "INSERT INTO trash_attachments({ATT_COLS}) SELECT {ATT_COLS} FROM attachments
                 WHERE entry_id IN (SELECT id FROM trash_entries WHERE trash_id = :trash)"
            ),
            format!("DELETE FROM entries WHERE folder_id IN ({inside})"),
            format!("DELETE FROM folders WHERE id IN ({inside})"),
        ],
    )?;
    tx.commit().map_err(db)
}

fn folder_creds(conn: &Connection, table: &str) -> Result<Vec<(String, Creds)>> {
    Ok(pairs(conn, &format!("SELECT id, credentials FROM {table}"), [])?
        .into_iter()
        .map(|(id, json)| (id, serde_json::from_str(&json).unwrap_or_default()))
        .collect())
}

fn set_folder_creds(conn: &Connection, table: &str, id: &str, creds: &Creds) -> Result<()> {
    let json = serde_json::to_string(creds).unwrap_or_else(|_| "{}".into());
    conn.execute(&format!("UPDATE {table} SET credentials = ?2 WHERE id = ?1"), [id, &json])
        .map(|_| ())
        .map_err(db)
}

fn link(conn: &Connection, credential: &str, target: &str, protocol: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO trash_credential_links(credential_id, target_id, protocol) VALUES (?1, ?2, ?3)",
        [credential, target, protocol],
    )
    .map(|_| ())
    .map_err(db)
}

/// Identifiant (inutilisé par les entrées) : les dossiers dont il est le compte
/// par défaut en sont détachés, et rattachés à la restauration.
pub(crate) fn trash_credential(conn: &Connection, id: &str) -> Result<()> {
    let tx = conn.unchecked_transaction().map_err(db)?;
    let name: String = tx
        .query_row("SELECT name FROM credentials WHERE id = ?1", [id], |r| r.get(0))
        .optional()
        .map_err(db)?
        .ok_or(Error::NotFound)?;
    let trash = new_item(&tx, "credential", id, &name, None)?;
    let copy = format!("INSERT INTO trash_credentials(trash_id, {CRED_COLS}) SELECT :trash, {CRED_COLS} FROM credentials WHERE id = :id");
    run(&tx, &trash, id, &[copy])?;
    for (folder, mut creds) in folder_creds(&tx, "folders")? {
        let used: Vec<String> = creds
            .iter()
            .filter(|(_, c)| c.as_deref() == Some(id))
            .map(|(p, _)| p.clone())
            .collect();
        for p in &used {
            creds.remove(p);
            link(&tx, id, &folder, p)?;
        }
        if !used.is_empty() {
            set_folder_creds(&tx, "folders", &folder, &creds)?;
        }
    }
    run(&tx, &trash, id, &["DELETE FROM credentials WHERE id = :id".into()])?;
    tx.commit().map_err(db)
}

// ---------- Coffre local : restauration et purge ----------

fn trash_days(conn: &Connection) -> Result<u32> {
    let v: Option<Vec<u8>> = conn
        .query_row("SELECT value FROM meta WHERE key = 'trash_days'", [], |r| r.get(0))
        .optional()
        .map_err(db)?;
    Ok(v.and_then(|v| String::from_utf8(v).ok()?.parse().ok())
        .unwrap_or(DEFAULT_TRASH_DAYS))
}

/// Supprime l'historique des éléments ni vivants, ni en corbeille.
fn drop_orphans(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "DELETE FROM item_versions WHERE kind = 'entry' AND item_id NOT IN (SELECT id FROM entries UNION SELECT id FROM trash_entries);
         DELETE FROM item_versions WHERE kind = 'folder' AND item_id NOT IN (SELECT id FROM folders UNION SELECT id FROM trash_folders);",
    )
    .map_err(db)
}

/// Supprime définitivement les éléments expirés (à l'ouverture du coffre et de
/// la corbeille).
pub(crate) fn purge(conn: &Connection) -> Result<()> {
    let days = trash_days(conn)?;
    if days > 0
        && conn
            .execute(
                "DELETE FROM trash_items WHERE deleted_at < ?1",
                [now_ms() - i64::from(days) * DAY_MS],
            )
            .map_err(db)?
            > 0
    {
        drop_orphans(conn)?;
    }
    Ok(())
}

fn restore(conn: &Connection, trash: &str) -> Result<Restored> {
    let tx = conn.unchecked_transaction().map_err(db)?;
    let (mut out, mut parent) = tx
        .query_row(
            "SELECT kind, item_id, name, parent_id FROM trash_items WHERE id = ?1",
            [trash],
            |r| {
                Ok((
                    Restored {
                        kind: r.get(0)?,
                        item_id: r.get(1)?,
                        name: r.get(2)?,
                        ..Default::default()
                    },
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
        .ok_or(Error::NotFound)?;
    if let Some(p) = &parent {
        if !exists(&tx, "folders", p)? {
            (parent, out.at_root) = (None, true);
        }
    }
    if out.kind == "credential" {
        restore_credential(&tx, trash, &out.item_id)?;
    } else {
        if out.kind == "folder" {
            tx.execute(
                "UPDATE trash_folders SET parent_id = ?2 WHERE id = ?1",
                params![out.item_id, parent],
            )
            .map_err(db)?;
        } else {
            tx.execute(
                "UPDATE trash_entries SET folder_id = ?2 WHERE id = ?1",
                params![out.item_id, parent],
            )
            .map_err(db)?;
        }
        // Identifiant supprimé entre-temps : détaché, et rattaché s'il est
        // restauré à son tour.
        let used = pairs(
            &tx,
            "SELECT id, credential_id FROM trash_entries WHERE trash_id = ?1 AND credential_id IS NOT NULL AND credential_id NOT IN (SELECT id FROM credentials)",
            [trash],
        )?;
        for (entry, cred) in used {
            if exists(&tx, "trash_credentials", &cred)? {
                link(&tx, &cred, &entry, "")?;
            }
            tx.execute("UPDATE trash_entries SET credential_id = NULL WHERE id = ?1", [&entry])
                .map_err(db)?;
        }
        let inside: HashSet<String> = pairs(&tx, "SELECT id, name FROM trash_folders WHERE trash_id = ?1", [trash])?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        for (folder, creds) in folder_creds(&tx, "trash_folders")?
            .into_iter()
            .filter(|(id, _)| inside.contains(id))
        {
            let mut kept = creds.clone();
            for (protocol, cred) in creds {
                let Some(cred) = cred.filter(|c| !c.is_empty()) else { continue };
                if !exists(&tx, "credentials", &cred)? {
                    if exists(&tx, "trash_credentials", &cred)? {
                        link(&tx, &cred, &folder, &protocol)?;
                    }
                    kept.remove(&protocol);
                }
            }
            set_folder_creds(&tx, "trash_folders", &folder, &kept)?;
        }
        run(
            &tx,
            trash,
            "",
            &[
                format!("INSERT INTO folders({FOLDER_COLS}) SELECT {FOLDER_COLS} FROM trash_folders WHERE trash_id = :trash"),
                format!("INSERT INTO entries({ENTRY_COLS}) SELECT {ENTRY_COLS} FROM trash_entries WHERE trash_id = :trash"),
                format!(
                    "INSERT INTO attachments({ATT_COLS}) SELECT {ATT_COLS} FROM trash_attachments
                     WHERE entry_id IN (SELECT id FROM trash_entries WHERE trash_id = :trash)"
                ),
            ],
        )?;
    }
    tx.execute("DELETE FROM trash_items WHERE id = ?1", [trash]).map_err(db)?;
    tx.commit().map_err(db)?;
    Ok(out)
}

fn restore_credential(tx: &Connection, trash: &str, id: &str) -> Result<()> {
    let copy = format!("INSERT INTO credentials({CRED_COLS}) SELECT {CRED_COLS} FROM trash_credentials WHERE trash_id = :trash");
    run(tx, trash, id, &[copy])?;
    let links = pairs(
        tx,
        "SELECT target_id, protocol FROM trash_credential_links WHERE credential_id = ?1",
        [id],
    )?;
    for (target, protocol) in links {
        for (entries, folders) in [("entries", "folders"), ("trash_entries", "trash_folders")] {
            if protocol.is_empty() {
                tx.execute(
                    &format!("UPDATE {entries} SET credential_id = ?1 WHERE id = ?2 AND credential_id IS NULL"),
                    [id, &target],
                )
                .map_err(db)?;
                continue;
            }
            for (folder, mut creds) in folder_creds(tx, folders)?.into_iter().filter(|(f, _)| *f == target) {
                if creds.get(&protocol).cloned().flatten().is_none() {
                    creds.insert(protocol.clone(), Some(id.to_owned()));
                    set_folder_creds(tx, folders, &folder, &creds)?;
                }
            }
        }
    }
    Ok(())
}

fn list(conn: &Connection) -> Result<Trash> {
    let days = trash_days(conn)?;
    let mut st = conn
        .prepare(
            "SELECT t.id, t.kind, t.item_id, t.name, t.origin, t.parent_id IS NULL OR EXISTS (SELECT 1 FROM folders f WHERE f.id = t.parent_id),
                t.deleted_at, t.deleted_by,
                (SELECT count(*) FROM trash_entries e WHERE e.trash_id = t.id),
                (SELECT count(*) FROM trash_folders f WHERE f.trash_id = t.id),
                (SELECT count(*) FROM trash_attachments a JOIN trash_entries e ON e.id = a.entry_id WHERE e.trash_id = t.id),
                e.kind, e.host, e.port, e.url, c.domain, c.username
             FROM trash_items t
             LEFT JOIN trash_entries e ON t.kind = 'entry' AND e.id = t.item_id
             LEFT JOIN trash_credentials c ON t.kind = 'credential' AND c.id = t.item_id
             ORDER BY t.deleted_at DESC, t.name COLLATE NOCASE",
        )
        .map_err(db)?;
    let items = st
        .query_map([], |r| {
            let (kind, at): (String, i64) = (r.get(1)?, r.get(6)?);
            let detail = match kind.as_str() {
                "folder" => format!("{} entrée(s), {} sous-dossier(s)", r.get::<_, i64>(8)?, r.get::<_, i64>(9)? - 1),
                "credential" => match (r.get::<_, String>(15)?, r.get::<_, String>(16)?) {
                    (domain, user) if domain.is_empty() => user,
                    (domain, user) => format!("{domain}\\{user}"),
                },
                _ => match (r.get::<_, String>(11)?, r.get::<_, String>(12)?) {
                    (k, _) if k == "web" => format!("WEB · {}", redact_url(&r.get::<_, String>(14)?)),
                    (k, host) => format!("{} · {host}:{}", k.to_uppercase(), r.get::<_, i64>(13)?),
                },
            };
            Ok(TrashItem {
                id: r.get(0)?,
                kind,
                item_id: r.get(2)?,
                name: r.get(3)?,
                detail,
                origin: r.get(4)?,
                origin_exists: r.get(5)?,
                deleted_at: stamp(at),
                deleted_by: r.get(7)?,
                expires_at: (days > 0).then(|| stamp(at + i64::from(days) * DAY_MS)),
                attachments: r.get(10)?,
            })
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    Ok(Trash {
        retention_days: days,
        items,
    })
}

// ---------- Versions : secrets ----------

/// Réglage susceptible de contenir un secret (même règle que le serveur).
fn secret_key(key: &str) -> bool {
    // Sélecteur CSS du champ, pas un mot de passe.
    if key == "webPasswordSelector" {
        return false;
    }
    let k = key.to_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "motdepasse",
        "secret",
        "token",
        "privatekey",
        "private_key",
        "apikey",
        "api_key",
    ]
    .iter()
    .any(|s| k.contains(s))
}

/// Retire le mot de passe d'une URL (`https://utilisateur:secret@hôte`).
fn redact_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) if u.password().is_some() => match u.set_password(None) {
            Ok(()) => u.to_string(),
            Err(()) => raw.to_owned(),
        },
        _ => raw.to_owned(),
    }
}

fn masked() -> Value {
    serde_json::json!({ "$masked": true })
}

fn hidden_names(settings: &Map<String, Value>) -> HashSet<String> {
    custom_fields(settings).into_iter().filter(|f| f.hidden).map(|f| f.name).collect()
}

fn redact_settings(settings: &mut Map<String, Value>, hidden: &HashSet<String>) {
    for (k, v) in settings.iter_mut() {
        if secret_key(k) && !v.is_null() && v != "" {
            *v = masked();
        }
    }
    if let Some(Value::Array(fields)) = settings.get_mut("customFields") {
        for f in fields.iter_mut().filter_map(Value::as_object_mut) {
            let name = f.get("name").and_then(Value::as_str).unwrap_or_default();
            if hidden.contains(name) || f.get("hidden") == Some(&Value::Bool(true)) {
                f.insert("value".into(), "".into());
                f.insert("hidden".into(), true.into());
                f.insert("masked".into(), true.into());
            }
        }
    }
}

/// Complète une version avec les valeurs masquées actuelles : un secret ne
/// revient jamais de l'historique.
fn unredact_settings(old: &mut Map<String, Value>, current: &Map<String, Value>) {
    let keys: Vec<String> = old.iter().filter(|(_, v)| **v == masked()).map(|(k, _)| k.clone()).collect();
    for k in keys {
        match current.get(&k) {
            Some(v) => old.insert(k, v.clone()),
            None => old.remove(&k),
        };
    }
    let values: HashMap<String, String> = custom_fields(current).into_iter().map(|f| (f.name, f.value)).collect();
    if let Some(Value::Array(fields)) = old.get_mut("customFields") {
        for f in fields.iter_mut().filter_map(Value::as_object_mut) {
            if f.remove("masked").is_some() {
                let name = f.get("name").and_then(Value::as_str).unwrap_or_default();
                let value = values.get(name).cloned().unwrap_or_default();
                f.insert("value".into(), value.into());
            }
        }
    }
}

// ---------- Versions : champs comparés ----------

/// Libellés des réglages connus (mêmes textes que le serveur).
fn setting_label(key: &str) -> String {
    match key {
        "icon" => "Icône",
        "color" => "Couleur",
        "tags" => "Étiquettes",
        "promptCredentials" => "Identifiants demandés à l'ouverture",
        "credentialMode" => "Mode d'identifiant",
        "security" => "Sécurité RDP",
        "ignoreCert" => "Ignorer le certificat",
        "keyboardLayout" => "Clavier",
        "console" => "Session d'administration",
        "disableAudio" => "Son désactivé",
        "wallpaper" => "Fond d'écran",
        "disableCopy" => "Copie désactivée",
        "disablePaste" => "Collage désactivé",
        "drive" => "Lecteur partagé",
        "resolution" => "Résolution",
        "width" => "Largeur",
        "height" => "Hauteur",
        "audioMode" => "Son",
        "redirectPrinters" => "Imprimantes",
        "gatewayUsage" => "Passerelle RD",
        "gatewayHost" => "Hôte de la passerelle",
        "gatewaySameCreds" => "Passerelle : mêmes identifiants",
        "fontName" => "Police",
        "fontSize" => "Taille de police",
        "colorScheme" => "Couleurs du terminal",
        "scrollback" => "Lignes d'historique",
        "sftp" => "Fichiers (SFTP)",
        "sftpRoot" => "Dossier SFTP",
        "sendLocale" => "Envoi de la langue",
        "charset" => "Jeu de caractères",
        "colorDepth" => "Profondeur de couleur",
        "readOnly" => "Lecture seule",
        "cursor" => "Curseur",
        "sourceId" => "Source Proxmox",
        "node" => "Nœud Proxmox",
        "vmid" => "VMID",
        "type" => "Type d'invité",
        "tunnels" => "Tunnels SSH",
        "mac" => "Adresse MAC",
        "wolBroadcast" => "Diffusion du réveil",
        "relayRoute" => "Passage par le serveur Relay",
        "wakeBeforeOpen" => "Réveil avant l'ouverture",
        "webOpen" => "Ouverture de la page",
        "webAutoFill" => "Remplissage automatique",
        "webUserSelector" => "Sélecteur du champ utilisateur",
        "webPasswordSelector" => "Sélecteur du champ mot de passe",
        "webPrivate" => "Session privée",
        "certSha256" => "Empreinte du certificat",
        _ => return format!("Réglage « {key} »"),
    }
    .into()
}

fn tunnel_text(t: &Tunnel) -> String {
    let route = t.route(0);
    if t.name.is_empty() {
        route
    } else {
        format!("{} : {route}", t.name)
    }
}

fn yes_no(b: bool) -> &'static str {
    if b {
        "Oui"
    } else {
        "Non"
    }
}

fn setting_text(key: &str, v: &Value) -> String {
    if let ("tunnels", Ok(list)) = (key, serde_json::from_value::<Vec<Tunnel>>(v.clone())) {
        return list.iter().map(tunnel_text).collect::<Vec<_>>().join("\n");
    }
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => yes_no(*b).into(),
        Value::Array(a) if a.iter().all(Value::is_string) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "),
        v => v.to_string(),
    }
}

struct FieldValue {
    label: String,
    /// Valeur comparée.
    raw: String,
    /// Valeur affichée.
    text: String,
    /// Valeur secrète : jamais affichée, ni comparable à une version.
    mask: bool,
}

/// Noms des dossiers (chemin) et des identifiants, corbeille comprise.
#[derive(Default)]
struct Names {
    folders: HashMap<String, String>,
    credentials: HashMap<String, String>,
}

impl Names {
    fn load(conn: &Connection) -> Result<Self> {
        let mut n = Names::default();
        for (id, _) in pairs(conn, "SELECT id, name FROM folders", [])? {
            let path = origin(conn, Some(id.clone()))?;
            n.folders.insert(id, path);
        }
        n.folders
            .extend(pairs(conn, "SELECT id, name || ' (en corbeille)' FROM trash_folders", [])?);
        n.credentials = pairs(
            conn,
            "SELECT id, name FROM credentials UNION ALL SELECT id, name || ' (en corbeille)' FROM trash_credentials",
            [],
        )?
        .into_iter()
        .collect();
        Ok(n)
    }

    fn folder(&self, id: Option<&str>) -> String {
        match id {
            None => "(racine)".into(),
            Some(id) => self.folders.get(id).cloned().unwrap_or_else(|| "(dossier supprimé)".into()),
        }
    }

    fn credential(&self, id: Option<&str>) -> String {
        match id {
            None => String::new(),
            Some(id) => self.credentials.get(id).cloned().unwrap_or_else(|| "(identifiant supprimé)".into()),
        }
    }
}

/// État versionné d'un élément.
#[derive(Clone)]
enum State {
    Entry(Box<Entry>),
    Folder(Folder),
}

impl State {
    fn of(tree: Tree, item: &Item) -> Result<State> {
        match item {
            Item::Entry(id) => tree.entries.into_iter().find(|e| &e.id == id).map(|e| State::Entry(Box::new(e))),
            Item::Folder(id) => tree.folders.into_iter().find(|f| &f.id == id).map(State::Folder),
        }
        .ok_or(Error::NotFound)
    }

    fn parse(item: &Item, data: &str) -> Result<State> {
        match item {
            Item::Entry(_) => serde_json::from_str(data).map(|e| State::Entry(Box::new(e))),
            Item::Folder(_) => serde_json::from_str(data).map(State::Folder),
        }
        .map_err(|e| Error::Database(format!("version illisible : {e}")))
    }

    fn settings(&self) -> &Map<String, Value> {
        match self {
            State::Entry(e) => &e.settings,
            State::Folder(f) => &f.settings,
        }
    }

    fn redact(mut self, hidden: &HashSet<String>) -> State {
        match &mut self {
            State::Entry(e) => {
                e.url = redact_url(&e.url);
                redact_settings(&mut e.settings, hidden);
            }
            State::Folder(f) => redact_settings(&mut f.settings, hidden),
        }
        self
    }

    fn json(&self) -> String {
        match self {
            State::Entry(e) => serde_json::to_string(e),
            State::Folder(f) => serde_json::to_string(f),
        }
        .unwrap_or_default()
    }

    fn fields(&self, n: &Names) -> Vec<FieldValue> {
        fn reference(label: &str, id: Option<&str>, text: String) -> FieldValue {
            FieldValue {
                label: label.into(),
                raw: id.unwrap_or_default().into(),
                text,
                mask: false,
            }
        }
        fn plain(label: &str, value: String) -> FieldValue {
            FieldValue {
                label: label.into(),
                raw: value.clone(),
                text: value,
                mask: false,
            }
        }
        let some = |id: &Option<String>| id.clone().filter(|s| !s.is_empty());
        let mut out = Vec::new();
        match self {
            State::Folder(f) => {
                out.push(plain("Nom", f.name.clone()));
                out.push(reference(
                    "Dossier parent",
                    f.parent_id.as_deref(),
                    n.folder(f.parent_id.as_deref()),
                ));
                for k in Kind::EDITABLE {
                    let id = f.credentials.get(k.as_str()).and_then(some);
                    let label = format!("Identifiant {} par défaut", k.as_str().to_uppercase());
                    out.push(reference(&label, id.as_deref(), n.credential(id.as_deref())));
                }
            }
            State::Entry(e) => {
                let cred = some(&e.credential_id);
                out.push(plain("Nom", e.name.clone()));
                out.push(reference("Dossier", e.folder_id.as_deref(), n.folder(e.folder_id.as_deref())));
                out.push(plain("Type", e.kind.as_str().to_uppercase()));
                out.push(plain("Hôte", e.host.clone()));
                out.push(plain("Port", if e.port > 0 { e.port.to_string() } else { String::new() }));
                out.push(FieldValue {
                    text: redact_url(&e.url),
                    ..plain("URL", e.url.clone())
                });
                out.push(plain("Utilisateur", e.username.clone()));
                out.push(reference("Identifiant", cred.as_deref(), n.credential(cred.as_deref())));
                out.push(plain("Favori", yes_no(e.favorite).into()));
                out.push(plain("Notes", e.notes.clone()));
            }
        }
        for CustomField { name, value, hidden } in custom_fields(self.settings()) {
            out.push(FieldValue {
                label: format!("Champ « {name} »"),
                raw: format!("{hidden}{value}"),
                text: if hidden { MASKED.into() } else { value },
                mask: hidden,
            });
        }
        // Clés triées : même ordre que le serveur, quelle que soit l'insertion.
        let sorted: BTreeMap<&String, &Value> = self.settings().iter().filter(|(k, _)| *k != "customFields").collect();
        for (k, v) in sorted {
            let mask = secret_key(k);
            out.push(FieldValue {
                label: setting_label(k),
                raw: v.to_string(),
                text: if mask { MASKED.into() } else { setting_text(k, v) },
                mask,
            });
        }
        out
    }
}

/// Compare deux états. `stored` : `old` sort de l'historique, ses valeurs
/// masquées ne sont pas comparables.
fn compare(old: &State, current: &State, n: &Names, stored: bool) -> Vec<VersionField> {
    let (left, mut right) = (old.fields(n), current.fields(n));
    if stored {
        // Un mot de passe retiré de l'URL n'est pas un changement.
        for f in right.iter_mut().filter(|f| f.label == "URL") {
            f.raw = f.text.clone();
        }
    }
    let mut out: Vec<VersionField> = Vec::new();
    for l in &left {
        if out.iter().any(|f| f.label == l.label) {
            continue;
        }
        let r = right.iter().find(|r| r.label == l.label);
        out.push(match r {
            Some(r) if stored && (l.mask || r.mask) => VersionField {
                label: l.label.clone(),
                old: MASKED.into(),
                current: MASKED.into(),
                changed: false,
            },
            _ => VersionField {
                label: l.label.clone(),
                old: l.text.clone(),
                current: r.map(|r| r.text.clone()).unwrap_or_default(),
                changed: r.is_none_or(|r| r.raw != l.raw),
            },
        });
    }
    for r in right {
        if !out.iter().any(|f| f.label == r.label) {
            out.push(VersionField {
                label: r.label,
                old: String::new(),
                current: r.text,
                changed: true,
            });
        }
    }
    out
}

// ---------- Versions : coffre local ----------

fn key(item: &Item) -> (&'static str, &str) {
    match item {
        Item::Entry(id) => ("entry", id),
        Item::Folder(id) => ("folder", id),
    }
}

/// État d'un élément avant sa modification, à passer à [`record`].
pub(crate) struct Before(State);

pub(crate) fn before(tree: Tree, item: &Item) -> Result<Before> {
    State::of(tree, item).map(Before)
}

/// Garde l'état précédent d'un élément s'il a changé.
pub(crate) fn record(conn: &Connection, item: &Item, before: Before, after: Tree) -> Result<()> {
    let (old, current) = (before.0, State::of(after, item)?);
    let changed: Vec<String> = compare(&old, &current, &Names::default(), false)
        .into_iter()
        .filter(|f| f.changed)
        .map(|f| f.label)
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let (kind, id) = key(item);
    let hidden = hidden_names(current.settings());
    let newly_hidden = !hidden.is_subset(&hidden_names(old.settings()));
    let changed = serde_json::to_string(&changed).unwrap_or_default();
    conn.execute(
        "INSERT INTO item_versions(kind, item_id, at, user, changed, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![kind, id, now_ms(), local_user(), changed, old.redact(&hidden).json()],
    )
    .map_err(db)?;
    conn.execute(
        "DELETE FROM item_versions WHERE kind = :kind AND item_id = :id
         AND id NOT IN (SELECT id FROM item_versions WHERE kind = :kind AND item_id = :id ORDER BY id DESC LIMIT :max)",
        named_params! { ":kind": kind, ":id": id, ":max": MAX_VERSIONS as i64 },
    )
    .map_err(db)?;
    // Champ déclaré masqué après coup : retiré aussi des versions existantes.
    if newly_hidden {
        for (version, state) in stored(conn, item)? {
            conn.execute(
                "UPDATE item_versions SET data = ?2 WHERE id = ?1",
                params![version.id, state.redact(&hidden).json()],
            )
            .map_err(db)?;
        }
    }
    Ok(())
}

fn stored(conn: &Connection, item: &Item) -> Result<Vec<(Version, State)>> {
    let (kind, id) = key(item);
    let rows = conn
        .prepare("SELECT id, at, user, changed, data FROM item_versions WHERE kind = ?1 AND item_id = ?2 ORDER BY id DESC")
        .map_err(db)?
        .query_map([kind, id], |r| {
            Ok((
                Version {
                    id: r.get(0)?,
                    at: stamp(r.get(1)?),
                    user: r.get(2)?,
                    changed: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    fields: Vec::new(),
                },
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    rows.into_iter().map(|(v, data)| Ok((v, State::parse(item, &data)?))).collect()
}

impl Recycle for LocalSource {
    fn has_trash(&self) -> bool {
        true
    }

    fn trash(&self) -> Result<Trash> {
        let conn = self.conn.lock().unwrap();
        purge(&conn)?;
        list(&conn)
    }

    fn restore_trash(&self, id: &str) -> Result<Restored> {
        restore(&self.conn.lock().unwrap(), id)
    }

    fn delete_trash(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        match conn.execute("DELETE FROM trash_items WHERE id = ?1", [id]).map_err(db)? {
            0 => Err(Error::NotFound),
            _ => drop_orphans(&conn),
        }
    }

    fn empty_trash(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM trash_items", []).map_err(db)?;
        drop_orphans(&conn)
    }

    fn set_trash_days(&self, days: u32) -> Result<()> {
        if days > MAX_TRASH_DAYS {
            return Err(Error::Invalid("durée de conservation invalide (0 à 3650 jours, 0 = jamais)".into()));
        }
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('trash_days', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
            [days.to_string().into_bytes()],
        )
        .map_err(db)?;
        purge(&conn)
    }

    fn versions(&self, item: &Item) -> Result<Vec<Version>> {
        let current = State::of(self.tree()?, item)?;
        let conn = self.conn.lock().unwrap();
        let names = Names::load(&conn)?;
        Ok(stored(&conn, item)?
            .into_iter()
            .map(|(mut v, state)| {
                v.fields = compare(&state, &current, &names, true);
                v
            })
            .collect())
    }

    fn restore_version(&self, item: &Item, version: i64) -> Result<()> {
        let tree = self.tree()?;
        let current = State::of(tree.clone(), item)?;
        let old = stored(&self.conn.lock().unwrap(), item)?
            .into_iter()
            .find(|(v, _)| v.id == version)
            .ok_or(Error::NotFound)?
            .1;
        let creds: HashSet<String> = self.credentials()?.into_iter().map(|c| c.id).collect();
        let folder = |id: &Option<String>| id.as_ref().is_none_or(|id| tree.folders.iter().any(|f| &f.id == id));
        // Références disparues depuis : dossier actuel, aucun identifiant.
        match (old, current) {
            (State::Entry(mut e), State::Entry(now)) => {
                if e.url == redact_url(&now.url) {
                    e.url = now.url.clone();
                }
                unredact_settings(&mut e.settings, &now.settings);
                if !folder(&e.folder_id) {
                    e.folder_id = now.folder_id.clone();
                }
                e.credential_id = e.credential_id.filter(|c| creds.contains(c));
                self.save_entry(&e).map(|_| ())
            }
            (State::Folder(mut f), State::Folder(now)) => {
                unredact_settings(&mut f.settings, &now.settings);
                // L'ancien parent peut être devenu un sous-dossier : on ne déplace pas.
                if !folder(&f.parent_id) || f.parent_id.as_ref().is_some_and(|p| is_within(&tree, p, &f.id)) {
                    f.parent_id = now.parent_id.clone();
                }
                f.credentials.retain(|_, c| c.as_ref().is_none_or(|c| creds.contains(c)));
                self.save_folder(&f).map(|_| ())
            }
            _ => Err(Error::NotFound),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnels_are_readable() {
        let v = serde_json::json!([
            {"type": "local", "name": "Web interne", "listenHost": "127.0.0.1", "listenPort": 8080, "destHost": "db", "destPort": 80, "auto": true},
            {"type": "remote", "name": "", "listenHost": "", "listenPort": 9000, "destHost": "127.0.0.1", "destPort": 22, "auto": true},
            {"type": "dynamic", "name": "", "listenHost": "*", "listenPort": 0, "auto": false}
        ]);
        assert_eq!(
            setting_text("tunnels", &v),
            "Web interne : 127.0.0.1:8080 → db:80\nserveur 127.0.0.1:9000 → 127.0.0.1:22\nSOCKS5 0.0.0.0 (port automatique)"
        );
        assert!(secret_key("gatewayPassword") && !secret_key("webPasswordSelector"));
    }
}
