//! Inventory export (CSV / JSON) for local sources, same layout as the Relay
//! server's `POST /api/export`: folders, entries, settings and credentials,
//! secrets only on explicit request.

use crate::model::SecretField;
use crate::source::{DataSource, Error, Result};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Neutralises spreadsheet formulas (=, +, -, @); the CSV import removes it.
fn no_formula(s: &str) -> String {
    match s.as_bytes().first() {
        Some(c) if b"=+-@\t\r".contains(c) => format!("'{s}"),
        _ => s.to_string(),
    }
}

fn csv_cell(s: &str) -> String {
    let s = no_formula(s);
    if s.contains([';', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

/// Builds the inventory (JSON value) of `src`.
pub fn build(src: &dyn DataSource, secrets: bool) -> Result<Value> {
    let tree = src.tree()?;
    let parents: HashMap<&str, (&str, Option<&str>)> = tree
        .folders
        .iter()
        .map(|f| (f.id.as_str(), (f.name.as_str(), f.parent_id.as_deref())))
        .collect();
    fn path_in<'a>(parents: &HashMap<&'a str, (&'a str, Option<&'a str>)>, mut id: Option<&'a str>) -> Vec<String> {
        let mut out = vec![];
        while let Some((name, parent)) = id.and_then(|i| parents.get(i)).filter(|_| out.len() < 256) {
            out.insert(0, name.to_string());
            id = *parent;
        }
        out
    }
    let path_of = |id| path_in(&parents, id);
    let creds = src.credentials()?;
    let names: HashMap<&str, &str> = creds.iter().map(|c| (c.id.as_str(), c.name.as_str())).collect();
    let mut cj = vec![];
    for c in &creds {
        let mut v = serde_json::to_value(c).map_err(|e| Error::Invalid(e.to_string()))?;
        if let Some(o) = v.as_object_mut() {
            o.remove("createdAt");
            o.remove("updatedAt");
            if secrets {
                for (has, field, key) in [
                    (c.has_password, SecretField::Password, "password"),
                    (c.has_private_key, SecretField::PrivateKey, "privateKey"),
                    (c.has_passphrase, SecretField::Passphrase, "passphrase"),
                    (c.has_totp, SecretField::Totp, "totp"),
                ] {
                    if has {
                        o.insert(key.into(), Value::String(src.reveal(&c.id, field)?));
                    }
                }
            }
        }
        cj.push(v);
    }
    let folders: Vec<Value> = tree
        .folders
        .iter()
        .map(|f| json!({"id": f.id, "parentId": f.parent_id, "name": f.name, "path": path_of(Some(&f.id)), "credentials": f.credentials}))
        .collect();
    let mut entries = vec![];
    for e in &tree.entries {
        let mut v = serde_json::to_value(e).map_err(|x| Error::Invalid(x.to_string()))?;
        if let Some(o) = v.as_object_mut() {
            o.insert("path".into(), json!(path_of(e.folder_id.as_deref())));
            let cname = e.credential_id.as_deref().and_then(|i| names.get(i)).copied().unwrap_or("");
            o.insert("credential".into(), json!(cname));
        }
        entries.push(v);
    }
    Ok(json!({
        "format": "relay-inventory",
        "version": 1,
        "exportedAt": time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).unwrap_or_default(),
        "includesSecrets": secrets,
        "folders": folders,
        "entries": entries,
        "credentials": cj,
    }))
}

/// Serialises the inventory as JSON or CSV (one row per entry, `;`, UTF-8 BOM).
pub fn export(src: &dyn DataSource, format: &str, secrets: bool) -> Result<Vec<u8>> {
    let inv = build(src, secrets)?;
    if format == "json" {
        return serde_json::to_vec_pretty(&inv).map_err(|e| Error::Invalid(e.to_string()));
    }
    if format != "csv" {
        return Err(Error::Invalid("format d'export inconnu (csv ou json)".into()));
    }
    let creds: HashMap<&str, &Value> = inv["credentials"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| (c["id"].as_str().unwrap_or(""), c))
        .collect();
    let mut head = vec![
        "Nom",
        "Protocole",
        "Hôte",
        "Port",
        "Utilisateur",
        "Domaine",
        "Dossier",
        "URL",
        "Identifiant",
        "Notes",
        "Réglages",
    ];
    if secrets {
        head.push("Mot de passe");
    }
    let mut out = String::from("\u{feff}");
    out.push_str(&head.join(";"));
    out.push_str("\r\n");
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    for e in inv["entries"].as_array().into_iter().flatten() {
        let c = e["credentialId"]
            .as_str()
            .and_then(|i| creds.get(i))
            .copied()
            .unwrap_or(&Value::Null);
        let port = e["port"].as_u64().filter(|p| *p > 0).map(|p| p.to_string()).unwrap_or_default();
        let settings = match &e["settings"] {
            Value::Object(m) if !m.is_empty() => e["settings"].to_string(),
            _ => String::new(),
        };
        let path: Vec<String> = e["path"].as_array().into_iter().flatten().map(s).collect();
        let user = Some(s(&e["username"]))
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| s(&c["username"]));
        let mut row = vec![
            s(&e["name"]),
            s(&e["kind"]),
            s(&e["host"]),
            port,
            user,
            s(&c["domain"]),
            path.join("/"),
            s(&e["url"]),
            s(&e["credential"]),
            s(&e["notes"]),
            settings,
        ];
        if secrets {
            row.push(s(&c["password"]));
        }
        out.push_str(&row.iter().map(|v| csv_cell(v)).collect::<Vec<_>>().join(";"));
        out.push_str("\r\n");
    }
    Ok(out.into_bytes())
}
