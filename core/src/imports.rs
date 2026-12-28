//! Other import formats (mRemoteNG, PuTTY sessions, generic CSV, KeePass 2,
//! Bitwarden) for local sources: a port of the Relay server's
//! `internal/imports`, producing the same plan as `rdmimport` (same preview,
//! same apply). Imported files are analysed in memory and never kept.

use crate::admin::*;
use crate::source::{Error, Result};
use std::collections::{HashMap, HashSet};

/// Import formats and their labels (default root folder: "Import <label>").
pub const FORMATS: &[(&str, &str)] = &[
    ("rdm", "Remote Desktop Manager"),
    ("mremoteng", "mRemoteNG"),
    ("putty", "PuTTY"),
    ("csv", "CSV"),
    ("keepass", "KeePass"),
    ("bitwarden", "Bitwarden"),
];

/// Relay fields a CSV column can feed.
pub const CSV_FIELDS: &[&str] = &[
    "name", "kind", "host", "port", "username", "password", "domain", "folder", "notes", "url",
];

/// Returned when an mRemoteNG file is protected by a master password.
pub const NEED_PASSWORD: &str = "fichier protégé par un mot de passe maître : saisissez-le";

pub fn label(format: &str) -> &'static str {
    FORMATS.iter().find(|f| f.0 == format).map_or("RDM", |f| f.1)
}

fn inv(s: impl Into<String>) -> Error {
    Error::Invalid(s.into())
}

/// Analyses `data` in the format chosen by `opt`.
pub fn parse(data: &[u8], opt: &ImportOptions) -> Result<ImportPlan> {
    if data.len() > crate::rdmimport::MAX_IMPORT {
        return Err(inv("fichier trop volumineux (32 Mo maximum)"));
    }
    let format = if opt.format.is_empty() { "rdm" } else { opt.format.as_str() };
    let mut p = match format {
        "rdm" => crate::rdmimport::parse(data)?,
        "mremoteng" => mremoteng(data, &opt.password)?,
        "putty" => putty(data)?,
        "csv" => csv(data, opt)?,
        "keepass" => keepass(data, opt.link)?,
        "bitwarden" => bitwarden(data, opt.link)?,
        _ => return Err(inv(format!("format d'import inconnu : {format}"))),
    };
    p.format = format.into();
    Ok(p)
}

// ---------- Shared helpers ----------

/// Decodes UTF-16 (BOM), UTF-8 (optional BOM) or, failing that, Latin-1.
fn text(b: &[u8]) -> String {
    if b.len() >= 2 && (b[..2] == [0xFF, 0xFE] || b[..2] == [0xFE, 0xFF]) {
        let be = b[0] == 0xFE;
        let u: Vec<u16> = b[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| if be { u16::from_be_bytes(*c) } else { u16::from_le_bytes(*c) })
            .collect();
        return String::from_utf16_lossy(&u);
    }
    let b = b.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(b);
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|&c| c as char).collect(),
    }
}

/// XML without DTD: no entity (internal or external) is ever expanded.
fn xml(s: &str) -> Result<roxmltree::Document<'_>> {
    let opt = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..Default::default()
    };
    roxmltree::Document::parse_with_options(s, opt).map_err(|e| inv(format!("XML invalide : {e}")))
}

fn first(v: &[&str]) -> String {
    v.iter().map(|s| s.trim()).find(|s| !s.is_empty()).unwrap_or("").to_string()
}

fn elems<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = roxmltree::Node<'a, 'i>> {
    n.children()
        .filter(move |c| c.is_element() && c.tag_name().name().eq_ignore_ascii_case(name))
}

fn child_text(n: roxmltree::Node, name: &'static str) -> String {
    elems(n, name).next().and_then(|c| c.text()).unwrap_or("").trim().to_string()
}

/// Deduplicates the credentials created from user/domain/password triples.
#[derive(Default)]
struct Creds {
    by_key: HashMap<String, (String, String)>,
    names: HashMap<String, usize>,
}

impl Creds {
    /// Returns (reference, name) of the credential, created if needed.
    fn add(&mut self, p: &mut ImportPlan, user: &str, domain: &str, password: &str) -> Option<(String, String)> {
        if password.is_empty() {
            return None;
        }
        let key = format!("{}\0{}\0{password}", user.to_lowercase(), domain.to_lowercase());
        if let Some(r) = self.by_key.get(&key) {
            return Some(r.clone());
        }
        let mut name = if domain.is_empty() {
            user.to_string()
        } else {
            format!("{domain}\\{user}")
        };
        if name.is_empty() {
            name = "Mot de passe importé".into();
        }
        let n = self.names.entry(name.to_lowercase()).or_insert(0);
        *n += 1;
        if *n > 1 {
            name = format!("{name} ({n})");
        }
        let r = (format!("cred-{}", p.credentials.len() + 1), name.clone());
        p.credentials.push(ImportCredential {
            source_id: r.0.clone(),
            name,
            username: user.into(),
            domain: domain.into(),
            password: password.into(),
            has_password: true,
            ..Default::default()
        });
        self.by_key.insert(key, r.clone());
        Some(r)
    }
}

fn add_folder(p: &mut ImportPlan, seen: &mut HashSet<String>, path: &[String]) {
    for i in 1..=path.len() {
        if seen.insert(path[..i].join("\0")) {
            p.folders.push(ImportFolder { path: path[..i].to_vec() });
        }
    }
}

fn split_folder(s: &str) -> Vec<String> {
    s.split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn split_host_port(s: &str) -> (String, u16) {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((h, p)) = rest.split_once("]:") {
            if let Ok(n @ 1..) = p.parse::<u16>() {
                return (h.into(), n);
            }
        }
        return (rest.trim_end_matches(']').into(), 0);
    }
    if let (1, Some((h, p))) = (s.matches(':').count(), s.split_once(':')) {
        if let Ok(n @ 1..) = p.parse::<u16>() {
            return (h.into(), n);
        }
    }
    (s.into(), 0)
}

fn kind_for(proto: &str) -> &'static str {
    match proto.trim().to_lowercase().as_str() {
        "rdp" | "mstsc" | "rdpconfigured" | "remote desktop" => "rdp",
        "ssh" | "ssh1" | "ssh2" | "sftp" | "putty" => "ssh",
        "vnc" | "rfb" => "vnc",
        "web" | "http" | "https" | "url" | "lien" | "link" => "web",
        _ => "",
    }
}

fn kind_by_port(port: u16) -> &'static str {
    match port {
        22 => "ssh",
        3389 => "rdp",
        5900..=5999 => "vnc",
        80 | 443 | 8080 | 8443 => "web",
        _ => "",
    }
}

fn default_port(kind: &str, port: u16) -> u16 {
    match (port, kind) {
        (1.., _) => port,
        (_, "rdp") => 3389,
        (_, "ssh") => 22,
        (_, "vnc") => 5900,
        _ => 0,
    }
}

/// Connection target in a password manager URL: ssh://, rdp://, vnc://,
/// cmd://mstsc /v:host, or a bare host:port on a known port. Web sites do not
/// create entries. Returns (kind, host, port, user).
fn target(raw: &str) -> Option<(&'static str, String, u16, String)> {
    let raw = raw.trim();
    let low = raw.to_lowercase();
    if low.starts_with("cmd://") {
        if !low.contains("mstsc") {
            return None;
        }
        let f = raw.split_whitespace().find(|f| f.to_lowercase().starts_with("/v:"))?;
        let (h, p) = split_host_port(f[3..].trim_matches('"'));
        return (!h.is_empty()).then_some(("rdp", h, p, String::new()));
    }
    if let Ok(u) = url::Url::parse(raw) {
        if let Some(h) = u.host_str().filter(|h| !h.is_empty()) {
            let k = match u.scheme() {
                "ssh" | "sftp" => "ssh",
                "rdp" => "rdp",
                "vnc" => "vnc",
                _ => return None,
            };
            return Some((
                k,
                h.trim_matches(['[', ']']).to_string(),
                u.port().unwrap_or(0),
                u.username().to_string(),
            ));
        }
    }
    if raw.contains(['/', ' ', '@']) {
        return None;
    }
    let (h, p) = split_host_port(raw);
    let k = kind_by_port(p);
    (p > 0 && !h.is_empty() && !k.is_empty() && k != "web").then_some((k, h, p, String::new()))
}

fn clean_totp(s: &str) -> String {
    let s = s.trim();
    if crate::totp::parse_secret(s).is_some() {
        s.to_string()
    } else {
        String::new()
    }
}

// ---------- mRemoteNG ----------

const MRNG_DEFAULT_KEY: &str = "mR3m";
const MRNG_KDF_BUDGET: i64 = 60_000_000;

fn pbkdf2_sha1(pw: &[u8], salt: &[u8], iter: u32) -> [u8; 32] {
    use hmac::{Hmac, Mac};
    type H = Hmac<sha1::Sha1>;
    let base = <H as Mac>::new_from_slice(pw).expect("HMAC accepte toute clé");
    let mut out = [0u8; 32];
    for (i, chunk) in out.chunks_mut(20).enumerate() {
        let mut m = base.clone();
        m.update(salt);
        m.update(&(i as u32 + 1).to_be_bytes());
        let mut u = m.finalize().into_bytes();
        let mut t = u;
        for _ in 1..iter {
            let mut m = base.clone();
            m.update(&u);
            u = m.finalize().into_bytes();
            t.iter_mut().zip(u.iter()).for_each(|(a, b)| *a ^= b);
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
    }
    out
}

/// mRemoteNG secrets (AeadCryptographyProvider): base64(salt[16] | nonce[16] |
/// ciphertext | tag[16]), AES-256-GCM key from PBKDF2-HMAC-SHA1, salt as AAD.
struct Mrng {
    iter: u32,
    budget: i64,
}

impl Mrng {
    fn decrypt(&mut self, b64: &str, password: &str) -> Result<String> {
        use aes_gcm::aead::{consts::U16, Aead, KeyInit, Payload};
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|_| inv("secret mRemoteNG illisible"))?;
        if raw.len() < 48 {
            return Err(inv("secret mRemoteNG illisible"));
        }
        self.budget -= i64::from(self.iter);
        if self.budget < 0 {
            return Err(inv("fichier mRemoteNG trop coûteux à déchiffrer (trop de secrets ou d'itérations)"));
        }
        let (salt, rest) = raw.split_at(16);
        let (nonce, ct) = rest.split_at(16);
        let key = zeroize::Zeroizing::new(pbkdf2_sha1(password.as_bytes(), salt, self.iter));
        let c = aes_gcm::AesGcm::<aes_gcm::aes::Aes256, U16>::new_from_slice(&key[..]).map_err(|_| inv("clé invalide"))?;
        let pt = c
            .decrypt(aes_gcm::Nonce::<U16>::from_slice(nonce), Payload { msg: ct, aad: salt })
            .map_err(|_| inv("déchiffrement impossible"))?;
        String::from_utf8(pt).map_err(|_| inv("secret mRemoteNG illisible"))
    }
}

struct MrngCtx<'k> {
    cr: Mrng,
    key: &'k str,
    p: ImportPlan,
    creds: Creds,
    seen: HashSet<String>,
    failed: usize,
}

type Inherited = (String, String, String); // user, domain, password

fn mrng_walk(cx: &mut MrngCtx, parent: roxmltree::Node, path: &[String], inh: &Inherited) {
    for n in elems(parent, "Node") {
        let a = |k: &str| n.attribute(k).unwrap_or("").to_string();
        let inherits = |f: &str| {
            n.attribute(format!("Inherit{f}").as_str())
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        };
        let mut pw = String::new();
        let enc = a("Password");
        if !enc.is_empty() && !inherits("Password") {
            match cx.cr.decrypt(&enc, cx.key) {
                Ok(v) => pw = v,
                Err(_) => cx.failed += 1,
            }
        }
        let cur: Inherited = (
            if inherits("Username") { inh.0.clone() } else { a("Username") },
            if inherits("Domain") { inh.1.clone() } else { a("Domain") },
            if inherits("Password") { inh.2.clone() } else { pw },
        );
        let name = first(&[&a("Name"), &a("Hostname"), "Sans nom"]);
        if a("Type").eq_ignore_ascii_case("Container") {
            let mut sub = path.to_vec();
            sub.push(name);
            add_folder(&mut cx.p, &mut cx.seen, &sub);
            mrng_walk(cx, n, &sub, &cur);
            continue;
        }
        let proto = a("Protocol");
        let kind = kind_for(&proto);
        let host = a("Hostname").trim().to_string();
        let skip = |r: &str| ImportSkipped {
            name: name.clone(),
            kind: proto.clone(),
            reason: r.into(),
        };
        if kind.is_empty() || host.is_empty() {
            let s = skip(if kind.is_empty() {
                "protocole non pris en charge"
            } else {
                "hôte absent"
            });
            cx.p.skipped.push(s);
            continue;
        }
        let port: u16 = a("Port").parse().unwrap_or(0);
        let mut e = ImportEntry {
            name: name.clone(),
            kind: kind.into(),
            host: host.clone(),
            path: path.to_vec(),
            notes: a("Descr").trim().into(),
            rdm_type: proto.clone(),
            ..Default::default()
        };
        if kind == "web" {
            let scheme = if proto.eq_ignore_ascii_case("https") { "https" } else { "http" };
            e.host.clear();
            e.url = format!("{scheme}://{host}");
            if port > 0 && !matches!((scheme, port), ("http", 80) | ("https", 443)) {
                e.url.push_str(&format!(":{port}"));
            }
        } else {
            e.port = default_port(kind, port);
        }
        if let Some((r, cname)) = cx.creds.add(&mut cx.p, &cur.0, &cur.1, &cur.2) {
            e.credential_ref = r;
            e.credential = cname;
        } else {
            e.username = if !cur.1.is_empty() && !cur.0.is_empty() && kind == "rdp" {
                format!("{}\\{}", cur.1, cur.0)
            } else {
                cur.0.clone()
            };
        }
        cx.p.entries.push(e);
        mrng_walk(cx, n, path, &cur);
    }
}

fn mremoteng(data: &[u8], password: &str) -> Result<ImportPlan> {
    let src = text(data);
    let doc = xml(&src)?;
    let root = doc.root_element();
    if !root.tag_name().name().eq_ignore_ascii_case("Connections") {
        return Err(inv(
            "ce fichier n'est pas un confCons.xml mRemoteNG (racine <Connections> attendue)",
        ));
    }
    let ver: f64 = root.attribute("ConfVersion").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    if ver < 2.6 {
        return Err(inv(
            "fichier mRemoteNG trop ancien (ConfVersion < 2.6) : ouvrez-le puis réenregistrez-le avec mRemoteNG 1.76 ou plus récent",
        ));
    }
    let (e, m) = (
        root.attribute("EncryptionEngine").unwrap_or(""),
        root.attribute("BlockCipherMode").unwrap_or(""),
    );
    if (!e.is_empty() && !e.eq_ignore_ascii_case("AES")) || (!m.is_empty() && !m.eq_ignore_ascii_case("GCM")) {
        return Err(inv(format!(
            "chiffrement {e}/{m} non pris en charge : choisissez AES/GCM dans les options de mRemoteNG"
        )));
    }
    let iter = match root.attribute("KdfIterations") {
        None | Some("") => 1000,
        Some(v) => v
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=1_000_000).contains(n))
            .ok_or_else(|| inv("KdfIterations invalide"))?,
    };
    let mut cr = Mrng {
        iter,
        budget: MRNG_KDF_BUDGET,
    };
    let mut key = MRNG_DEFAULT_KEY;
    if let Some(prot) = root.attribute("Protected").filter(|s| !s.is_empty()) {
        if cr.decrypt(prot, MRNG_DEFAULT_KEY).ok().as_deref() != Some("ThisIsNotProtected") {
            if password.is_empty() {
                return Err(inv(NEED_PASSWORD));
            }
            cr.decrypt(prot, password)
                .map_err(|_| inv("mot de passe maître mRemoteNG incorrect"))?;
            key = password;
        }
    }
    let full = root.attribute("FullFileEncryption").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let inner_src = if full {
        let inner = cr
            .decrypt(root.text().unwrap_or(""), key)
            .map_err(|_| inv("contenu chiffré du fichier mRemoteNG illisible"))?;
        Some(format!("<r>{inner}</r>"))
    } else {
        None
    };
    let inner_doc = inner_src.as_deref().map(xml).transpose()?;
    let list = inner_doc.as_ref().map_or(root, |d| d.root_element());
    let mut cx = MrngCtx {
        cr,
        key,
        p: ImportPlan::default(),
        creds: Creds::default(),
        seen: HashSet::new(),
        failed: 0,
    };
    mrng_walk(&mut cx, list, &[], &Inherited::default());
    if cx.failed > 0 {
        cx.p.warnings.push(format!(
            "{} mot(s) de passe n'ont pas pu être déchiffrés : à ressaisir dans le coffre.",
            cx.failed
        ));
    }
    Ok(cx.p)
}

// ---------- PuTTY (.reg) ----------

fn unescape_putty(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reg_string(s: &str) -> Option<String> {
    let s = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        out.push(if c == '\\' { it.next().unwrap_or('\\') } else { c });
    }
    Some(out)
}

fn putty(data: &[u8]) -> Result<ImportPlan> {
    const KEY: &str = "\\software\\simontatham\\putty\\sessions\\";
    let src = text(data).replace("\r\n", "\n");
    let head = src.trim_start();
    if !head.starts_with("Windows Registry Editor") && !head.starts_with("REGEDIT4") {
        return Err(inv("ce fichier n'est pas un export du registre Windows (.reg)"));
    }
    let mut sessions: Vec<(String, HashMap<String, String>)> = vec![];
    let mut cur: Option<usize> = None;
    let mut pending = String::new();
    for line in src.split('\n') {
        let mut line = line.trim().to_string();
        if !pending.is_empty() {
            line = std::mem::take(&mut pending) + &line;
        }
        if line.ends_with('\\') && !line.starts_with('[') {
            pending = line.trim_end_matches('\\').to_string();
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let k = &line[1..line.len() - 1];
            cur = None;
            if let Some(i) = k.to_lowercase().find(KEY).filter(|_| !k.starts_with('-')) {
                let name = &k[i + KEY.len()..];
                if !name.is_empty() && !name.contains('\\') {
                    sessions.push((unescape_putty(name), HashMap::new()));
                    cur = Some(sessions.len() - 1);
                }
            }
            continue;
        }
        let (Some(c), true) = (cur, line.starts_with('"')) else { continue };
        let Some(eq) = line.find("\"=") else { continue };
        let Some(k) = reg_string(&line[..=eq]) else { continue };
        let v = &line[eq + 2..];
        if let Some(s) = reg_string(v) {
            sessions[c].1.insert(k.to_lowercase(), s);
        } else if let Some(h) = v.to_lowercase().strip_prefix("dword:") {
            if let Ok(n) = u32::from_str_radix(h, 16) {
                sessions[c].1.insert(k.to_lowercase(), n.to_string());
            }
        }
    }
    if sessions.is_empty() {
        return Err(inv(
            "aucune session PuTTY trouvée (clé HKEY_CURRENT_USER\\Software\\SimonTatham\\PuTTY\\Sessions attendue)",
        ));
    }
    let mut p = ImportPlan::default();
    for (name, v) in sessions {
        let get = |k: &str| v.get(k).map(|s| s.trim().to_string()).unwrap_or_default();
        let mut host = get("hostname");
        if name == "Default Settings" && host.is_empty() {
            continue;
        }
        let proto = first(&[&get("protocol"), "ssh"]);
        let skip = |r: &str| ImportSkipped {
            name: name.clone(),
            kind: proto.clone(),
            reason: r.into(),
        };
        if !proto.eq_ignore_ascii_case("ssh") || host.is_empty() {
            p.skipped.push(skip(if host.is_empty() && proto.eq_ignore_ascii_case("ssh") {
                "hôte absent"
            } else {
                "protocole non pris en charge"
            }));
            continue;
        }
        let mut user = get("username");
        if let Some(at) = host.rfind('@').filter(|&i| i > 0) {
            if user.is_empty() {
                user = host[..at].to_string();
            }
            host = host[at + 1..].to_string();
        }
        let mut notes = vec![];
        if !get("publickeyfile").is_empty() {
            notes.push(format!("Clé privée PuTTY référencée (non importée) : {}", get("publickeyfile")));
        }
        if !get("detachedcertificate").is_empty() {
            notes.push(format!("Certificat SSH référencé (non importé) : {}", get("detachedcertificate")));
        }
        p.entries.push(ImportEntry {
            name: name.clone(),
            kind: "ssh".into(),
            host,
            port: default_port("ssh", get("portnumber").parse().unwrap_or(0)),
            username: user,
            notes: notes.join("\n"),
            rdm_type: "PuTTY".into(),
            ..Default::default()
        });
    }
    if p.entries.iter().any(|e| !e.notes.is_empty()) {
        p.warnings.push(
            "Des sessions référencent une clé privée (.ppk) : importez-la dans le coffre puis liez-la (voir les notes des entrées).".into(),
        );
    }
    Ok(p)
}

// ---------- Generic CSV ----------

const CSV_SYNONYMS: &[(&str, &str)] = &[
    ("nom", "name"),
    ("name", "name"),
    ("title", "name"),
    ("titre", "name"),
    ("label", "name"),
    ("entree", "name"),
    ("session", "name"),
    ("protocole", "kind"),
    ("protocol", "kind"),
    ("type", "kind"),
    ("kind", "kind"),
    ("hote", "host"),
    ("host", "host"),
    ("hostname", "host"),
    ("serveur", "host"),
    ("server", "host"),
    ("adresse", "host"),
    ("address", "host"),
    ("ip", "host"),
    ("computer", "host"),
    ("ordinateur", "host"),
    ("machine", "host"),
    ("port", "port"),
    ("utilisateur", "username"),
    ("user", "username"),
    ("username", "username"),
    ("login", "username"),
    ("compte", "username"),
    ("account", "username"),
    ("motdepasse", "password"),
    ("password", "password"),
    ("pass", "password"),
    ("pwd", "password"),
    ("secret", "password"),
    ("domaine", "domain"),
    ("domain", "domain"),
    ("dossier", "folder"),
    ("folder", "folder"),
    ("groupe", "folder"),
    ("group", "folder"),
    ("chemin", "folder"),
    ("path", "folder"),
    ("notes", "notes"),
    ("note", "notes"),
    ("description", "notes"),
    ("descr", "notes"),
    ("commentaire", "notes"),
    ("comment", "notes"),
    ("url", "url"),
    ("uri", "url"),
    ("lien", "url"),
    ("link", "url"),
];
const MAX_CSV_ROWS: usize = 50_000;

fn synonym(h: &str) -> &'static str {
    let n: String = h
        .trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            'é' | 'è' | 'ê' => Some('e'),
            'ô' => Some('o'),
            'î' => Some('i'),
            'à' => Some('a'),
            ' ' | '_' | '-' | '\'' => None,
            c => Some(c),
        })
        .collect();
    CSV_SYNONYMS.iter().find(|s| s.0 == n).map_or("", |s| s.1)
}

/// Removes the apostrophe the export adds to neutralise spreadsheet formulas.
fn unformula(s: &str) -> String {
    match s.as_bytes() {
        [b'\'', c, ..] if b"=+-@\t\r".contains(c) => s[1..].to_string(),
        _ => s.to_string(),
    }
}

fn csv_rows(s: &str, sep: char) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut f, mut quoted) = (vec![], vec![], String::new(), false);
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if quoted {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    f.push('"');
                    it.next();
                } else {
                    quoted = false;
                }
            } else {
                f.push(c);
            }
        } else if c == '"' && f.trim().is_empty() {
            quoted = true;
            f.clear();
        } else if c == sep {
            row.push(std::mem::take(&mut f));
        } else if c == '\n' {
            row.push(std::mem::take(&mut f));
            rows.push(std::mem::take(&mut row));
        } else if c != '\r' {
            f.push(c);
        }
    }
    if !f.is_empty() || !row.is_empty() {
        row.push(f);
        rows.push(row);
    }
    rows
}

fn csv(data: &[u8], opt: &ImportOptions) -> Result<ImportPlan> {
    let src = text(data);
    let line = src.lines().next().unwrap_or("");
    let mut sep = [';', ',', '\t', '|']
        .into_iter()
        .rev()
        .max_by_key(|c| line.matches(*c).count())
        .unwrap_or(',');
    match opt.separator.as_str() {
        "" => {}
        "\\t" | "tab" => sep = '\t',
        s => sep = s.chars().next().unwrap_or(','),
    }
    let mut rows: Vec<Vec<String>> = csv_rows(&src, sep)
        .into_iter()
        .map(|r| r.iter().map(|c| unformula(c.trim())).collect::<Vec<_>>())
        .filter(|r| r.iter().any(|c| !c.is_empty()))
        .collect();
    if rows.is_empty() {
        return Err(inv("fichier CSV vide"));
    }
    if rows.len() > MAX_CSV_ROWS {
        return Err(inv(format!("CSV trop long ({MAX_CSV_ROWS} lignes maximum)")));
    }
    let ncol = rows.iter().map(Vec::len).max().unwrap_or(0);
    let known = rows[0].iter().filter(|c| !synonym(c).is_empty()).count();
    let header = match opt.header.as_str() {
        "yes" => true,
        "no" => false,
        _ => known >= 2 || (ncol == 1 && known == 1),
    };
    let mut t = ImportTable {
        separator: sep.to_string(),
        header,
        columns: (1..=ncol).map(|i| format!("Colonne {i}")).collect(),
        mapping: vec![String::new(); ncol],
        sample: vec![],
    };
    let mut used = HashSet::new();
    if header {
        for (i, c) in rows[0].iter().enumerate() {
            if !c.is_empty() {
                t.columns[i] = c.clone();
            }
            let f = synonym(c);
            if !f.is_empty() && used.insert(f) {
                t.mapping[i] = f.into();
            }
        }
        rows.remove(0);
    } else if ncol >= 2 {
        t.mapping[0] = "name".into();
        t.mapping[1] = "host".into();
    }
    if let Some(m) = &opt.mapping {
        for (i, slot) in t.mapping.iter_mut().enumerate() {
            *slot = m.get(i).filter(|f| CSV_FIELDS.contains(&f.as_str())).cloned().unwrap_or_default();
        }
    }
    t.sample = rows
        .iter()
        .take(5)
        .map(|r| {
            (0..ncol)
                .map(|j| match r.get(j) {
                    Some(v) if t.mapping[j] == "password" && !v.is_empty() => "••••••".to_string(),
                    v => v.cloned().unwrap_or_default(),
                })
                .collect()
        })
        .collect();
    let mut p = ImportPlan::default();
    let (mut creds, mut seen, mut guessed) = (Creds::default(), HashSet::new(), 0);
    for (n, r) in rows.iter().enumerate() {
        let get = |f: &str| {
            t.mapping
                .iter()
                .position(|m| m == f)
                .and_then(|j| r.get(j))
                .cloned()
                .unwrap_or_default()
        };
        let mut host = get("host");
        let mut port: u16 = 0;
        if let Ok(v) = get("port").parse() {
            port = v;
        } else if let (h, p @ 1..) = split_host_port(&host) {
            host = h;
            port = p;
        }
        let url = get("url");
        let name = first(&[&get("name"), &host, &url, &format!("Ligne {}", n + 1)]);
        let proto = get("kind");
        let mut kind = kind_for(&proto);
        if proto.is_empty() {
            kind = match kind_by_port(port) {
                "" if !url.is_empty() && host.is_empty() => "web",
                "" => "ssh",
                k => k,
            };
            guessed += 1;
        } else if kind.is_empty() {
            p.skipped.push(ImportSkipped {
                name,
                kind: proto,
                reason: "protocole non pris en charge".into(),
            });
            continue;
        }
        let mut e = ImportEntry {
            name: name.clone(),
            kind: kind.into(),
            host: host.clone(),
            url,
            notes: get("notes"),
            rdm_type: "CSV".into(),
            ..Default::default()
        };
        if kind == "web" {
            if e.url.is_empty() && !host.is_empty() {
                e.url = format!("https://{host}");
            }
            e.host.clear();
            if e.url.is_empty() {
                p.skipped.push(ImportSkipped {
                    name,
                    kind: proto,
                    reason: "URL absente".into(),
                });
                continue;
            }
        } else {
            if host.is_empty() {
                p.skipped.push(ImportSkipped {
                    name,
                    kind: proto,
                    reason: "hôte absent".into(),
                });
                continue;
            }
            e.port = default_port(kind, port);
        }
        e.path = split_folder(&get("folder"));
        add_folder(&mut p, &mut seen, &e.path.clone());
        let (user, domain) = (get("username"), get("domain"));
        if let Some((r, cname)) = creds.add(&mut p, &user, &domain, &get("password")) {
            e.credential_ref = r;
            e.credential = cname;
        } else {
            e.username = if !domain.is_empty() && !user.is_empty() {
                format!("{domain}\\{user}")
            } else {
                user
            };
        }
        p.entries.push(e);
    }
    if guessed > 0 {
        p.warnings
            .push(format!("{guessed} ligne(s) sans protocole : déduit du port (SSH par défaut)."));
    }
    p.table = Some(t);
    Ok(p)
}

// ---------- Password managers ----------

#[derive(Default)]
struct PmItem {
    name: String,
    user: String,
    password: String,
    notes: String,
    totp: String,
    private_key: String,
    urls: Vec<String>,
    path: Vec<String>,
}

fn add_item(p: &mut ImportPlan, it: PmItem, link: bool, bad_totp: &mut usize) {
    let name = first(&[&it.name, &it.user, "Sans nom"]);
    let r = format!("pm-{}", p.credentials.len() + 1);
    let mut notes = it.notes.clone();
    if !it.urls.is_empty() {
        notes = format!("{notes}\n\nURL : {}", it.urls.join("\nURL : ")).trim().to_string();
    }
    let totp = clean_totp(&it.totp);
    if !it.totp.is_empty() && totp.is_empty() {
        *bad_totp += 1;
    }
    p.credentials.push(ImportCredential {
        source_id: r.clone(),
        name: name.clone(),
        username: it.user.clone(),
        has_password: !it.password.is_empty(),
        password: it.password,
        has_private_key: !it.private_key.is_empty(),
        private_key: it.private_key,
        notes,
        has_totp: !totp.is_empty(),
        totp,
        path: it.path.clone(),
        grouped: true,
        ..Default::default()
    });
    if !link {
        return;
    }
    if let Some((kind, host, port, user)) = it.urls.iter().find_map(|u| target(u)) {
        p.entries.push(ImportEntry {
            name: name.clone(),
            kind: kind.into(),
            host,
            port: default_port(kind, port),
            username: user,
            path: it.path,
            credential_ref: r,
            credential: name,
            rdm_type: "Lien".into(),
            ..Default::default()
        });
    }
}

fn base32(raw: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut out, mut buf, mut bits) = (String::new(), 0u32, 0);
    for &b in raw {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(A[((buf >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(A[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// TOTP fields of KeePass 2.47+, KeePassXC and the TrayTOTP plugin.
fn keepass_totp(s: &HashMap<String, String>) -> String {
    let g = |k: &str| s.get(k).map(String::as_str).unwrap_or("");
    let direct = first(&[g("otp"), g("TOTP Seed")]);
    if !direct.is_empty() {
        return direct;
    }
    let mut secret = g("TimeOtp-Secret-Base32").replace(' ', "");
    if secret.is_empty() {
        use base64::Engine;
        let raw: Vec<u8> = if !g("TimeOtp-Secret-Hex").is_empty() {
            let h = g("TimeOtp-Secret-Hex").replace(' ', "");
            (0..h.len() / 2)
                .filter_map(|i| u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok())
                .collect()
        } else if !g("TimeOtp-Secret-Base64").is_empty() {
            base64::engine::general_purpose::STANDARD
                .decode(g("TimeOtp-Secret-Base64"))
                .unwrap_or_default()
        } else {
            g("TimeOtp-Secret").as_bytes().to_vec()
        };
        if raw.is_empty() {
            return String::new();
        }
        secret = base32(&raw);
    }
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    if !g("TimeOtp-Algorithm").is_empty() {
        let a = g("TimeOtp-Algorithm").replace('-', "").to_uppercase();
        q.append_pair("algorithm", a.trim_start_matches("HMAC"));
    }
    if !g("TimeOtp-Length").is_empty() {
        q.append_pair("digits", g("TimeOtp-Length"));
    }
    if !g("TimeOtp-Period").is_empty() {
        q.append_pair("period", g("TimeOtp-Period"));
    }
    q.append_pair("secret", &secret);
    format!("otpauth://totp/KeePass?{}", q.finish())
}

fn keepass(data: &[u8], link: bool) -> Result<ImportPlan> {
    let src = text(data);
    let doc = xml(&src)?;
    let root = doc.root_element();
    let Some(top) = elems(root, "Root")
        .next()
        .filter(|_| root.tag_name().name().eq_ignore_ascii_case("KeePassFile"))
    else {
        return Err(inv("ce fichier n'est pas un export XML KeePass 2 (racine <KeePassFile> attendue)"));
    };
    let bin = elems(root, "Meta")
        .next()
        .map(|m| child_text(m, "RecycleBinUUID"))
        .unwrap_or_default();
    let mut p = ImportPlan::default();
    let (mut protected, mut bad_totp) = (0, 0);
    fn walk(g: roxmltree::Node, path: &[String], bin: &str, link: bool, p: &mut ImportPlan, protected: &mut usize, bad: &mut usize) {
        for c in g.children().filter(|c| c.is_element()) {
            match c.tag_name().name() {
                "Group" => {
                    let u = child_text(c, "UUID");
                    if !u.is_empty() && u == bin {
                        continue;
                    }
                    let mut sub = path.to_vec();
                    sub.push(first(&[&child_text(c, "Name"), "Groupe"]));
                    walk(c, &sub, bin, link, p, protected, bad);
                }
                "Entry" => {
                    let mut s = HashMap::new();
                    for f in elems(c, "String") {
                        let Some(v) = elems(f, "Value").next() else { continue };
                        if v.attribute("Protected").is_some_and(|x| x.eq_ignore_ascii_case("true")) {
                            *protected += 1;
                            continue;
                        }
                        s.insert(child_text(f, "Key"), v.text().unwrap_or("").trim().to_string());
                    }
                    let g = |k: &str| s.get(k).cloned().unwrap_or_default();
                    let it = PmItem {
                        name: g("Title"),
                        user: g("UserName"),
                        password: g("Password"),
                        notes: g("Notes"),
                        urls: Some(g("URL")).filter(|u| !u.is_empty()).into_iter().collect(),
                        totp: keepass_totp(&s),
                        path: path.to_vec(),
                        ..Default::default()
                    };
                    add_item(p, it, link, bad);
                }
                _ => {}
            }
        }
    }
    for g in elems(top, "Group") {
        walk(g, &[], &bin, link, &mut p, &mut protected, &mut bad_totp); // the root group carries the database name
    }
    if protected > 0 {
        p.warnings.push(format!(
            "{protected} valeur(s) protégées illisibles : exportez depuis KeePass (Fichier → Exporter → KeePass XML 2.x), pas le XML interne."
        ));
    }
    if bad_totp > 0 {
        p.warnings.push(format!("{bad_totp} secret(s) TOTP non reconnus ignorés."));
    }
    Ok(p)
}

fn bitwarden(data: &[u8], link: bool) -> Result<ImportPlan> {
    use serde_json::Value;
    let x: Value = serde_json::from_str(&text(data)).map_err(|e| inv(format!("JSON invalide : {e}")))?;
    if x["encrypted"].as_bool() == Some(true) {
        return Err(inv("export Bitwarden chiffré : exportez au format « .json » non chiffré"));
    }
    let Some(items) = x["items"].as_array() else {
        return Err(inv("ce fichier n'est pas un export JSON Bitwarden (champ « items » attendu)"));
    };
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut names = HashMap::new();
    for f in x["folders"].as_array().into_iter().chain(x["collections"].as_array()).flatten() {
        names.insert(s(&f["id"]), s(&f["name"]));
    }
    let mut p = ImportPlan::default();
    let (mut bad_totp, mut hidden) = (0, 0);
    for it in items {
        let mut folder = names.get(&s(&it["folderId"])).cloned().unwrap_or_default();
        if folder.is_empty() {
            if let Some(c) = it["collectionIds"].as_array().and_then(|a| a.first()) {
                folder = names.get(&s(c)).cloned().unwrap_or_default();
            }
        }
        let mut item = PmItem {
            name: s(&it["name"]),
            notes: s(&it["notes"]),
            path: split_folder(&folder),
            ..Default::default()
        };
        match (
            it["type"].as_i64(),
            it.get("login").filter(|l| l.is_object()),
            it.get("sshKey").filter(|k| k.is_object()),
        ) {
            (Some(1), Some(l), _) => {
                item.user = s(&l["username"]);
                item.password = s(&l["password"]);
                item.totp = s(&l["totp"]);
                item.urls = l["uris"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|u| s(&u["uri"]))
                    .filter(|u| !u.is_empty())
                    .collect();
            }
            (Some(5), _, Some(k)) => item.private_key = s(&k["privateKey"]),
            (t, _, _) => {
                let kind = match t {
                    Some(2) => "note sécurisée",
                    Some(3) => "carte bancaire",
                    Some(4) => "identité",
                    _ => "élément",
                };
                p.skipped.push(ImportSkipped {
                    name: item.name,
                    kind: kind.into(),
                    reason: "type non importé".into(),
                });
                continue;
            }
        }
        let mut extra = vec![];
        for f in it["fields"].as_array().into_iter().flatten() {
            if f["type"].as_i64() == Some(1) {
                hidden += 1; // hidden field: never copied in clear into the notes
                continue;
            }
            extra.push(format!("{} : {}", s(&f["name"]), s(&f["value"])));
        }
        if !extra.is_empty() {
            item.notes = format!("{}\n\n{}", item.notes, extra.join("\n")).trim().to_string();
        }
        add_item(&mut p, item, link, &mut bad_totp);
    }
    if hidden > 0 {
        p.warnings
            .push(format!("{hidden} champ(s) personnalisé(s) masqué(s) non importé(s)."));
    }
    if bad_totp > 0 {
        p.warnings.push(format!("{bad_totp} secret(s) TOTP non reconnus ignorés."));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(format: &str, file: &str, f: impl FnOnce(&mut ImportOptions)) -> Result<ImportPlan> {
        let data = std::fs::read(format!("{}/tests/data/imports/{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let mut opt = ImportOptions {
            format: format.into(),
            ..Default::default()
        };
        f(&mut opt);
        parse(&data, &opt)
    }

    fn entry<'a>(p: &'a ImportPlan, name: &str) -> &'a ImportEntry {
        p.entries
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("entrée {name} absente"))
    }

    fn cred<'a>(p: &'a ImportPlan, r: &str) -> &'a ImportCredential {
        p.credentials
            .iter()
            .find(|c| c.source_id == r || c.name == r)
            .unwrap_or_else(|| panic!("identifiant {r} absent"))
    }

    fn check_mremoteng(p: &ImportPlan) {
        assert_eq!(
            (p.entries.len(), p.skipped.len(), p.folders.len(), p.credentials.len()),
            (4, 1, 2, 2)
        );
        let ad = entry(p, "srv-lab-ad");
        let c = cred(p, &ad.credential_ref);
        assert_eq!(
            (ad.kind.as_str(), ad.port, c.password.as_str(), c.domain.as_str()),
            ("rdp", 3389, "Rdp-Synth-08", "LAB")
        );
        let web = entry(p, "srv-lab-web");
        let c = cred(p, &web.credential_ref);
        assert_eq!((web.port, c.username.as_str(), c.password.as_str()), (2222, "ops", "Ops-Synth-07"));
        let v = entry(p, "srv-lab-vnc");
        assert_eq!(
            (v.kind.as_str(), v.port, v.username.as_str(), v.path.join("/")),
            ("vnc", 5901, "viewer", "Labo/Linux".into())
        );
        assert_eq!(entry(p, "Portail").url, "https://portail.example.com:8443");
    }

    #[test]
    fn mremoteng_default_key_and_master_password() {
        check_mremoteng(&load("mremoteng", "confCons.xml", |_| {}).unwrap());
        let err = load("mremoteng", "confCons-protege.xml", |_| {}).unwrap_err().to_string();
        assert!(err.contains("mot de passe maître"), "{err}");
        assert!(load("mremoteng", "confCons-protege.xml", |o| o.password = "faux".into()).is_err());
        let password = "Maitre-Synth-09"; // gitleaks:allow
        check_mremoteng(&load("mremoteng", "confCons-protege.xml", |o| o.password = password.into()).unwrap());
    }

    #[test]
    fn putty_sessions() {
        let p = load("putty", "putty.reg", |_| {}).unwrap();
        assert_eq!((p.entries.len(), p.skipped.len(), p.warnings.len()), (2, 1, 1));
        let e = entry(&p, "srv-lab-web (prod)");
        assert_eq!((e.host.as_str(), e.port, e.username.as_str()), ("203.0.113.40", 22, "deploy"));
        assert!(e.notes.contains("C:\\Cles\\lab.ppk"));
        let r = entry(&p, "routeur");
        assert_eq!(
            (r.host.as_str(), r.port, r.username.as_str()),
            ("srv-lab-gw.example.com", 2222, "admin")
        );
    }

    #[test]
    fn csv_detection_and_mapping() {
        let p = load("csv", "inventaire.csv", |_| {}).unwrap();
        let t = p.table.as_ref().unwrap();
        assert_eq!(
            (t.separator.as_str(), t.header, p.entries.len(), p.skipped.len()),
            (";", true, 4, 1)
        );
        assert!(!t.sample.iter().flatten().any(|v| v.contains("Synth")));
        let a = entry(&p, "srv-lab-01");
        assert_eq!(
            (a.kind.as_str(), cred(&p, &a.credential_ref).password.as_str(), a.path.join("/")),
            ("rdp", "Csv-Synth-06", "Labo/Windows".into())
        );
        let b = entry(&p, "srv-lab-02");
        assert_eq!(
            (b.port, b.notes.as_str(), b.username.as_str()),
            (2222, "Note ; avec séparateur", "root")
        );
        assert_eq!((entry(&p, "srv-lab-03").kind.as_str(), entry(&p, "srv-lab-03").port), ("vnc", 5901));
        let p = load("csv", "inventaire.csv", |o| {
            o.mapping = Some(["host", "kind", "name", "port"].map(String::from).to_vec())
        })
        .unwrap();
        assert_eq!(p.entries[0].name, "203.0.113.30");
    }

    #[test]
    fn keepass_credentials_and_links() {
        let p = load("keepass", "keepass.xml", |_| {}).unwrap();
        assert_eq!((p.credentials.len(), p.entries.len()), (3, 0));
        let m = cred(&p, "Messagerie labo");
        assert!(
            m.password == "Mail-Synth-01" && m.has_totp && m.grouped && m.path.is_empty() && m.notes.contains("https://mail.example.com")
        );
        assert_eq!(cred(&p, "srv-lab-web").path, vec!["Serveurs".to_string()]);
        let p = load("keepass", "keepass.xml", |o| o.link = true).unwrap();
        assert_eq!(p.entries.len(), 2);
        let e = entry(&p, "srv-lab-web");
        assert_eq!((e.kind.as_str(), e.host.as_str(), e.port), ("ssh", "203.0.113.10", 2222));
        let e = entry(&p, "srv-lab-ad");
        assert_eq!((e.kind.as_str(), e.host.as_str(), e.port), ("rdp", "203.0.113.11", 3389));
    }

    #[test]
    fn bitwarden_items() {
        let p = load("bitwarden", "bitwarden.json", |o| o.link = true).unwrap();
        assert_eq!((p.credentials.len(), p.skipped.len(), p.entries.len()), (3, 2, 1));
        let db = cred(&p, "srv-lab-db");
        assert!(db.password == "Db-Synth-04" && db.has_totp && db.path.join("/") == "Labo/Serveurs");
        assert!(db.notes.contains("recette") && !db.notes.contains("1234"));
        assert!(cred(&p, "Clé de déploiement").has_private_key);
        let enc = ImportOptions {
            format: "bitwarden".into(),
            ..Default::default()
        };
        assert!(parse(br#"{"encrypted":true,"items":[]}"#, &enc).is_err());
    }

    #[test]
    fn rejects_dtd_and_unknown_format() {
        let opt = ImportOptions {
            format: "keepass".into(),
            ..Default::default()
        };
        let xxe = br#"<?xml version="1.0"?><!DOCTYPE r [<!ENTITY x SYSTEM "file:///etc/passwd">]><KeePassFile><Root/></KeePassFile>"#;
        assert!(parse(xxe, &opt).is_err());
        assert!(parse(
            b"x",
            &ImportOptions {
                format: "inconnu".into(),
                ..Default::default()
            }
        )
        .is_err());
    }

    #[test]
    fn apply_and_export_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let src = crate::LocalSource::create(&dir.path().join("i.rdb"), "mot de passe maître").unwrap();
        let data = std::fs::read(format!("{}/tests/data/imports/keepass.xml", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let opt = ImportOptions {
            format: "keepass".into(),
            link: true,
            ..Default::default()
        };
        let res = crate::rdmimport::apply(&src, &parse(&data, &opt).unwrap(), &opt).unwrap();
        assert_eq!((res.entries, res.credentials), (2, 3));
        use crate::source::DataSource;
        let creds = src.credentials().unwrap();
        assert!(creds
            .iter()
            .any(|c| c.name == "Import KeePass / Serveurs / srv-lab-web" && c.has_totp));
        let plain = String::from_utf8(crate::inventory::export(&src, "csv", false).unwrap()).unwrap();
        assert!(plain.contains("srv-lab-ad") && !plain.contains("Synth"));
        let full = String::from_utf8(crate::inventory::export(&src, "csv", true).unwrap()).unwrap();
        assert!(full.contains("Rdp-Synth-03"));
        let json = String::from_utf8(crate::inventory::export(&src, "json", false).unwrap()).unwrap();
        assert!(json.contains("\"includesSecrets\": false") && !json.contains("Synth"));
        let again = parse(
            full.as_bytes(),
            &ImportOptions {
                format: "csv".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(again.entries.len(), 2);
    }
}
