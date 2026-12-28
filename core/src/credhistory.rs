//! Historique des identifiants : à chaque changement d'un secret, l'ancienne
//! version (compte et secrets) est gardée, 10 au plus. Base locale : table
//! chiffrée avec la clé du coffre ; serveur : mêmes règles
//! (`internal/api/credential_history.go`).

use crate::model::{Credential, SecretField};
use crate::source::{Error, Result};
use crate::vault::Key;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub const MAX_VERSIONS: usize = 10;

/// L'historique suit l'identifiant dans la corbeille et disparaît avec lui à la
/// suppression définitive : des déclencheurs plutôt qu'une clé étrangère.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS credential_versions (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE,
  credential_id TEXT NOT NULL,
  username TEXT NOT NULL, domain TEXT NOT NULL, flags INTEGER NOT NULL, changed INTEGER NOT NULL,
  secrets BLOB NOT NULL, author TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS credential_versions_credential ON credential_versions(credential_id, seq);
CREATE TRIGGER IF NOT EXISTS credential_versions_gone AFTER DELETE ON credentials
WHEN NOT EXISTS (SELECT 1 FROM trash_credentials WHERE id = OLD.id)
BEGIN DELETE FROM credential_versions WHERE credential_id = OLD.id; END;
CREATE TRIGGER IF NOT EXISTS credential_versions_trash_gone AFTER DELETE ON trash_credentials
WHEN NOT EXISTS (SELECT 1 FROM credentials WHERE id = OLD.id)
BEGIN DELETE FROM credential_versions WHERE credential_id = OLD.id; END;
";

/// Ordre des bits de `flags` et `changed` (comme `credentials.flags`).
pub(crate) const FIELDS: [SecretField; 4] = [
    SecretField::Password,
    SecretField::PrivateKey,
    SecretField::Passphrase,
    SecretField::Totp,
];

/// Identifiant tel qu'il était avant le changement d'un secret.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CredentialVersion {
    pub id: String,
    pub username: String,
    pub domain: String,
    pub has_password: bool,
    pub has_private_key: bool,
    pub has_passphrase: bool,
    pub has_totp: bool,
    /// Secrets remplacés à cette date (`password`, `privateKey`, `passphrase`, `totp`).
    #[serde(deserialize_with = "crate::model::nullable")]
    pub changed: Vec<String>,
    pub author: String,
    pub created_at: String,
}

impl CredentialVersion {
    /// Secrets présents dans cette version.
    pub fn fields(&self) -> Vec<SecretField> {
        let has = [self.has_password, self.has_private_key, self.has_passphrase, self.has_totp];
        FIELDS.into_iter().zip(has).filter(|(_, h)| *h).map(|(f, _)| f).collect()
    }
}

fn db(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

/// Lie les secrets à une version : ils ne se déchiffrent ni dans une autre
/// version, ni à la place de l'identifiant courant.
fn aad(credential_id: &str, version_id: &str) -> Vec<u8> {
    format!("credential-history:{credential_id}:{version_id}").into_bytes()
}

/// Compte de la session Windows : auteur du changement dans une base locale.
fn author() -> String {
    std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default()
}

/// Garde `old` et ses secrets (`plain`, JSON du coffre), puis élague.
pub(crate) fn push(conn: &Connection, key: &Key, old: &Credential, plain: &[u8], changed: i64, at: &str) -> Result<()> {
    let id = uuid::Uuid::new_v4().to_string();
    let has = [old.has_password, old.has_private_key, old.has_passphrase, old.has_totp];
    let flags = has.iter().enumerate().fold(0i64, |acc, (i, h)| acc | (*h as i64) << i);
    conn.execute(
        "INSERT INTO credential_versions(id, credential_id, username, domain, flags, changed, secrets, author, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id,
            old.id,
            old.username,
            old.domain,
            flags,
            changed,
            key.seal(&aad(&old.id, &id), plain),
            author(),
            at
        ],
    )
    .map_err(db)?;
    conn.execute(
        "DELETE FROM credential_versions WHERE credential_id = ?1 AND seq NOT IN
         (SELECT seq FROM credential_versions WHERE credential_id = ?1 ORDER BY seq DESC LIMIT ?2)",
        params![old.id, MAX_VERSIONS as i64],
    )
    .map_err(db)?;
    Ok(())
}

pub(crate) fn list(conn: &Connection, credential_id: &str) -> Result<Vec<CredentialVersion>> {
    let mut st = conn
        .prepare("SELECT id, username, domain, flags, changed, author, created_at FROM credential_versions WHERE credential_id = ?1 ORDER BY seq DESC")
        .map_err(db)?;
    let rows = st
        .query_map([credential_id], |r| {
            let (flags, changed): (i64, i64) = (r.get(3)?, r.get(4)?);
            Ok(CredentialVersion {
                id: r.get(0)?,
                username: r.get(1)?,
                domain: r.get(2)?,
                has_password: flags & 1 != 0,
                has_private_key: flags & 2 != 0,
                has_passphrase: flags & 4 != 0,
                has_totp: flags & 8 != 0,
                changed: FIELDS
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| changed >> i & 1 != 0)
                    .map(|(_, f)| f.as_str().into())
                    .collect(),
                author: r.get(5)?,
                created_at: r.get(6)?,
            })
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db);
    rows
}

/// Compte et secrets (JSON du coffre) d'une version.
pub(crate) fn open(conn: &Connection, key: &Key, credential_id: &str, version_id: &str) -> Result<(String, String, Zeroizing<Vec<u8>>)> {
    let (username, domain, sealed): (String, String, Vec<u8>) = conn
        .query_row(
            "SELECT username, domain, secrets FROM credential_versions WHERE id = ?1 AND credential_id = ?2
             AND EXISTS (SELECT 1 FROM credentials WHERE id = ?2)",
            [version_id, credential_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db)?
        .ok_or(Error::NotFound)?;
    let plain = key
        .open(&aad(credential_id, version_id), &sealed)
        .ok_or_else(|| Error::Database("ancien secret illisible".into()))?;
    Ok((username, domain, plain))
}

pub(crate) fn remove(conn: &Connection, credential_id: &str, version_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM credential_versions WHERE id = ?1 AND credential_id = ?2",
        [version_id, credential_id],
    )
    .map(|_| ())
    .map_err(db)
}

pub(crate) fn purge(conn: &Connection, credential_id: &str) -> Result<()> {
    conn.execute("DELETE FROM credential_versions WHERE credential_id = ?1", [credential_id])
        .map(|_| ())
        .map_err(db)
}
