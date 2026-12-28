//! Extraits de commandes : variables, texte envoyé au terminal, raccourcis et
//! import / export JSON. La bibliothèque est celle des commandes enregistrées
//! ([`SavedCommand`]), partagée avec Relay web (même logique dans
//! `web/src/snippets.ts`).
//!
//! Variables : `{host}` `{port}` `{user}` `{name}` `{date}` `{time}` et
//! `{?Libellé}` (valeur demandée à l'envoi). Précédée de `$`, `%`, `#` ou `{`,
//! une accolade appartient au shell ou à un modèle (`${user}`,
//! `{{name}}`) : elle est laissée telle quelle.

use crate::command::SavedCommand;
use crate::termsel;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const MAX_NAME: usize = 200;
pub const MAX_CATEGORY: usize = 100;
pub const MAX_DESCRIPTION: usize = 2000;
pub const MAX_TEXT: usize = 64 << 10;

const NAMES: [&str; 6] = ["host", "port", "user", "name", "date", "time"];
/// Ce que l'on pourrait croire être une variable « mot de passe ».
const SECRETS: [&str; 8] = ["password", "pass", "pwd", "passwd", "passphrase", "secret", "mdp", "motdepasse"];

/// Valeurs d'une session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vars {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub name: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Text(&'a str),
    Var(&'a str),
    Ask(&'a str),
    /// `{password}` et semblables : jamais remplacé.
    Secret(&'a str),
}

fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let (mut start, mut from) = (0, 0);
    while let Some(open) = text[from..].find('{').map(|i| i + from) {
        from = open + 1;
        if text[..open].ends_with(['$', '%', '#', '{']) {
            continue;
        }
        let Some(close) = text[from..].find(['}', '{', '\n']).map(|i| i + from) else {
            break;
        };
        if !text[close..].starts_with('}') {
            continue;
        }
        let inner = &text[from..close];
        let piece = if NAMES.contains(&inner) {
            Piece::Var(inner)
        } else if SECRETS.contains(&inner.to_lowercase().as_str()) {
            Piece::Secret(&text[open..=close])
        } else {
            match inner.strip_prefix('?').map(str::trim) {
                Some(label) if !label.is_empty() => Piece::Ask(label),
                _ => continue,
            }
        };
        if start < open {
            out.push(Piece::Text(&text[start..open]));
        }
        out.push(piece);
        (start, from) = (close + 1, close + 1);
    }
    if start < text.len() {
        out.push(Piece::Text(&text[start..]));
    }
    out
}

/// Libellés des `{?Libellé}`, dans l'ordre, sans doublon.
pub fn questions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in pieces(text) {
        if let Piece::Ask(l) = p {
            if !out.iter().any(|o| o == l) {
                out.push(l.to_owned());
            }
        }
    }
    out
}

/// Le texte contient des variables ou des questions.
pub fn has_variables(text: &str) -> bool {
    pieces(text).iter().any(|p| matches!(p, Piece::Var(_) | Piece::Ask(_)))
}

/// La réponse se saisit en masqué (« Mot de passe », « Code PIN »…).
pub fn masked(label: &str) -> bool {
    let l = label.to_lowercase();
    [
        "mot de passe",
        "password",
        "passphrase",
        "phrase secr",
        "secret",
        "mdp",
        "token",
        "jeton",
    ]
    .iter()
    .any(|w| l.contains(w))
        || l.split(|c: char| !c.is_alphanumeric()).any(|w| w == "pin" || w == "otp")
}

/// Un nom d'entrée ou une réponse ne doit pas pouvoir valider une ligne ni
/// envoyer une séquence d'échappement.
fn inline(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// Date et heure locales : `AAAA-MM-JJ`, `HH:MM:SS`.
pub fn now() -> (String, String) {
    use time::{macros::format_description, OffsetDateTime, UtcOffset};
    let t = OffsetDateTime::now_utc();
    let t = UtcOffset::local_offset_at(t).map_or(t, |o| t.to_offset(o));
    (
        t.format(format_description!("[year]-[month]-[day]")).unwrap_or_default(),
        t.format(format_description!("[hour]:[minute]:[second]")).unwrap_or_default(),
    )
}

/// Remplace les variables ; une question sans réponse donne un texte vide.
pub fn expand(text: &str, vars: &Vars, now: &(String, String), answers: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    for p in pieces(text) {
        match p {
            Piece::Text(s) | Piece::Secret(s) => out.push_str(s),
            Piece::Var("host") => out.push_str(&inline(&vars.host)),
            Piece::Var("port") => out.push_str(&vars.port.to_string()),
            Piece::Var("user") => out.push_str(&inline(&vars.user)),
            Piece::Var("name") => out.push_str(&inline(&vars.name)),
            Piece::Var("date") => out.push_str(&now.0),
            Piece::Var(_) => out.push_str(&now.1),
            Piece::Ask(l) => out.push_str(&inline(answers.get(l).map_or("", String::as_str))),
        }
    }
    out
}

/// Octets envoyés au terminal, comme un collage ; Entrée (hors du collage
/// encadré) seulement si `enter` : les fins de ligne finales sont retirées.
pub fn payload(text: &str, enter: bool, bracketed: bool) -> Vec<u8> {
    let mut out = termsel::paste_bytes(text.trim_end_matches(['\r', '\n']), bracketed);
    if enter {
        out.push(b'\r');
    }
    out
}

/// Sans collage encadré, chaque ligne s'exécute dès son arrivée.
pub fn runs_line_by_line(text: &str, bracketed: bool) -> bool {
    !bracketed && text.trim_end_matches(['\r', '\n']).contains('\n')
}

/// Raccourci : `ctrl+shift+k`, `alt+f5`… (forme enregistrée).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: Key,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Letter(char),
    F(u8),
}

impl Shortcut {
    /// Lit une saisie (« Ctrl+Maj+K ») ou la forme enregistrée.
    pub fn parse(s: &str) -> Result<Self, String> {
        let mut r = Shortcut {
            ctrl: false,
            alt: false,
            shift: false,
            key: Key::F(0),
        };
        for part in s.split('+').map(|p| p.trim().to_lowercase()) {
            let slot = match part.as_str() {
                "ctrl" | "control" => Some(&mut r.ctrl),
                "alt" => Some(&mut r.alt),
                "shift" | "maj" => Some(&mut r.shift),
                _ => None,
            };
            if let Some(slot) = slot {
                *slot = true;
                continue;
            }
            let f = part.strip_prefix('f').and_then(|n| n.parse::<u8>().ok());
            r.key = match (f, part.as_bytes()) {
                _ if r.key != Key::F(0) => return Err("Raccourci : une seule touche, par exemple Ctrl+Maj+K.".into()),
                (Some(n @ 1..=12), _) => Key::F(n),
                (None, [c @ b'a'..=b'z']) => Key::Letter(*c as char),
                _ => return Err(format!("Raccourci : « {part} » n'est ni une lettre ni F1 à F12.")),
            };
        }
        r.check()?;
        Ok(r)
    }

    fn check(&self) -> Result<(), String> {
        if self.ctrl && self.alt {
            return Err("Raccourci : Ctrl+Alt est la touche AltGr, choisissez Ctrl+Maj ou Alt+Maj.".into());
        }
        match self.key {
            Key::F(0) => Err("Raccourci : ajoutez une lettre ou F1 à F12.".into()),
            Key::F(11) | Key::F(4) if !self.shift || self.key == Key::F(11) => {
                Err("Raccourci : F11, Ctrl+F4 et Alt+F4 sont déjà utilisés par l'application.".into())
            }
            Key::F(_) if !(self.ctrl || self.alt || self.shift) => {
                Err("Raccourci : ajoutez Ctrl, Alt ou Maj (la touche seule va à la session).".into())
            }
            Key::Letter('c' | 'v') if self.ctrl => Err("Raccourci : Ctrl+Maj+C et Ctrl+Maj+V servent à copier et coller.".into()),
            Key::Letter(_) if !(self.shift && (self.ctrl || self.alt)) => {
                Err("Raccourci : une lettre demande Ctrl+Maj ou Alt+Maj (Ctrl+lettre va à la session).".into())
            }
            _ => Ok(()),
        }
    }

    fn join(&self, shift: &str, ctrl: &str, alt: &str, upper: bool) -> String {
        let mut parts = Vec::new();
        for (on, name) in [(self.ctrl, ctrl), (self.alt, alt), (self.shift, shift)] {
            if on {
                parts.push(name.to_string());
            }
        }
        parts.push(match self.key {
            Key::Letter(c) if upper => c.to_ascii_uppercase().to_string(),
            Key::Letter(c) => c.to_string(),
            Key::F(n) if upper => format!("F{n}"),
            Key::F(n) => format!("f{n}"),
        });
        parts.join("+")
    }

    /// Forme enregistrée.
    pub fn key_text(&self) -> String {
        self.join("shift", "ctrl", "alt", false)
    }

    /// Forme affichée.
    pub fn label(&self) -> String {
        self.join("Maj", "Ctrl", "Alt", true)
    }
}

/// Forme affichée d'un raccourci enregistré ("" s'il est absent ou illisible).
pub fn shortcut_label(stored: &str) -> String {
    Shortcut::parse(stored).map(|s| s.label()).unwrap_or_default()
}

/// Extrait associé aux touches frappées.
pub fn find_shortcut(list: &[SavedCommand], pressed: Shortcut) -> Option<&SavedCommand> {
    list.iter()
        .filter(|c| !c.shortcut.is_empty())
        .find(|c| Shortcut::parse(&c.shortcut) == Ok(pressed))
}

/// Contrôle et normalise un extrait saisi ; `others` : la bibliothèque.
pub fn checked(mut c: SavedCommand, others: &[SavedCommand]) -> Result<SavedCommand, String> {
    c.name = c.name.trim().to_owned();
    c.category = c.category.trim().to_owned();
    c.description = c.description.trim().to_owned();
    c.command = c.command.replace("\r\n", "\n");
    if c.name.is_empty() || c.command.trim().is_empty() {
        return Err("Le nom et le texte sont obligatoires.".into());
    }
    for (what, value, max) in [
        ("nom", &c.name, MAX_NAME),
        ("catégorie", &c.category, MAX_CATEGORY),
        ("description", &c.description, MAX_DESCRIPTION),
    ] {
        if value.chars().count() > max {
            return Err(format!("Trop long ({what}) : {max} caractères au plus."));
        }
    }
    if c.command.len() > MAX_TEXT {
        return Err("Texte trop long : 64 Kio au plus.".into());
    }
    if let Some(Piece::Secret(v)) = pieces(&c.command).into_iter().find(|p| matches!(p, Piece::Secret(_))) {
        return Err(format!(
            "{v} n'est pas une variable : Relay n'envoie jamais un mot de passe enregistré. Utilisez {{?Mot de passe}} pour le saisir à l'envoi."
        ));
    }
    if !c.shortcut.trim().is_empty() {
        let s = Shortcut::parse(&c.shortcut)?;
        if let Some(o) = find_shortcut(others, s).filter(|o| o.id != c.id) {
            return Err(format!("Raccourci {} déjà utilisé par « {} ».", s.label(), o.name));
        }
        c.shortcut = s.key_text();
    } else {
        c.shortcut.clear();
    }
    Ok(c)
}

/// Extraits qui contiennent tous les mots cherchés, triés par catégorie puis
/// par nom (sans catégorie d'abord).
pub fn search<'a>(list: &'a [SavedCommand], query: &str, category: &str) -> Vec<&'a SavedCommand> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut out: Vec<&SavedCommand> = list
        .iter()
        .filter(|c| category.is_empty() || c.category == category)
        .filter(|c| {
            let hay = format!("{}\n{}\n{}\n{}", c.name, c.category, c.description, c.command).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .collect();
    out.sort_by_key(|c| (c.category.to_lowercase(), c.name.to_lowercase()));
    out
}

pub fn categories(list: &[SavedCommand]) -> Vec<String> {
    let mut out: Vec<String> = list.iter().map(|c| c.category.clone()).filter(|c| !c.is_empty()).collect();
    out.sort_by_key(|c| c.to_lowercase());
    out.dedup();
    out
}

const FORMAT: &str = "relay-snippets";

/// Extrait dans un fichier d'échange (sans identifiant ni dates).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Portable {
    name: String,
    category: String,
    description: String,
    command: String,
    enter: bool,
    shortcut: String,
    sudo: bool,
}

#[derive(Serialize, Deserialize)]
struct File {
    format: String,
    version: u32,
    snippets: Vec<Portable>,
}

pub fn export(list: &[SavedCommand]) -> String {
    let file = File {
        format: FORMAT.into(),
        version: 1,
        snippets: search(list, "", "")
            .into_iter()
            .map(|c| Portable {
                name: c.name.clone(),
                category: c.category.clone(),
                description: c.description.clone(),
                command: c.command.clone(),
                enter: c.enter,
                shortcut: c.shortcut.clone(),
                sudo: c.sudo,
            })
            .collect(),
    };
    serde_json::to_string_pretty(&file).unwrap_or_default() + "\n"
}

/// Extraits à créer d'après un fichier, et nombre d'extraits déjà présents.
/// Rien n'est jamais remplacé : un nom déjà pris devient « nom (2) », un
/// raccourci déjà pris est retiré.
pub fn import(json: &str, existing: &[SavedCommand]) -> Result<(Vec<SavedCommand>, usize), String> {
    let json = json.trim_start_matches('\u{feff}');
    let file: File = serde_json::from_str(json).map_err(|e| format!("Fichier d'extraits illisible : {e}"))?;
    if file.format != FORMAT {
        return Err("Ce fichier n'est pas un export d'extraits Relay.".into());
    }
    if file.version > 1 {
        return Err("Ce fichier vient d'une version plus récente de Relay.".into());
    }
    let mut known = existing.to_vec();
    let (mut add, mut skipped) = (Vec::new(), 0);
    for p in file.snippets {
        let mut c = SavedCommand {
            name: p.name,
            category: p.category,
            description: p.description,
            command: p.command,
            enter: p.enter,
            sudo: p.sudo,
            ..Default::default()
        };
        let label = c.name.clone();
        c = checked(c, &[]).map_err(|e| format!("Extrait « {label} » : {e}"))?;
        let same = |k: &&SavedCommand| k.name.to_lowercase() == c.name.to_lowercase();
        if known.iter().filter(same).any(|k| k.command == c.command) {
            skipped += 1;
            continue;
        }
        if known.iter().any(|k| same(&k)) {
            let base = c.name.clone();
            c.name = (2..)
                .map(|n| format!("{base} ({n})"))
                .find(|n| !known.iter().any(|k| k.name.to_lowercase() == n.to_lowercase()))
                .unwrap_or(base);
        }
        if let Ok(s) = Shortcut::parse(&p.shortcut) {
            if find_shortcut(&known, s).is_none() {
                c.shortcut = s.key_text();
            }
        }
        known.push(c.clone());
        add.push(c);
    }
    Ok((add, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars {
            host: "203.0.113.7".into(),
            port: 2222,
            user: "admin".into(),
            name: "srv-lab-web".into(),
        }
    }

    fn put(text: &str, answers: &[(&str, &str)]) -> String {
        let answers = answers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        expand(text, &vars(), &("2026-12-25".into(), "14:05:09".into()), &answers)
    }

    fn snip(name: &str, command: &str) -> SavedCommand {
        SavedCommand {
            id: name.into(),
            name: name.into(),
            command: command.into(),
            ..Default::default()
        }
    }

    #[test]
    fn variables() {
        assert_eq!(
            put("ssh {user}@{host} -p {port} # {name} {date} {time}", &[]),
            "ssh admin@203.0.113.7 -p 2222 # srv-lab-web 2026-12-25 14:05:09"
        );
        // Shell, modèles, casse et noms inconnus : inchangés.
        for same in [
            "echo ${user} %{host} #{name}",
            "docker ps --format '{{name}} {{.Names}}'",
            "awk '{print $1}' f",
            "{Host} {inconnu} {} {?} {? } {host",
            "f() {\nhost}",
            "é{ü}{",
        ] {
            assert_eq!(put(same, &[]), same);
            assert!(!has_variables(same), "{same}");
        }
        assert_eq!(put("{ {host} }{user}é", &[]), "{ 203.0.113.7 }adminé");
    }

    #[test]
    fn asked_values() {
        let text = "systemctl {?Action} {? Service } && systemctl status {?Service}";
        assert_eq!(questions(text), ["Action", "Service"]);
        assert_eq!(
            put(text, &[("Action", "restart"), ("Service", "nginx")]),
            "systemctl restart nginx && systemctl status nginx"
        );
        // Une réponse ne peut ni valider une ligne ni introduire une variable.
        assert_eq!(put("echo {?A}.", &[("A", "x\ry\n\x1b[31m{host}")]), "echo xy[31m{host}.");
        assert!(masked("Mot de passe root") && masked("Code PIN") && masked("API token"));
        assert!(!masked("Service") && !masked("Opinion"));
    }

    #[test]
    fn never_a_password() {
        assert_eq!(put("echo {password} {MDP}", &[]), "echo {password} {MDP}");
        let e = checked(snip("x", "echo {password}"), &[]).unwrap_err();
        assert!(e.contains("jamais") && e.contains("{?Mot de passe}"), "{e}");
        assert!(checked(snip("x", "echo ${password}"), &[]).is_ok());
    }

    #[test]
    fn terminal_bytes() {
        assert_eq!(payload("uptime\n", false, false), b"uptime");
        assert_eq!(payload("uptime", true, false), b"uptime\r");
        assert_eq!(payload("a\r\nb\n\n", true, true), b"\x1b[200~a\rb\x1b[201~\r");
        assert!(runs_line_by_line("a\nb", false) && !runs_line_by_line("a\n", false) && !runs_line_by_line("a\nb", true));
    }

    #[test]
    fn shortcuts() {
        let s = Shortcut::parse(" maj + CTRL+k").unwrap();
        assert_eq!((s.key_text().as_str(), s.label().as_str()), ("ctrl+shift+k", "Ctrl+Maj+K"));
        assert_eq!(Shortcut::parse("Alt+F5").unwrap().key_text(), "alt+f5");
        assert_eq!(Shortcut::parse("maj+f4").unwrap().label(), "Maj+F4");
        for bad in [
            "",
            "k",
            "f5",
            "ctrl+k",
            "alt+k",
            "shift+k",
            "ctrl+alt+k",
            "ctrl+shift+c",
            "ctrl+shift+v",
            "alt+f4",
            "ctrl+f4",
            "shift+f11",
            "ctrl+f13",
            "ctrl+shift+a+b",
            "ctrl+shift+1",
            "ctrl+shift",
        ] {
            assert!(Shortcut::parse(bad).is_err(), "{bad}");
        }
        let mut a = snip("a", "x");
        a.shortcut = "ctrl+shift+k".into();
        let list = [snip("z", "z"), a.clone()];
        assert_eq!(find_shortcut(&list, s).map(|c| c.name.as_str()), Some("a"));
        let mut b = snip("b", "y");
        b.shortcut = "Ctrl+Maj+K".into();
        assert!(checked(b.clone(), &list).unwrap_err().contains("« a »"));
        b.id = "a".into();
        assert_eq!(checked(b, &list).unwrap().shortcut, "ctrl+shift+k");
        assert_eq!(shortcut_label("n'importe quoi"), "");
    }

    #[test]
    fn find_and_sort() {
        let mut a = snip("Journal nginx", "tail -f /var/log/nginx/error.log");
        a.category = "Web".into();
        let mut b = snip("Redémarrer", "systemctl restart nginx");
        b.category = "Services".into();
        let list = [a, b, snip("Charge", "uptime")];
        let names = |q: &str, c: &str| search(&list, q, c).iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!(names("", ""), ["Charge", "Redémarrer", "Journal nginx"]);
        assert_eq!(names("NGINX journal", ""), ["Journal nginx"]);
        assert_eq!(names("nginx", "Services"), ["Redémarrer"]);
        assert_eq!(categories(&list), ["Services", "Web"]);
    }

    #[test]
    fn exchange() {
        let mut a = snip("Charge", "uptime\nfree -m");
        a.enter = true;
        a.shortcut = "ctrl+shift+u".into();
        a.category = "Système".into();
        a.description = "Mémoire et charge".into();
        let json = export(std::slice::from_ref(&a));
        let (add, skipped) = import(&json, &[]).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(
            add,
            [SavedCommand {
                id: String::new(),
                ..a.clone()
            }]
        );
        // Déjà présent : ignoré ; même nom, autre texte : ajouté à côté, sans le raccourci pris.
        assert_eq!(import(&json, std::slice::from_ref(&a)).unwrap(), (vec![], 1));
        a.command = "w".into();
        let (add, _) = import(&json, &[a]).unwrap();
        assert_eq!((add[0].name.as_str(), add[0].shortcut.as_str()), ("Charge (2)", ""));
        for bad in [
            "",
            "[]",
            r#"{"format":"autre","version":1,"snippets":[]}"#,
            r#"{"format":"relay-snippets","version":2,"snippets":[]}"#,
            r#"{"format":"relay-snippets","version":1,"snippets":[{"name":"x"}]}"#,
        ] {
            assert!(import(bad, &[]).is_err(), "{bad}");
        }
    }
}
