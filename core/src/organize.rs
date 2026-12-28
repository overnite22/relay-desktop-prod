//! Organisation des entrées (façon Remote Desktop Manager) : étiquettes, champs
//! personnalisés, icône et couleur, recherche globale, récents et identifiants
//! demandés à l'ouverture. Mêmes clés de `settings` et même logique que Relay
//! web (`internal/store/organize.go`, `web/src/organize.ts`).

use crate::model::{Entry, Kind, Tree};
use crate::source::{effective_credential, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Icônes Lucide proposées (noms identiques côté serveur et web).
pub const ICONS: &[&str] = &[
    "server",
    "monitor",
    "laptop",
    "database",
    "hard-drive",
    "cloud",
    "globe",
    "router",
    "network",
    "shield",
    "lock",
    "printer",
    "terminal",
    "box",
    "cpu",
    "wifi",
    "building",
    "house",
    "star",
    "zap",
];

/// Couleurs proposées (#rrggbb).
pub const COLORS: &[&str] = &[
    "#e5534b", "#f0883e", "#e3b341", "#3fb950", "#39c5cf", "#3b8eea", "#a371f7", "#db61a2", "#8b949e",
];

pub const RECENT_MAX: usize = 15;

/// Champ personnalisé. `hidden` masque la valeur à l'affichage : ce n'est pas
/// un secret chiffré (le coffre sert à cela).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomField {
    pub name: String,
    pub value: String,
    pub hidden: bool,
}

/// Espaces normalisés, vides et doublons (casse ignorée) retirés, ordre conservé.
pub fn normalize_tags<I: IntoIterator<Item = S>, S: AsRef<str>>(tags: I) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.as_ref().split_whitespace().collect::<Vec<_>>().join(" ");
        if !t.is_empty() && !out.iter().any(|o| o.to_lowercase() == t.to_lowercase()) {
            out.push(t);
        }
    }
    out
}

pub fn tags(settings: &Map<String, Value>) -> Vec<String> {
    match settings.get("tags") {
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

pub fn custom_fields(settings: &Map<String, Value>) -> Vec<CustomField> {
    settings
        .get("customFields")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

pub fn text<'a>(settings: &'a Map<String, Value>, key: &str) -> &'a str {
    settings.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn prompt_credentials(settings: &Map<String, Value>) -> bool {
    settings.get("promptCredentials").and_then(Value::as_bool).unwrap_or(false)
}

/// Écrit une clé, ou la retire si la valeur est vide (comme le web).
pub fn set(settings: &mut Map<String, Value>, key: &str, value: Value) {
    let empty = match &value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    if empty {
        settings.remove(key);
    } else {
        settings.insert(key.into(), value);
    }
}

fn invalid(msg: &str) -> Error {
    Error::Invalid(msg.into())
}

fn valid_color(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

/// Vérifie et normalise les clés d'organisation (mêmes règles que le serveur).
/// `folder` : seules l'icône et la couleur sont contrôlées.
pub fn normalize(settings: &mut Map<String, Value>, folder: bool) -> Result<()> {
    if let Some(v) = settings.get("icon").cloned() {
        let s = v.as_str().ok_or_else(|| invalid("icône inconnue"))?;
        if !s.is_empty() && !ICONS.contains(&s) {
            return Err(invalid("icône inconnue"));
        }
        set(settings, "icon", v);
    }
    if let Some(v) = settings.get("color").cloned() {
        let s = v
            .as_str()
            .ok_or_else(|| invalid("couleur invalide (#rrggbb attendu)"))?
            .trim()
            .to_lowercase();
        if !s.is_empty() && !valid_color(&s) {
            return Err(invalid("couleur invalide (#rrggbb attendu)"));
        }
        set(settings, "color", Value::String(s));
    }
    if folder {
        return Ok(());
    }
    crate::wake::normalize(settings)?;
    if let Some(v) = settings.get("promptCredentials").cloned() {
        let b = v.as_bool().ok_or_else(|| invalid("promptCredentials doit être un booléen"))?;
        set(settings, "promptCredentials", Value::Bool(b));
    }
    if let Some(v) = settings.get("tags").cloned() {
        let list: Vec<String> = serde_json::from_value(v).map_err(|_| invalid("étiquettes invalides (liste de textes attendue)"))?;
        let list = normalize_tags(list);
        if list.iter().any(|t| t.chars().count() > 40) {
            return Err(invalid("étiquette trop longue (40 caractères au plus)"));
        }
        if list.len() > 32 {
            return Err(invalid("32 étiquettes au plus par entrée"));
        }
        set(settings, "tags", serde_json::json!(list));
    }
    if let Some(v) = settings.get("customFields").cloned() {
        let list: Vec<CustomField> = serde_json::from_value(v).map_err(|_| invalid("champs personnalisés invalides"))?;
        if list.len() > 50 {
            return Err(invalid("50 champs personnalisés au plus"));
        }
        let mut out = Vec::new();
        for mut f in list {
            f.name = f.name.trim().to_owned();
            if f.name.is_empty() && f.value.is_empty() {
                continue;
            }
            if f.name.is_empty() {
                return Err(invalid("un champ personnalisé doit avoir un nom"));
            }
            if f.name.chars().count() > 64 || f.value.chars().count() > 2000 {
                return Err(invalid("champ personnalisé trop long"));
            }
            out.push(f);
        }
        set(settings, "customFields", serde_json::json!(out));
    }
    Ok(())
}

/// Toutes les étiquettes utilisées, triées sans tenir compte de la casse.
pub fn all_tags(entries: &[Entry]) -> Vec<String> {
    let mut v = normalize_tags(entries.iter().flat_map(|e| tags(&e.settings)));
    v.sort_by_key(|t| t.to_lowercase());
    v
}

/// Filtres rapides de la recherche globale.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    pub tag: String,
    pub kind: Option<Kind>,
}

impl Filters {
    pub fn is_empty(&self) -> bool {
        self.tag.is_empty() && self.kind.is_none()
    }
}

/// Texte recherchable : nom, hôte, URL, utilisateur, notes, étiquettes et
/// valeurs des champs personnalisés non masqués.
pub fn search_text(e: &Entry) -> Vec<String> {
    let mut v = vec![e.name.clone(), e.host.clone(), e.url.clone(), e.username.clone(), e.notes.clone()];
    v.extend(tags(&e.settings));
    v.extend(custom_fields(&e.settings).into_iter().filter(|f| !f.hidden).map(|f| f.value));
    v
}

/// Chaque mot de la requête doit apparaître dans au moins un champ (sans casse).
pub fn matches(e: &Entry, query: &str, f: &Filters) -> bool {
    if f.kind.is_some_and(|k| k != e.kind) {
        return false;
    }
    if !f.tag.is_empty() && !tags(&e.settings).iter().any(|t| t.to_lowercase() == f.tag.to_lowercase()) {
        return false;
    }
    let hay: Vec<String> = search_text(e).into_iter().map(|s| s.to_lowercase()).collect();
    query.to_lowercase().split_whitespace().all(|t| hay.iter().any(|h| h.contains(t)))
}

/// Demande explicite, ou RDP/SSH sans aucun identifiant (ni hérité).
pub fn needs_prompt(tree: &Tree, e: &Entry) -> bool {
    match e.kind {
        Kind::Web | Kind::Pve => false,
        _ if prompt_credentials(&e.settings) => true,
        Kind::Rdp | Kind::Ssh => e.username.is_empty() && effective_credential(tree, e).is_none(),
        _ => false,
    }
}

/// Place `id` en tête de la liste des récents.
pub fn push_recent(list: &mut Vec<String>, id: &str) {
    list.retain(|x| x != id);
    list.insert(0, id.to_owned());
    list.truncate(RECENT_MAX);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(settings: Value) -> Entry {
        let mut e = Entry::new(Kind::Ssh);
        e.name = "web01".into();
        e.host = "203.0.113.10".into();
        e.settings = settings.as_object().cloned().unwrap_or_default();
        e
    }

    #[test]
    fn normalize_settings() {
        let mut s = json!({"tags":[" prod ","Prod","linux",""],"customFields":[{"name":" Baie ","value":"B2"},{"name":"","value":""},{"name":"PIN","value":"1234","hidden":true}],"icon":"server","color":"#AABBCC","promptCredentials":true,"other":{"k":1}}).as_object().cloned().unwrap();
        normalize(&mut s, false).unwrap();
        assert_eq!(tags(&s), vec!["prod", "linux"]);
        let f = custom_fields(&s);
        assert_eq!((f.len(), f[0].name.as_str(), f[1].hidden), (2, "Baie", true));
        assert_eq!((text(&s, "icon"), text(&s, "color")), ("server", "#aabbcc"));
        assert!(prompt_credentials(&s) && s["other"] == json!({"k":1}));
        let mut empty = json!({"tags":[],"icon":"","promptCredentials":false}).as_object().cloned().unwrap();
        normalize(&mut empty, false).unwrap();
        assert!(empty.is_empty());
        for bad in [
            json!({"icon":"rocket"}),
            json!({"color":"red"}),
            json!({"tags":"x"}),
            json!({"customFields":[{"name":"","value":"x"}]}),
        ] {
            assert!(normalize(&mut bad.as_object().cloned().unwrap(), false).is_err(), "{bad}");
        }
        let mut folder = json!({"icon":"cloud","tags":"libre"}).as_object().cloned().unwrap();
        assert!(normalize(&mut folder, true).is_ok() && folder["tags"] == json!("libre"));
    }

    #[test]
    fn serde_roundtrip_of_custom_fields() {
        let f = CustomField {
            name: "PIN".into(),
            value: "1".into(),
            hidden: true,
        };
        assert_eq!(serde_json::to_value(&f).unwrap(), json!({"name":"PIN","value":"1","hidden":true}));
        let parsed: CustomField = serde_json::from_value(json!({"name":"x"})).unwrap();
        assert!(!parsed.hidden && parsed.value.is_empty());
    }

    #[test]
    fn folder_settings_from_server_json() {
        use crate::model::Folder;
        for v in [json!({"id":"a","name":"x"}), json!({"id":"a","name":"x","settings":null})] {
            assert!(serde_json::from_value::<Folder>(v).unwrap().settings.is_empty());
        }
        let f: Folder = serde_json::from_value(json!({"id":"a","name":"x","settings":{"icon":"cloud"}})).unwrap();
        assert_eq!(text(&f.settings, "icon"), "cloud");
    }

    #[test]
    fn search_and_filters() {
        let e = entry(
            json!({"tags":["linux","prod"],"customFields":[{"name":"Baie","value":"B42"},{"name":"PIN","value":"zz9917","hidden":true}]}),
        );
        let none = Filters::default();
        assert!(matches(&e, "b42", &none) && matches(&e, "WEB01 prod", &none) && matches(&e, "203.0.113", &none));
        assert!(!matches(&e, "zz9917", &none), "champ masqué exclu");
        assert!(!matches(&e, "web01 windows", &none), "tous les mots requis");
        assert!(matches(
            &e,
            "",
            &Filters {
                tag: "PROD".into(),
                kind: Some(Kind::Ssh)
            }
        ));
        assert!(!matches(
            &e,
            "",
            &Filters {
                tag: "windows".into(),
                kind: None
            }
        ));
        assert!(!matches(
            &e,
            "",
            &Filters {
                tag: String::new(),
                kind: Some(Kind::Rdp)
            }
        ));
        assert_eq!(
            all_tags(&[e.clone(), entry(json!({"tags":["Linux","alpha"]}))]),
            vec!["alpha", "linux", "prod"]
        );
    }

    #[test]
    fn prompt_rules_and_recents() {
        let tree = Tree::default();
        let mut e = entry(json!({}));
        assert!(needs_prompt(&tree, &e), "SSH sans identifiant");
        e.username = "root".into();
        assert!(!needs_prompt(&tree, &e));
        e.settings = json!({"promptCredentials":true}).as_object().cloned().unwrap();
        assert!(needs_prompt(&tree, &e));
        e.kind = Kind::Vnc;
        e.settings.clear();
        assert!(!needs_prompt(&tree, &e), "VNC : seulement sur demande");
        let mut r = vec!["a".to_string(), "b".into()];
        push_recent(&mut r, "b");
        assert_eq!(r, vec!["b", "a"]);
        for i in 0..20 {
            push_recent(&mut r, &i.to_string());
        }
        assert_eq!(r.len(), RECENT_MAX);
    }
}
