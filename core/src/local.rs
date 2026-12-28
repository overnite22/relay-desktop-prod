//! Local data source: a single SQLite file. Inventory is stored in clear like
//! an RDM local data source; every credential secret is sealed with a key
//! derived from the master password (see [`crate::vault`]).

use crate::command::SavedCommand;
use crate::credhistory::{self, CredentialVersion};
use crate::history;
use crate::model::*;
use crate::moves::Item;
use crate::source::{DataSource, Error, Result};
use crate::vault::{random_salt, Key};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use zeroize::{Zeroize, ZeroizeOnDrop};

const VERIFIER: &[u8] = b"relay-local-vault-v1";
pub const MIN_PASSWORD: usize = 8;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS folders (
  id TEXT PRIMARY KEY, parent_id TEXT REFERENCES folders(id), name TEXT NOT NULL,
  credentials TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS credentials (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, username TEXT NOT NULL, domain TEXT NOT NULL,
  notes TEXT NOT NULL, flags INTEGER NOT NULL, secrets BLOB NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS entries (
  id TEXT PRIMARY KEY, folder_id TEXT REFERENCES folders(id), name TEXT NOT NULL, kind TEXT NOT NULL,
  host TEXT NOT NULL, port INTEGER NOT NULL, url TEXT NOT NULL, username TEXT NOT NULL,
  credential_id TEXT REFERENCES credentials(id), settings TEXT NOT NULL, notes TEXT NOT NULL,
  favorite INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS workspaces (id TEXT PRIMARY KEY, name TEXT NOT NULL, entry_ids TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS attachments (
  id TEXT PRIMARY KEY, entry_id TEXT NOT NULL REFERENCES entries(id) ON DELETE CASCADE, name TEXT NOT NULL,
  size INTEGER NOT NULL, data BLOB NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS saved_commands (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, command TEXT NOT NULL, sudo INTEGER NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
";

/// Snippet columns added to `saved_commands` by [`migrate`].
const SNIPPET_COLUMNS: [(&str, &str); 4] = [
    ("description", "TEXT NOT NULL DEFAULT ''"),
    ("category", "TEXT NOT NULL DEFAULT ''"),
    ("enter", "INTEGER NOT NULL DEFAULT 0"),
    ("shortcut", "TEXT NOT NULL DEFAULT ''"),
];

#[derive(Default, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
struct Secrets {
    #[serde(default)]
    password: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    passphrase: String,
    #[serde(default)]
    totp: String,
}

impl Secrets {
    fn flags(&self) -> i64 {
        [&self.password, &self.private_key, &self.passphrase, &self.totp]
            .iter()
            .enumerate()
            .fold(0, |acc, (i, v)| if v.is_empty() { acc } else { acc | 1 << i })
    }

    fn get(&self, field: SecretField) -> &str {
        match field {
            SecretField::Password => &self.password,
            SecretField::PrivateKey => &self.private_key,
            SecretField::Passphrase => &self.passphrase,
            SecretField::Totp => &self.totp,
        }
    }

    /// Bits of the secrets that differ from `other` (same order as `flags`).
    fn changed(&self, other: &Secrets) -> i64 {
        credhistory::FIELDS
            .iter()
            .enumerate()
            .fold(0, |acc, (i, f)| acc | ((self.get(*f) != other.get(*f)) as i64) << i)
    }
}

pub struct LocalSource {
    pub(crate) conn: Mutex<Connection>,
    key: Key,
}

pub(crate) fn db(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

pub(crate) fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl LocalSource {
    /// Creates a new database protected by `password`.
    pub fn create(path: &Path, password: &str) -> Result<Self> {
        if password.chars().count() < MIN_PASSWORD {
            return Err(Error::Invalid(format!(
                "le mot de passe maître doit faire au moins {MIN_PASSWORD} caractères"
            )));
        }
        if path.exists() {
            return Err(Error::Invalid("ce fichier existe déjà".into()));
        }
        let conn = Connection::open(path).map_err(db)?;
        conn.execute_batch(SCHEMA).map_err(db)?;
        let salt = random_salt();
        let key = Key::derive(password, &salt);
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('salt', ?1), ('verifier', ?2)",
            params![&salt[..], key.seal(b"verifier", VERIFIER)],
        )
        .map_err(db)?;
        Self::finish(conn, key)
    }

    /// Opens an existing database; fails with [`Error::BadPassword`].
    pub fn open(path: &Path, password: &str) -> Result<Self> {
        if !path.is_file() {
            return Err(Error::Invalid("fichier de base locale introuvable".into()));
        }
        let conn = Connection::open(path).map_err(db)?;
        let get = |k: &str| -> Result<Vec<u8>> {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [k], |r| r.get(0))
                .optional()
                .map_err(db)?
                .ok_or_else(|| Error::Invalid("ce fichier n'est pas une base Relay".into()))
        };
        let (salt, verifier) = (get("salt")?, get("verifier")?);
        let key = Key::derive(password, &salt);
        if key.open(b"verifier", &verifier).as_deref().map(|v| v.as_slice()) != Some(VERIFIER) {
            return Err(Error::BadPassword);
        }
        conn.execute_batch(SCHEMA).map_err(db)?;
        Self::finish(conn, key)
    }

    fn finish(conn: Connection, key: Key) -> Result<Self> {
        migrate(&conn)?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;")
            .map_err(db)?;
        history::purge(&conn)?;
        Ok(LocalSource {
            conn: Mutex::new(conn),
            key,
        })
    }

    fn folder_exists(conn: &Connection, id: &str) -> Result<bool> {
        conn.query_row("SELECT 1 FROM folders WHERE id = ?1", [id], |_| Ok(()))
            .optional()
            .map(|o| o.is_some())
            .map_err(db)
    }

    fn credential(conn: &Connection, id: &str) -> Result<(Credential, Vec<u8>)> {
        conn.query_row(
            "SELECT id, name, username, domain, notes, flags, created_at, updated_at, secrets FROM credentials WHERE id = ?1",
            [id],
            |r| {
                let flags: i64 = r.get(5)?;
                Ok((
                    Credential {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        username: r.get(2)?,
                        domain: r.get(3)?,
                        notes: r.get(4)?,
                        has_password: flags & 1 != 0,
                        has_private_key: flags & 2 != 0,
                        has_passphrase: flags & 4 != 0,
                        has_totp: flags & 8 != 0,
                        created_at: r.get(6)?,
                        updated_at: r.get(7)?,
                    },
                    r.get(8)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
        .ok_or(Error::NotFound)
    }

    fn secrets(&self, id: &str, sealed: &[u8]) -> Result<Secrets> {
        let plain = self
            .key
            .open(id.as_bytes(), sealed)
            .ok_or_else(|| Error::Database("secret illisible".into()))?;
        Self::parse_secrets(&plain)
    }

    fn parse_secrets(plain: &[u8]) -> Result<Secrets> {
        serde_json::from_slice(plain).map_err(|e| Error::Database(e.to_string()))
    }

    /// Creates or updates a credential; the version that loses a secret goes to
    /// the history. To be called in a transaction.
    fn write_credential(
        &self,
        conn: &Connection,
        id: &str,
        name: &str,
        (username, domain): (&str, &str),
        notes: &str,
        secrets: &Secrets,
    ) -> Result<()> {
        let seal_json = |s: &Secrets| {
            serde_json::to_vec(s)
                .map(zeroize::Zeroizing::new)
                .map_err(|e| Error::Database(e.to_string()))
        };
        let ts = now();
        let old = match Self::credential(conn, id) {
            Ok((c, sealed)) => Some((c, self.secrets(id, &sealed)?)),
            Err(Error::NotFound) => None,
            Err(e) => return Err(e),
        };
        if let Some((c, before)) = &old {
            let changed = before.changed(secrets);
            if changed & before.flags() != 0 {
                credhistory::push(conn, &self.key, c, &seal_json(before)?, changed, &ts)?;
            }
        }
        conn.execute(
            "INSERT INTO credentials(id, name, username, domain, notes, flags, secrets, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(id) DO UPDATE SET name=?2, username=?3, domain=?4, notes=?5, flags=?6, secrets=?7, updated_at=?8",
            params![
                id,
                name,
                username,
                domain,
                notes,
                secrets.flags(),
                self.key.seal(id.as_bytes(), &seal_json(secrets)?),
                ts
            ],
        )
        .map_err(db)?;
        Ok(())
    }

    fn read_tree(conn: &Connection) -> Result<Tree> {
        let mut st = conn
            .prepare("SELECT id, parent_id, name, credentials, created_at, updated_at, settings FROM folders")
            .map_err(db)?;
        let folders = st
            .query_map([], |r| {
                Ok(Folder {
                    id: r.get(0)?,
                    parent_id: r.get(1)?,
                    name: r.get(2)?,
                    credentials: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    settings: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
                    created_at: r.get(4)?,
                    updated_at: r.get(5)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        let mut st = conn
            .prepare(
                "SELECT id, folder_id, name, kind, host, port, url, username, credential_id, settings, notes, favorite, created_at, updated_at FROM entries",
            )
            .map_err(db)?;
        let entries = st
            .query_map([], |r| {
                let kind: String = r.get(3)?;
                Ok(Entry {
                    id: r.get(0)?,
                    folder_id: r.get(1)?,
                    name: r.get(2)?,
                    kind: Kind::parse(&kind).unwrap_or(Kind::Ssh),
                    host: r.get(4)?,
                    port: r.get(5)?,
                    url: r.get(6)?,
                    username: r.get(7)?,
                    credential_id: r.get(8)?,
                    settings: serde_json::from_str(&r.get::<_, String>(9)?).unwrap_or_default(),
                    notes: r.get(10)?,
                    favorite: r.get(11)?,
                    source_id: None,
                    created_at: r.get(12)?,
                    updated_at: r.get(13)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(Tree { folders, entries })
    }
}

impl DataSource for LocalSource {
    fn tree(&self) -> Result<Tree> {
        Self::read_tree(&self.conn.lock().unwrap())
    }

    fn save_folder(&self, folder: &Folder) -> Result<Folder> {
        let name = folder.name.trim();
        if name.is_empty() {
            return Err(Error::Invalid("le nom du dossier est obligatoire".into()));
        }
        let guard = self.conn.lock().unwrap();
        let conn = guard.unchecked_transaction().map_err(db)?;
        let id = if folder.id.is_empty() { new_id() } else { folder.id.clone() };
        // Refuse a parent that does not exist or lies inside the folder itself.
        let mut cursor = folder.parent_id.clone();
        while let Some(p) = cursor {
            if p == id {
                return Err(Error::Invalid("un dossier ne peut pas être placé dans lui-même".into()));
            }
            cursor = conn
                .query_row("SELECT parent_id FROM folders WHERE id = ?1", [&p], |r| {
                    r.get::<_, Option<String>>(0)
                })
                .optional()
                .map_err(db)?
                .ok_or_else(|| Error::Invalid("dossier parent introuvable".into()))?;
        }
        let creds = serde_json::to_string(&folder.credentials).unwrap_or_else(|_| "{}".into());
        let mut settings = folder.settings.clone();
        crate::organize::normalize(&mut settings, true)?;
        let settings = serde_json::Value::Object(settings).to_string();
        let ts = now();
        let item = Item::Folder(id.clone());
        let before = if folder.id.is_empty() {
            None
        } else {
            Some(history::before(Self::read_tree(&conn)?, &item)?)
        };
        if folder.id.is_empty() {
            conn.execute(
                "INSERT INTO folders(id, parent_id, name, credentials, created_at, updated_at, settings) VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
                params![id, folder.parent_id, name, creds, ts, settings],
            )
            .map_err(db)?;
        } else if conn
            .execute(
                "UPDATE folders SET parent_id = ?2, name = ?3, credentials = ?4, updated_at = ?5, settings = ?6 WHERE id = ?1",
                params![id, folder.parent_id, name, creds, ts, settings],
            )
            .map_err(db)?
            == 0
        {
            return Err(Error::NotFound);
        }
        let tree = Self::read_tree(&conn)?;
        if let Some(before) = before {
            history::record(&conn, &item, before, tree.clone())?;
        }
        conn.commit().map_err(db)?;
        tree.folders.into_iter().find(|f| f.id == id).ok_or(Error::NotFound)
    }

    fn delete_folder(&self, id: &str) -> Result<()> {
        history::trash_folder(&self.conn.lock().unwrap(), id)
    }

    fn save_entry(&self, e: &Entry) -> Result<Entry> {
        if e.name.trim().is_empty() {
            return Err(Error::Invalid("le nom est obligatoire".into()));
        }
        if e.kind != Kind::Web && e.host.trim().is_empty() {
            return Err(Error::Invalid("l'hôte est obligatoire".into()));
        }
        let guard = self.conn.lock().unwrap();
        let conn = guard.unchecked_transaction().map_err(db)?;
        if let Some(f) = &e.folder_id {
            if !Self::folder_exists(&conn, f)? {
                return Err(Error::Invalid("dossier introuvable".into()));
            }
        }
        if let Some(c) = e.credential_id.as_deref() {
            Self::credential(&conn, c).map_err(|_| Error::Invalid("identifiant introuvable".into()))?;
        }
        let id = if e.id.is_empty() { new_id() } else { e.id.clone() };
        let item = Item::Entry(id.clone());
        let before = if e.id.is_empty() {
            None
        } else {
            Some(history::before(Self::read_tree(&conn)?, &item)?)
        };
        let mut settings = e.settings.clone();
        crate::organize::normalize(&mut settings, false)?;
        let settings = serde_json::Value::Object(settings).to_string();
        let ts = now();
        let p = params![
            id,
            e.folder_id,
            e.name.trim(),
            e.kind.as_str(),
            e.host.trim(),
            e.port,
            e.url.trim(),
            e.username.trim(),
            e.credential_id,
            settings,
            e.notes,
            e.favorite,
            ts
        ];
        let n = if e.id.is_empty() {
            conn.execute("INSERT INTO entries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)", p)
        } else {
            conn.execute(
                "UPDATE entries SET folder_id=?2, name=?3, kind=?4, host=?5, port=?6, url=?7, username=?8, credential_id=?9, settings=?10, notes=?11, favorite=?12, updated_at=?13 WHERE id=?1",
                p,
            )
        }
        .map_err(db)?;
        if n == 0 {
            return Err(Error::NotFound);
        }
        let tree = Self::read_tree(&conn)?;
        if let Some(before) = before {
            history::record(&conn, &item, before, tree.clone())?;
        }
        conn.commit().map_err(db)?;
        tree.entries.into_iter().find(|x| x.id == id).ok_or(Error::NotFound)
    }

    fn delete_entry(&self, id: &str) -> Result<()> {
        history::trash_entry(&self.conn.lock().unwrap(), id)
    }

    fn credentials(&self) -> Result<Vec<Credential>> {
        let conn = self.conn.lock().unwrap();
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM credentials ORDER BY name COLLATE NOCASE")
            .map_err(db)?
            .query_map([], |r| r.get(0))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?;
        ids.iter().map(|id| Self::credential(&conn, id).map(|(c, _)| c)).collect()
    }

    fn save_credential(&self, id: Option<&str>, input: &CredentialInput) -> Result<Credential> {
        if input.name.trim().is_empty() {
            return Err(Error::Invalid("le nom de l'identifiant est obligatoire".into()));
        }
        let conn = self.conn.lock().unwrap();
        let (id, mut secrets) = match id {
            Some(id) => {
                let (_, sealed) = Self::credential(&conn, id)?;
                (id.to_owned(), self.secrets(id, &sealed)?)
            }
            None => (new_id(), Secrets::default()),
        };
        for (slot, value) in [
            (&mut secrets.password, &input.password),
            (&mut secrets.private_key, &input.private_key),
            (&mut secrets.passphrase, &input.passphrase),
            (&mut secrets.totp, &input.totp),
        ] {
            if let Some(v) = value {
                slot.zeroize();
                *slot = v.clone();
            }
        }
        let tx = conn.unchecked_transaction().map_err(db)?;
        let account = (input.username.trim(), input.domain.trim());
        self.write_credential(&tx, &id, input.name.trim(), account, &input.notes, &secrets)?;
        tx.commit().map_err(db)?;
        Self::credential(&conn, &id).map(|(c, _)| c)
    }

    fn credential_history(&self, id: &str) -> Result<Vec<CredentialVersion>> {
        let conn = self.conn.lock().unwrap();
        Self::credential(&conn, id)?;
        credhistory::list(&conn, id)
    }

    fn reveal_version(&self, id: &str, version: &str, field: SecretField) -> Result<String> {
        let (_, _, plain) = credhistory::open(&self.conn.lock().unwrap(), &self.key, id, version)?;
        Ok(Self::parse_secrets(&plain)?.get(field).to_owned())
    }

    fn restore_credential_version(&self, id: &str, version: &str) -> Result<Credential> {
        let conn = self.conn.lock().unwrap();
        let (current, _) = Self::credential(&conn, id)?;
        let (username, domain, plain) = credhistory::open(&conn, &self.key, id, version)?;
        let secrets = Self::parse_secrets(&plain)?;
        let tx = conn.unchecked_transaction().map_err(db)?;
        credhistory::remove(&tx, id, version)?;
        self.write_credential(&tx, id, &current.name, (&username, &domain), &current.notes, &secrets)?;
        tx.commit().map_err(db)?;
        Self::credential(&conn, id).map(|(c, _)| c)
    }

    fn purge_history(&self, id: &str) -> Result<()> {
        credhistory::purge(&self.conn.lock().unwrap(), id)
    }

    fn delete_credential(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let used: i64 = conn
            .query_row("SELECT count(*) FROM entries WHERE credential_id = ?1", [id], |r| r.get(0))
            .map_err(db)?;
        if used > 0 {
            return Err(Error::Invalid(format!("identifiant utilisé par {used} entrée(s)")));
        }
        history::trash_credential(&conn, id)
    }

    fn attachments(&self, entry_id: &str) -> Result<Vec<Attachment>> {
        let conn = self.conn.lock().unwrap();
        if conn
            .query_row("SELECT 1 FROM entries WHERE id = ?1", [entry_id], |_| Ok(()))
            .optional()
            .map_err(db)?
            .is_none()
        {
            return Err(Error::NotFound);
        }
        let mut st = conn
            .prepare("SELECT id, name, size, created_at FROM attachments WHERE entry_id = ?1 ORDER BY created_at DESC, id")
            .map_err(db)?;
        let rows = st
            .query_map([entry_id], |r| {
                Ok(Attachment {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    size: r.get(2)?,
                    created_at: r.get(3)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db);
        rows
    }

    fn add_attachment(&self, entry_id: &str, name: &str, data: &[u8]) -> Result<Attachment> {
        let name = attachment_name(name).ok_or_else(|| Error::Invalid("nom de fichier invalide".into()))?;
        if data.is_empty() {
            return Err(Error::Invalid("fichier vide ou illisible".into()));
        }
        if data.len() > MAX_ATTACHMENT_SIZE {
            return Err(Error::Invalid("le fichier dépasse 10 Mio".into()));
        }
        let a = Attachment {
            id: new_id(),
            name,
            size: data.len() as i64,
            created_at: now(),
        };
        let sealed = self.key.seal(format!("attachment:{}", a.id).as_bytes(), data);
        let conn = self.conn.lock().unwrap();
        match conn.execute(
            "INSERT INTO attachments(id, entry_id, name, size, data, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![a.id, entry_id, a.name, a.size, sealed, a.created_at],
        ) {
            Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => Err(Error::NotFound),
            r => r.map(|_| a).map_err(db),
        }
    }

    fn attachment_data(&self, entry_id: &str, attachment_id: &str) -> Result<Vec<u8>> {
        let sealed: Vec<u8> = self
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT data FROM attachments WHERE id = ?1 AND entry_id = ?2",
                [attachment_id, entry_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)?
            .ok_or(Error::NotFound)?;
        self.key
            .open(format!("attachment:{attachment_id}").as_bytes(), &sealed)
            .map(|p| p.to_vec())
            .ok_or_else(|| Error::Database("pièce jointe illisible".into()))
    }

    fn delete_attachment(&self, entry_id: &str, attachment_id: &str) -> Result<()> {
        match self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM attachments WHERE id = ?1 AND entry_id = ?2", [attachment_id, entry_id])
            .map_err(db)?
        {
            0 => Err(Error::NotFound),
            _ => Ok(()),
        }
    }

    fn saved_commands(&self) -> Result<Vec<SavedCommand>> {
        let conn = self.conn.lock().unwrap();
        let mut st = conn
            .prepare(
                "SELECT id, name, command, sudo, description, category, enter, shortcut, created_at, updated_at
                 FROM saved_commands ORDER BY name COLLATE NOCASE",
            )
            .map_err(db)?;
        let rows = st
            .query_map([], |r| {
                Ok(SavedCommand {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    command: r.get(2)?,
                    sudo: r.get(3)?,
                    description: r.get(4)?,
                    category: r.get(5)?,
                    enter: r.get(6)?,
                    shortcut: r.get(7)?,
                    created_at: r.get(8)?,
                    updated_at: r.get(9)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db);
        rows
    }

    fn save_command(&self, c: &SavedCommand) -> Result<SavedCommand> {
        let mut c = c.clone();
        c.name = c.name.trim().to_owned();
        if c.name.is_empty() || c.command.trim().is_empty() {
            return Err(Error::Invalid("nom et commande obligatoires".into()));
        }
        let conn = self.conn.lock().unwrap();
        c.updated_at = now();
        if c.id.is_empty() {
            c.id = new_id();
            c.created_at = c.updated_at.clone();
            conn.execute(
                "INSERT INTO saved_commands(id, name, command, sudo, created_at, updated_at, description, category, enter, shortcut)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9)",
                params![
                    c.id,
                    c.name,
                    c.command,
                    c.sudo,
                    c.updated_at,
                    c.description,
                    c.category,
                    c.enter,
                    c.shortcut
                ],
            )
            .map_err(db)?;
        } else if conn
            .execute(
                "UPDATE saved_commands SET name = ?2, command = ?3, sudo = ?4, updated_at = ?5,
                 description = ?6, category = ?7, enter = ?8, shortcut = ?9 WHERE id = ?1",
                params![
                    c.id,
                    c.name,
                    c.command,
                    c.sudo,
                    c.updated_at,
                    c.description,
                    c.category,
                    c.enter,
                    c.shortcut
                ],
            )
            .map_err(db)?
            == 0
        {
            return Err(Error::NotFound);
        }
        Ok(c)
    }

    fn delete_command(&self, id: &str) -> Result<()> {
        match self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM saved_commands WHERE id = ?1", [id])
            .map_err(db)?
        {
            0 => Err(Error::NotFound),
            _ => Ok(()),
        }
    }

    fn export_backup(&self, password: &str) -> Result<Vec<u8>> {
        let dir = std::env::temp_dir().join(format!("relay-backup-{}", new_id()));
        std::fs::create_dir(&dir).map_err(|e| Error::Database(e.to_string()))?;
        let file = dir.join("copy.rdb");
        let copy = self
            .conn
            .lock()
            .unwrap()
            .execute("VACUUM INTO ?1", [file.to_string_lossy().as_ref()])
            .map_err(db)
            .and_then(|_| std::fs::read(&file).map_err(|e| Error::Database(e.to_string())));
        let _ = std::fs::remove_dir_all(&dir);
        crate::backup::seal(&zeroize::Zeroizing::new(copy?), password)
    }

    fn merge_entries(&self, keep: &str, others: &[String]) -> Result<Entry> {
        crate::admin::merge(self, keep, others)
    }

    fn import_preview(&self, data: &[u8], opt: &crate::admin::ImportOptions) -> Result<crate::admin::ImportPlan> {
        crate::imports::parse(data, opt)
    }

    fn export_inventory(&self, format: &str, secrets: bool) -> Result<Vec<u8>> {
        crate::inventory::export(self, format, secrets)
    }

    fn import_apply(&self, data: &[u8], opt: &crate::admin::ImportOptions) -> Result<crate::admin::ImportResult> {
        crate::rdmimport::apply(self, &crate::imports::parse(data, opt)?, opt)
    }

    fn workspaces(&self) -> Result<Vec<Workspace>> {
        let conn = self.conn.lock().unwrap();
        // Entries in the trash are left out, and come back when restored.
        let mut st = conn
            .prepare(
                "SELECT id, name, (SELECT json_group_array(value) FROM (SELECT value FROM json_each(entry_ids)
                   WHERE value IN (SELECT id FROM entries) ORDER BY key)) FROM workspaces ORDER BY name COLLATE NOCASE",
            )
            .map_err(db)?;
        let rows = st
            .query_map([], |r| {
                Ok(Workspace {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    entry_ids: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db);
        rows
    }

    fn save_workspace(&self, w: &Workspace) -> Result<Workspace> {
        if w.name.trim().is_empty() {
            return Err(Error::Invalid("le nom de l'espace de travail est obligatoire".into()));
        }
        let id = if w.id.is_empty() { new_id() } else { w.id.clone() };
        let ids = serde_json::to_string(&w.entry_ids).unwrap_or_else(|_| "[]".into());
        self.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO workspaces(id, name, entry_ids) VALUES (?1, ?2, ?3) ON CONFLICT(id) DO UPDATE SET name = ?2, entry_ids = ?3",
                params![id, w.name.trim(), ids],
            )
            .map_err(db)?;
        Ok(Workspace {
            id,
            name: w.name.trim().into(),
            entry_ids: w.entry_ids.clone(),
        })
    }

    fn delete_workspace(&self, id: &str) -> Result<()> {
        match self
            .conn
            .lock()
            .unwrap()
            .execute("DELETE FROM workspaces WHERE id = ?1", [id])
            .map_err(db)?
        {
            0 => Err(Error::NotFound),
            _ => Ok(()),
        }
    }

    fn reveal(&self, credential_id: &str, field: SecretField) -> Result<String> {
        let conn = self.conn.lock().unwrap();
        let (_, sealed) = Self::credential(&conn, credential_id)?;
        Ok(self.secrets(credential_id, &sealed)?.get(field).to_owned())
    }
}

/// Idempotent schema upgrades of older local databases.
fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(history::SCHEMA).map_err(db)?;
    // Après la corbeille : ses déclencheurs s'y réfèrent.
    conn.execute_batch(credhistory::SCHEMA).map_err(db)?;
    let folders = [("settings", "TEXT NOT NULL DEFAULT '{}'")];
    for (table, columns) in [("folders", &folders[..]), ("saved_commands", &SNIPPET_COLUMNS[..])] {
        for (name, kind) in columns {
            let present: i64 = conn
                .query_row("SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2", [table, name], |r| {
                    r.get(0)
                })
                .map_err(db)?;
            if present == 0 {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {kind}"))
                    .map_err(db)?;
            }
        }
    }
    Ok(())
}
