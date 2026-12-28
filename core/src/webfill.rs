//! Web tabs of the desktop client, without any Windows code: entry address and
//! options, origin checks, certificate pinning and credential filling.
//!
//! Filling rules: only in a document whose origin (scheme, host, port) is the
//! one of the entry, never in a frame of another origin. The scripts run in an
//! isolated world (DevTools protocol), out of reach of the scripts of the
//! page: the first one returns a handle to the fields it found and holds no
//! secret, the second one is called on this handle, so in the same document,
//! with the password as an argument, and checks the origin once more.

use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

type Settings = Map<String, Value>;

/// Where a web entry opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenIn {
    /// Global choice of the Options window.
    #[default]
    Default,
    Tab,
    Browser,
}

impl OpenIn {
    pub const ALL: [OpenIn; 3] = [OpenIn::Default, OpenIn::Tab, OpenIn::Browser];

    pub fn key(self) -> &'static str {
        match self {
            OpenIn::Default => "",
            OpenIn::Tab => "tab",
            OpenIn::Browser => "browser",
        }
    }

    pub fn from_key(k: &str) -> OpenIn {
        Self::ALL.into_iter().find(|o| o.key() == k).unwrap_or_default()
    }

    /// Tab unless the entry, then the Options, ask for the browser.
    pub fn or(self, global: OpenIn) -> OpenIn {
        match (self, global) {
            (OpenIn::Default, OpenIn::Default) => OpenIn::Tab,
            (OpenIn::Default, g) => g,
            (o, _) => o,
        }
    }
}

/// Shown when a tab was asked for on a computer without the WebView2 runtime.
pub const NO_RUNTIME: &str = "Microsoft Edge WebView2 n'est pas installé sur ce poste : page ouverte dans le navigateur. \
     Installez « WebView2 Runtime » (Microsoft) pour l'ouvrir dans un onglet.";

/// Settings of a web entry. `ignoreCert` is shared with the RDP entries, the
/// other keys are only used by the desktop client.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WebOptions {
    pub open: OpenIn,
    /// Fill the login form as soon as it appears.
    pub auto_fill: bool,
    /// CSS selectors of the fields (empty: automatic detection).
    pub user_selector: String,
    pub password_selector: String,
    /// Private session: nothing kept once the tabs are closed.
    pub private: bool,
    pub ignore_cert: Option<bool>,
    /// SHA-256 of the certificate accepted for the entry.
    pub cert_sha256: String,
}

fn text<'a>(s: &'a Settings, k: &str) -> &'a str {
    s.get(k).and_then(Value::as_str).unwrap_or("")
}

fn flag(s: &Settings, k: &str) -> bool {
    s.get(k).and_then(Value::as_bool).unwrap_or(false)
}

fn put(s: &mut Settings, k: &str, v: Value) {
    if v == Value::Bool(false) || v == "" {
        s.remove(k);
    } else {
        s.insert(k.into(), v);
    }
}

impl WebOptions {
    pub fn from_settings(s: &Settings) -> Self {
        WebOptions {
            open: OpenIn::from_key(text(s, "webOpen")),
            auto_fill: flag(s, "webAutoFill"),
            user_selector: text(s, "webUserSelector").into(),
            password_selector: text(s, "webPasswordSelector").into(),
            private: flag(s, "webPrivate"),
            ignore_cert: s.get("ignoreCert").and_then(Value::as_bool),
            cert_sha256: text(s, "certSha256").into(),
        }
    }

    pub fn apply(&self, s: &mut Settings) {
        put(s, "webOpen", self.open.key().into());
        put(s, "webAutoFill", self.auto_fill.into());
        put(s, "webUserSelector", self.user_selector.trim().into());
        put(s, "webPasswordSelector", self.password_selector.trim().into());
        put(s, "webPrivate", self.private.into());
        match self.ignore_cert {
            Some(v) => s.insert("ignoreCert".into(), v.into()),
            None => s.remove("ignoreCert"),
        };
        put(s, "certSha256", self.cert_sha256.as_str().into());
    }

    pub fn validate(&self) -> Result<(), String> {
        for (what, v) in [
            ("Sélecteur du champ utilisateur", &self.user_selector),
            ("Sélecteur du champ mot de passe", &self.password_selector),
        ] {
            if v.len() > 500 || v.chars().any(char::is_control) {
                return Err(format!("{what} : 500 caractères au plus, sur une seule ligne."));
            }
        }
        Ok(())
    }
}

/// Address opened by a web entry; only http and https.
pub fn entry_url(url: &str, host: &str, port: u16) -> Result<String, String> {
    let raw = if url.trim().is_empty() {
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        format!("https://{host}:{port}")
    } else {
        url.trim().to_string()
    };
    match url::Url::parse(&raw) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host().is_some() => Ok(u.into()),
        _ => Err("seules les adresses http(s) peuvent être ouvertes".into()),
    }
}

/// Origin (scheme, host, port) as written by `self.origin` in a page; `None`
/// for anything but http and https.
pub fn origin(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    (matches!(u.scheme(), "http" | "https") && u.host().is_some()).then(|| u.origin().ascii_serialization())
}

pub fn same_origin(a: &str, b: &str) -> bool {
    matches!((origin(a), origin(b)), (Some(a), Some(b)) if a == b)
}

pub fn host(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_lowercase)
}

/// Addresses a page may lead a web tab to (no local file, no `edge:` page).
pub fn may_navigate(url: &str) -> bool {
    let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
    matches!(scheme.as_str(), "http" | "https" | "blob" | "data") || url == "about:blank" || url.starts_with("about:srcdoc")
}

/// WebView2 profile of a data source (64 characters among those it accepts).
pub fn profile_name(source: &str) -> String {
    let id: String = source.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(56).collect();
    format!("source-{id}")
}

/// Title of the tab: the entry, then the page.
pub fn tab_title(entry: &str, page: &str) -> String {
    let page: String = page.split_whitespace().collect::<Vec<_>>().join(" ");
    if page.is_empty() || page.eq_ignore_ascii_case(entry) || page.starts_with("http://") || page.starts_with("https://") {
        return entry.into();
    }
    let short: String = page.chars().take(60).collect();
    let dots = if short.len() < page.len() { "…" } else { "" };
    format!("{entry} · {short}{dots}")
}

const ZOOMS: [f64; 17] = [
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

/// Next zoom level of Chromium in the direction of `step`.
pub fn zoom(current: f64, step: i32) -> f64 {
    let next = if step > 0 {
        ZOOMS.iter().find(|z| **z > current + 0.005)
    } else {
        ZOOMS.iter().rev().find(|z| **z < current - 0.005)
    };
    next.copied().unwrap_or(current)
}

/// User name answered to an HTTP authentication: NTLM / Negotiate accounts
/// carry their domain, Basic and Digest ones are sent as they are.
pub fn auth_user(challenge: &str, user: &str, domain: &str) -> String {
    let scheme = challenge.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    if domain.is_empty() || user.contains(['\\', '@']) || !matches!(scheme.as_str(), "ntlm" | "negotiate") {
        user.into()
    } else {
        format!("{domain}\\{user}")
    }
}

/// SHA-256 of a PEM certificate, as shown by browsers (`AB:CD:…`).
pub fn cert_sha256(pem: &str) -> Option<String> {
    let body = pem.split("-----BEGIN CERTIFICATE-----").nth(1)?.split("-----END").next()?;
    let b64: String = body.split_whitespace().collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .ok()
        .filter(|d| !d.is_empty())?;
    let hex: Vec<String> = Sha256::digest(&der).iter().map(|b| format!("{b:02X}")).collect();
    Some(hex.join(":"))
}

/// Validity date of a certificate (seconds since 1970), day only.
pub fn cert_date(unix: f64) -> String {
    use time::{macros::format_description, OffsetDateTime};
    OffsetDateTime::from_unix_timestamp(unix as i64)
        .ok()
        .and_then(|t| t.format(format_description!("[day]/[month]/[year]")).ok())
        .unwrap_or_else(|| "?".into())
}

/// What to do with a certificate Windows does not trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertChoice {
    /// The user accepted this certificate for the entry.
    Accept,
    /// The entry ignores certificates and has no known one yet: accepted,
    /// shown to the user and remembered.
    AcceptAndPin,
    /// Unknown certificate, or not the one accepted before.
    Ask,
}

/// `on_host`: the certificate is presented by the host of the entry.
pub fn cert_choice(o: &WebOptions, on_host: bool, sha256: &str) -> CertChoice {
    if !on_host || o.ignore_cert != Some(true) {
        CertChoice::Ask
    } else if o.cert_sha256.is_empty() {
        CertChoice::AcceptAndPin
    } else if o.cert_sha256.eq_ignore_ascii_case(sha256) {
        CertChoice::Accept
    } else {
        CertChoice::Ask
    }
}

/// Frames that may hold the login form, main frame first: those of the
/// expected origin whose parents all have it too (`Page.getFrameTree`).
pub fn frames(tree: &Value, expected: &str) -> Vec<String> {
    fn walk(node: &Value, expected: &str, out: &mut Vec<String>) {
        let f = &node["frame"];
        if f["securityOrigin"].as_str().and_then(origin).as_deref() != Some(expected) {
            return;
        }
        if let Some(id) = f["id"].as_str() {
            out.push(id.into());
        }
        for c in node["childFrames"].as_array().into_iter().flatten() {
            walk(c, expected, out);
        }
    }
    let mut out = Vec::new();
    walk(&tree["frameTree"], expected, &mut out);
    out.truncate(16);
    out
}

/// Finds the login fields; evaluates to a handle `{origin, user, pass, …}`.
const DETECT: &str = r##"((cfg) => {
"use strict";
const docs = [document], els = [];
for (let i = 0; i < docs.length && i < 200; i++) {
  for (const e of docs[i].querySelectorAll("*")) {
    if (e.shadowRoot) docs.push(e.shadowRoot);
    if (e instanceof HTMLInputElement) els.push(e);
  }
}
const usable = (e) => {
  if (e.disabled || e.readOnly || e.getAttribute("aria-hidden") === "true") return false;
  const r = e.getBoundingClientRect(), s = getComputedStyle(e);
  return r.width > 1 && r.height > 1 && s.visibility !== "hidden" && s.display !== "none" && s.opacity !== "0";
};
let bad = false;
const pick = (sel) => {
  if (!sel) return null;
  try {
    for (const d of docs) for (const e of d.querySelectorAll(sel)) if (e instanceof HTMLInputElement && usable(e)) return e;
  } catch (x) { bad = true; }
  return null;
};
const words = (e) => [e.name, e.id, e.placeholder, e.getAttribute("aria-label"), e.getAttribute("autocomplete"),
  ...Array.from(e.labels || [], (l) => l.textContent)].join(" ").toLowerCase();
const passes = els.filter((e) => e.type === "password" && usable(e) && !/one-time|otp|totp/.test(words(e)));
const current = passes.find((e) => e.autocomplete === "current-password");
const pass = cfg.pass ? pick(cfg.pass) : current || passes[0] || null;
const several = !cfg.pass && !current && passes.length > 1;
let user = cfg.user ? pick(cfg.user) : null;
if (!cfg.user) {
  const name = /user|login|log-in|logon|e-?mail|account|identifi|utilisateur|benutzer|usuario|compte|uname|usr/;
  const no = /search|recherche|filter|otp|token|captcha|code|domain|realm|captcha/;
  let best = 0;
  for (const e of els) {
    if (!["text", "email", "tel"].includes(e.type) || !usable(e)) continue;
    const w = words(e), auto = /(^|\s)(username|email|webauthn)(\s|$)/.test(e.autocomplete);
    if (no.test(w) && !auto) continue;
    let score = (auto ? 8 : 0) + (name.test(w) ? 4 : 0);
    if (pass) {
      if (pass.compareDocumentPosition(e) & Node.DOCUMENT_POSITION_PRECEDING) score += 1;
      if (pass.form ? pass.form === e.form : true) score += 2;
      if (pass.form && pass.form !== e.form) score = 0;
    } else if (score < 4 || e.closest("[role=search]")) continue;
    if (score >= best && score > 0) { best = score; user = e; }
  }
}
const typing = (e) => !!e && e.value !== "" && (e.getRootNode().activeElement === e);
return { origin: self.origin, user, pass, several, bad,
  userSet: !!user && typing(user), passSet: !!pass && pass.value !== "",
  custom: !!cfg.pass, realm: !!pass && els.some((e) => e.name === "realm") };
})"##;

/// Summary of the handle, returned by value.
const SUMMARY: &str = r#"function() { "use strict";
return { origin: this.origin, user: !!this.user, pass: !!this.pass, several: this.several, bad: this.bad,
  userSet: this.userSet, passSet: this.passSet, realm: this.realm }; }"#;

/// Fills the fields of the handle; `null`: leave the field alone.
const FILL: &str = r#"function(expected, user, pass) { "use strict";
if (self.origin !== expected || this.origin !== expected) return { origin: false, user: false, pass: false };
const put = (e, v) => {
  if (v === null || !e || !e.isConnected || e.ownerDocument !== document) return false;
  e.focus();
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(e, v);
  for (const t of ["input", "change"]) e.dispatchEvent(new Event(t, { bubbles: true, composed: true }));
  e.dispatchEvent(new KeyboardEvent("keyup", { bubbles: true, composed: true }));
  return e.value === v;
};
const u = put(this.user, user);
const secret = this.pass && (this.custom || this.pass.type === "password");
return { origin: true, user: u, pass: secret ? put(this.pass, pass) : false }; }"#;

/// `Runtime.evaluate` parameters of the detection, in the isolated world `context`.
pub fn detect_params(o: &WebOptions, context: i64) -> String {
    let cfg = json!({"user": o.user_selector.trim(), "pass": o.password_selector.trim()});
    json!({"expression": format!("{DETECT}({cfg})"), "contextId": context, "silent": true}).to_string()
}

/// `Runtime.callFunctionOn` parameters of the summary of `handle`.
pub fn summary_params(handle: &str) -> String {
    json!({"objectId": handle, "functionDeclaration": SUMMARY, "returnByValue": true, "silent": true}).to_string()
}

/// Fields found in a document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Found {
    pub origin: String,
    pub user: bool,
    pub pass: bool,
    /// Several password fields (change of password, sign-up): not filled
    /// automatically.
    pub several: bool,
    /// Invalid custom selector.
    pub bad_selector: bool,
    /// The user is typing a name, a password is already there.
    pub user_set: bool,
    pub pass_set: bool,
    /// Login form with a realm (Proxmox).
    pub realm: bool,
}

/// Reads the answer to [`summary_params`].
pub fn found(answer: &Value) -> Option<Found> {
    let v = &answer["result"]["value"];
    let b = |k: &str| v[k].as_bool().unwrap_or(false);
    Some(Found {
        origin: v["origin"].as_str()?.into(),
        user: b("user"),
        pass: b("pass"),
        several: b("several"),
        bad_selector: b("bad"),
        user_set: b("userSet"),
        pass_set: b("passSet"),
        realm: b("realm"),
    })
}

/// Fields already filled in the current document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Done {
    pub user: bool,
    pub pass: bool,
}

/// Fields to fill now (`has_*`: known by the vault). Automatic filling happens
/// once per document and never over something typed by the user.
pub fn plan(f: &Found, done: Done, manual: bool, has_user: bool, has_pass: bool) -> Done {
    if f.several && !manual {
        return Done::default();
    }
    Done {
        user: f.user && has_user && (manual || !done.user && !f.user_set),
        pass: f.pass && has_pass && (manual || !done.pass && !f.pass_set),
    }
}

/// `name@realm` of a Proxmox account, for forms with a separate realm field.
pub fn split_realm(user: &str) -> (&str, Option<&str>) {
    match user.rsplit_once('@') {
        Some((u, r)) if !u.is_empty() && !r.is_empty() => (u, Some(r)),
        _ => (user, None),
    }
}

/// Chooses the realm in the ExtJS form of Proxmox (its combo box ignores a
/// value typed in the DOM). Runs in the page, holds no secret; evaluates to
/// "ok", "wait" (list not loaded yet) or "no".
pub fn realm_params(realm: &str) -> String {
    let script = format!(
        r#"(() => {{ try {{
const f = window.Ext && Ext.ComponentQuery && Ext.ComponentQuery.query("field[name=realm]")[0];
if (!f) return "no";
const s = f.getStore && f.getStore();
if (s && ((s.isLoading && s.isLoading()) || s.getCount() === 0)) return "wait";
f.setValue({0});
return f.getValue() === {0} ? "ok" : "no";
}} catch (e) {{ return "no"; }} }})()"#,
        Value::from(realm)
    );
    json!({"expression": script, "returnByValue": true, "silent": true}).to_string()
}

fn push_json(out: &mut Vec<u16>, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"'.into());
    for c in s.encode_utf16() {
        if (0x20..0x7f).contains(&c) && c != u16::from(b'"') && c != u16::from(b'\\') {
            out.push(c);
        } else {
            out.extend((*b"\\u").map(u16::from));
            out.extend([12, 8, 4, 0].map(|b| u16::from(HEX[usize::from(c >> b & 15)])));
        }
    }
    out.push(b'"'.into());
}

/// `Runtime.callFunctionOn` parameters filling the fields of `handle`, as a
/// zero-terminated UTF-16 string wiped when dropped. The buffer is reserved
/// once, so no copy of the password is left behind by a reallocation.
pub fn fill_params(handle: &str, expected: &str, user: Option<&str>, pass: Option<&str>) -> Zeroizing<Vec<u16>> {
    let head =
        json!({"objectId": handle, "functionDeclaration": FILL, "returnByValue": true, "silent": true, "userGesture": true}).to_string();
    let args = [Some(expected), user, pass];
    let room: usize = args.iter().map(|a| a.map_or(4, |a| a.len() * 6 + 2) + 12).sum();
    let mut out = Zeroizing::new(Vec::with_capacity(head.len() + room + 32));
    out.extend(head[..head.len() - 1].encode_utf16());
    out.extend(",\"arguments\":[".encode_utf16());
    for (i, a) in args.iter().enumerate() {
        out.extend(if i == 0 { "{\"value\":" } else { ",{\"value\":" }.encode_utf16());
        match a {
            Some(a) => push_json(&mut out, a),
            None => out.extend("null".encode_utf16()),
        }
        out.push(b'}'.into());
    }
    out.extend("]}\0".encode_utf16());
    out
}

/// Fields filled, from the answer to [`fill_params`]; `None`: the document is
/// no longer the one of the entry.
pub fn filled(answer: &Value) -> Option<Done> {
    let v = &answer["result"]["value"];
    v["origin"].as_bool().filter(|o| *o)?;
    Some(Done {
        user: v["user"].as_bool().unwrap_or(false),
        pass: v["pass"].as_bool().unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_roundtrip_keeps_other_keys() {
        let mut s = json!({"tags": ["a"], "ignoreCert": true}).as_object().unwrap().clone();
        let mut o = WebOptions::from_settings(&s);
        assert_eq!(o.ignore_cert, Some(true));
        assert_eq!(o.open, OpenIn::Default);
        o.open = OpenIn::Browser;
        o.auto_fill = true;
        o.user_selector = " #u ".into();
        o.apply(&mut s);
        assert_eq!(
            Value::Object(s.clone()),
            json!({"tags": ["a"], "ignoreCert": true, "webOpen": "browser", "webAutoFill": true, "webUserSelector": "#u"})
        );
        WebOptions::default().apply(&mut s);
        assert_eq!(Value::Object(s), json!({"tags": ["a"]}));
        o.password_selector = "a\nb".into();
        assert!(o.validate().is_err());
    }

    #[test]
    fn where_an_entry_opens() {
        assert_eq!(OpenIn::Default.or(OpenIn::Default), OpenIn::Tab);
        assert_eq!(OpenIn::Default.or(OpenIn::Browser), OpenIn::Browser);
        assert_eq!(OpenIn::Tab.or(OpenIn::Browser), OpenIn::Tab);
        assert_eq!(OpenIn::from_key("?"), OpenIn::Default);
    }

    #[test]
    fn addresses_and_origins() {
        assert_eq!(entry_url("", "srv-lab-1", 8006).unwrap(), "https://srv-lab-1:8006/");
        assert_eq!(entry_url("", "2001:db8::1", 443).unwrap(), "https://[2001:db8::1]/");
        for bad in ["file:///c:/x", "javascript:alert(1)", "ftp://example.com", "example.com"] {
            assert!(entry_url(bad, "h", 1).is_err(), "{bad}");
        }
        assert_eq!(origin("https://Example.com:443/a?b#c").as_deref(), Some("https://example.com"));
        assert!(same_origin("https://example.com/login", "https://example.com:443"));
        for other in [
            "http://example.com",
            "https://example.com:8443",
            "https://example.com.evil.test",
            "https://www.example.com",
            "https://example.com@evil.test/",
            "about:blank",
            "null",
            "",
        ] {
            assert!(!same_origin("https://example.com", other), "{other}");
        }
        assert!(!same_origin("null", "null"));
        assert!(may_navigate("https://example.com") && may_navigate("about:blank"));
        for bad in ["file:///c:/", "edge://settings", "ms-settings:", "about:flags", "javascript:1"] {
            assert!(!may_navigate(bad), "{bad}");
        }
    }

    #[test]
    fn titles_profiles_zoom() {
        assert_eq!(tab_title("iDRAC lab", ""), "iDRAC lab");
        assert_eq!(tab_title("iDRAC lab", "  Login \n page "), "iDRAC lab · Login page");
        assert!(tab_title("x", &"é".repeat(80)).ends_with('…'));
        assert_eq!(profile_name("ab/../c d_é"), "source-abcd");
        assert!(profile_name(&"a".repeat(200)).len() <= 64);
        assert_eq!(zoom(1.0, 1), 1.1);
        assert_eq!(zoom(1.1, -1), 1.0);
        assert_eq!(zoom(5.0, 1), 5.0);
        assert_eq!(zoom(0.25, -1), 0.25);
    }

    #[test]
    fn http_authentication_user() {
        assert_eq!(auth_user("NTLM", "bob", "LAB"), "LAB\\bob");
        assert_eq!(auth_user("Negotiate", "bob@example.com", "LAB"), "bob@example.com");
        assert_eq!(auth_user("Basic realm=\"x\"", "bob", "LAB"), "bob");
        assert_eq!(auth_user("NTLM", "bob", ""), "bob");
    }

    #[test]
    fn certificates() {
        // SHA-256 of the three bytes "abc" (FIPS 180-2 vector), wrapped like a PEM file.
        let pem = "-----BEGIN CERTIFICATE-----\nYW\nJj\n-----END CERTIFICATE-----\n";
        let fp = cert_sha256(pem).unwrap();
        assert!(fp.starts_with("BA:78:16:BF:") && fp.ends_with(":15:AD") && fp.len() == 95);
        assert!(cert_sha256("nothing").is_none());
        assert_eq!(cert_date(1_767_225_600.0), "01/01/2026");
        let mut o = WebOptions::default();
        assert_eq!(cert_choice(&o, true, &fp), CertChoice::Ask);
        o.ignore_cert = Some(true);
        assert_eq!(cert_choice(&o, true, &fp), CertChoice::AcceptAndPin);
        assert_eq!(cert_choice(&o, false, &fp), CertChoice::Ask);
        o.cert_sha256 = fp.to_lowercase();
        assert_eq!(cert_choice(&o, true, &fp), CertChoice::Accept);
        assert_eq!(cert_choice(&o, true, "AA"), CertChoice::Ask);
    }

    #[test]
    fn frames_of_the_entry_only() {
        let f = |id: &str, o: &str, kids: Value| json!({"frame": {"id": id, "securityOrigin": o}, "childFrames": kids});
        let ok = "https://example.com";
        let tree = json!({"frameTree": f("main", "https://example.com", json!([
            f("same", ok, json!([])),
            f("ads", "https://evil.test", json!([f("nested", ok, json!([]))])),
            f("sandboxed", "://", json!([])),
            f("port", "https://example.com:8443", json!([])),
        ]))});
        assert_eq!(frames(&tree, ok), ["main", "same"]);
        assert!(frames(&tree, "https://evil.test").is_empty());
        assert!(frames(&json!({}), ok).is_empty());
    }

    #[test]
    fn what_gets_filled() {
        let page = |user, pass| Found {
            user,
            pass,
            ..Default::default()
        };
        let none = Done::default();
        let both = Done { user: true, pass: true };
        assert_eq!(plan(&page(true, true), none, false, true, true), both);
        assert_eq!(plan(&page(true, true), both, false, true, true), none);
        assert_eq!(plan(&page(true, true), both, true, true, true), both);
        // Two steps: the name, then the password.
        assert_eq!(plan(&page(true, false), none, false, true, true), Done { user: true, pass: false });
        assert_eq!(
            plan(&page(false, true), Done { user: true, pass: false }, false, true, true),
            Done { user: false, pass: true }
        );
        let change = Found {
            several: true,
            ..page(true, true)
        };
        assert_eq!(plan(&change, none, false, true, true), none);
        assert_eq!(plan(&change, none, true, true, true), both);
        let typed = Found {
            user_set: true,
            pass_set: true,
            ..page(true, true)
        };
        assert_eq!(plan(&typed, none, false, true, true), none);
        assert_eq!(plan(&page(true, true), none, false, true, false), Done { user: true, pass: false });
    }

    #[test]
    fn realms() {
        assert_eq!(split_realm("root@pam"), ("root", Some("pam")));
        assert_eq!(split_realm("bob@example.com@ad"), ("bob@example.com", Some("ad")));
        assert_eq!(split_realm("root"), ("root", None));
        let v: Value = serde_json::from_str(&realm_params("a\"b")).unwrap();
        assert!(v["expression"].as_str().unwrap().contains(r#"f.setValue("a\"b")"#));
    }

    #[test]
    fn fill_call_is_valid_json_and_never_moves() {
        let pass = "p\"\\\u{1}é😀</script>";
        let wide = fill_params("h.1", "https://example.com", None, Some(pass));
        assert_eq!(wide.last(), Some(&0));
        let v: Value = serde_json::from_str(&String::from_utf16(&wide[..wide.len() - 1]).unwrap()).unwrap();
        assert_eq!(
            v["arguments"],
            json!([{"value": "https://example.com"}, {"value": null}, {"value": pass}])
        );
        assert_eq!(v["objectId"], "h.1");
        // The password is an argument, not part of a script.
        assert!(!v["functionDeclaration"].as_str().unwrap().contains(pass));
        // Reserved once: a reallocation would leave a copy of the password.
        let long = "é".repeat(4000);
        let head = json!({"objectId": "h", "functionDeclaration": FILL, "returnByValue": true, "silent": true, "userGesture": true})
            .to_string()
            .len();
        let w = fill_params("h", "https://example.com", Some(&long), Some(&long));
        let room = [19, 8000, 8000].iter().map(|l| l * 6 + 2 + 12).sum::<usize>();
        assert!(w.len() <= head + room + 32);
    }

    #[test]
    fn answers() {
        let a = json!({"result": {"value": {"origin": "https://example.com", "user": true, "pass": false, "realm": true}}});
        let f = found(&a).unwrap();
        assert!(f.user && !f.pass && f.realm && !f.several);
        assert!(found(&json!({"exceptionDetails": {}})).is_none());
        assert_eq!(
            filled(&json!({"result": {"value": {"origin": true, "user": true, "pass": true}}})),
            Some(Done { user: true, pass: true })
        );
        assert_eq!(filled(&json!({"result": {"value": {"origin": false, "user": true}}})), None);
        let p: Value = serde_json::from_str(&detect_params(
            &WebOptions {
                user_selector: "input[name='a\"b']".into(),
                ..Default::default()
            },
            7,
        ))
        .unwrap();
        assert_eq!(p["contextId"], 7);
        assert!(p["expression"]
            .as_str()
            .unwrap()
            .ends_with(r#"({"pass":"","user":"input[name='a\"b']"})"#));
    }
}
