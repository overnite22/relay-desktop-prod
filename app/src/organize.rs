//! Organisation (étiquettes, champs personnalisés, icône/couleur, recherche
//! globale, récents) et identifiants demandés à l'ouverture. Logique partagée
//! dans `relay_desktop_core::organize`, identique à Relay web.

use crate::{close_dialog, launch, rebuild, with, AppWindow, CfRow, Sel, TreeRow};
use relay_desktop_core::organize::{self as org, CustomField, Filters};
use relay_desktop_core::{effective_credential, Credential, Entry, Folder, Kind, Tree};
use serde_json::{Map, Value};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use zeroize::Zeroizing;

const COLOR_NAMES: [&str; 9] = ["Rouge", "Orange", "Jaune", "Vert", "Cyan", "Bleu", "Violet", "Rose", "Gris"];
const KINDS: [Kind; 5] = [Kind::Rdp, Kind::Ssh, Kind::Vnc, Kind::Web, Kind::Pve];

/// Identifiants saisis à l'ouverture : en mémoire uniquement.
#[derive(Clone)]
pub struct Prompted {
    pub username: String,
    pub password: Zeroizing<String>,
    pub domain: String,
}

#[derive(Default)]
struct PromptState {
    /// « Mémoriser pour cette session de l'application ».
    remembered: HashMap<String, Prompted>,
    /// Entrée en attente du dialogue (id, client externe).
    pending: Option<(String, bool)>,
    /// Identifiants à utiliser par la prochaine ouverture de cette entrée.
    once: Option<(String, Prompted)>,
}

thread_local! {
    static PROMPT: RefCell<PromptState> = RefCell::new(PromptState::default());
}

fn strings(v: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

fn hex(c: &str) -> Option<Color> {
    let v = u32::from_str_radix(c.strip_prefix('#')?, 16).ok().filter(|_| c.len() == 7)?;
    Some(Color::from_rgb_u8((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

pub fn init(ui: &AppWindow) {
    ui.set_icon_names(strings(
        std::iter::once("Par défaut".to_string()).chain(org::ICONS.iter().map(|s| s.to_string())),
    ));
    ui.set_color_names(strings(std::iter::once("Par défaut").chain(COLOR_NAMES).map(str::to_owned)));
    let w = ui.as_weak();
    ui.on_cf_edit(move |i, name, value, hidden| {
        if let Some(ui) = w.upgrade() {
            let m = ui.get_e_fields();
            if (i as usize) < m.row_count() {
                m.set_row_data(i as usize, CfRow { name, value, hidden });
            }
        }
    });
}

/// Icône et couleur personnalisées d'une ligne de l'arborescence.
pub fn look(settings: &Map<String, Value>) -> TreeRow {
    let tint = hex(org::text(settings, "color"));
    TreeRow {
        icon: org::text(settings, "icon").into(),
        has_tint: tint.is_some(),
        tint: tint.unwrap_or_default(),
        ..Default::default()
    }
}

/// Filtres rapides choisis dans le panneau de navigation.
pub fn filters(ui: &AppWindow, tree: &Tree) -> Filters {
    let tags = org::all_tags(&tree.entries);
    let tag = (ui.get_tag_filter() as usize).checked_sub(1).and_then(|i| tags.get(i).cloned());
    if tag.is_none() {
        ui.set_tag_filter(0);
    }
    Filters {
        tag: tag.unwrap_or_default(),
        kind: (ui.get_kind_filter() as usize).checked_sub(1).and_then(|i| KINDS.get(i).copied()),
    }
}

/// Met à jour les listes d'étiquettes (filtre et suggestions).
pub fn refresh_tags(ui: &AppWindow, tree: &Tree) {
    let tags = org::all_tags(&tree.entries);
    ui.set_tag_filter_names(strings(
        std::iter::once("Toutes les étiquettes".to_string()).chain(tags.iter().cloned()),
    ));
    ui.set_tag_names(strings(std::iter::once("Choisir…".to_string()).chain(tags)));
}

/// Entrées affichées hors arborescence : recherche/filtres, ou récents.
pub fn hits<'a>(ui: &AppWindow, tree: &'a Tree, query: &str, recent: &[String]) -> Option<Vec<&'a Entry>> {
    let f = filters(ui, tree);
    if ui.get_nav_mode() == 1 {
        let list = recent.iter().filter_map(|id| tree.entries.iter().find(|e| &e.id == id));
        return Some(list.filter(|e| org::matches(e, query, &f)).collect());
    }
    if query.trim().is_empty() && f.is_empty() {
        return None;
    }
    let mut v: Vec<&Entry> = tree.entries.iter().filter(|e| org::matches(e, query, &f)).collect();
    v.sort_by_key(|e| e.name.to_lowercase());
    Some(v)
}

pub fn recent_key(s: &crate::State) -> String {
    s.settings.last.clone().unwrap_or_default()
}

/// Place l'entrée en tête des récents (%APPDATA%\Relay, par source).
pub fn push_recent(id: &str) {
    with(|s| {
        let key = recent_key(s);
        let list = s.settings.recent.entry(key).or_default();
        org::push_recent(list, id);
        let _ = s.settings.save();
    });
}

/// Champ « Étiquettes » de la fiche.
pub fn tag_field(e: &Entry) -> Option<crate::Field> {
    let tags = org::tags(&e.settings);
    (!tags.is_empty()).then(|| crate::field("Étiquettes", tags.join(", ")))
}

/// Icône, couleur et champs personnalisés de la fiche.
pub fn set_detail(ui: &AppWindow, tree: &Tree, current: Option<&Sel>) {
    let empty = Map::new();
    let (settings, fields) = match current {
        Some(Sel::Entry(id)) => match tree.entries.iter().find(|e| &e.id == id) {
            Some(e) => (&e.settings, org::custom_fields(&e.settings)),
            None => (&empty, Vec::new()),
        },
        Some(Sel::Folder(id)) => (
            tree.folders.iter().find(|f| &f.id == id).map_or(&empty, |f| &f.settings),
            Vec::new(),
        ),
        _ => (&empty, Vec::new()),
    };
    let l = look(settings);
    ui.set_detail_icon(l.icon);
    ui.set_detail_tint(l.tint);
    ui.set_detail_has_tint(l.has_tint);
    let rows: Vec<CfRow> = fields
        .into_iter()
        .map(|f| CfRow {
            name: f.name.into(),
            value: f.value.into(),
            hidden: f.hidden,
        })
        .collect();
    ui.set_detail_cfields(ModelRc::new(VecModel::from(rows)));
}

fn icon_index(settings: &Map<String, Value>) -> i32 {
    org::ICONS
        .iter()
        .position(|i| *i == org::text(settings, "icon"))
        .map_or(0, |i| i as i32 + 1)
}

fn color_index(settings: &Map<String, Value>) -> i32 {
    org::COLORS
        .iter()
        .position(|c| *c == org::text(settings, "color"))
        .map_or(0, |i| i as i32 + 1)
}

/// Icône et couleur choisies ; "" efface (le serveur retire alors la clé).
fn store_look(settings: &mut Map<String, Value>, icon: i32, color: i32) {
    let pick =
        |list: &[&'static str], i: i32| -> &'static str { (i as usize).checked_sub(1).and_then(|i| list.get(i)).copied().unwrap_or("") };
    settings.insert("icon".into(), pick(org::ICONS, icon).into());
    settings.insert("color".into(), pick(org::COLORS, color).into());
}

pub fn load_entry(ui: &AppWindow, e: &Entry) {
    ui.set_e_tags(org::tags(&e.settings).join(", ").into());
    ui.set_e_icon(icon_index(&e.settings));
    ui.set_e_color(color_index(&e.settings));
    ui.set_e_prompt(org::prompt_credentials(&e.settings));
    crate::nettools::load_entry(ui, &e.settings);
    let rows: Vec<CfRow> = org::custom_fields(&e.settings)
        .into_iter()
        .map(|f| CfRow {
            name: f.name.into(),
            value: f.value.into(),
            hidden: f.hidden,
        })
        .collect();
    ui.set_e_fields(ModelRc::new(VecModel::from(rows)));
}

pub fn store_entry(ui: &AppWindow, e: &mut Entry) -> Result<(), String> {
    let s = &mut e.settings;
    let tags = org::normalize_tags(ui.get_e_tags().split(','));
    org::set(s, "tags", serde_json::json!(tags));
    let fields: Vec<CustomField> = ui
        .get_e_fields()
        .iter()
        .map(|r| CustomField {
            name: r.name.trim().into(),
            value: r.value.into(),
            hidden: r.hidden,
        })
        .filter(|f| !(f.name.is_empty() && f.value.is_empty()))
        .collect();
    org::set(s, "customFields", serde_json::to_value(fields).unwrap_or_default());
    org::set(s, "promptCredentials", Value::Bool(ui.get_e_prompt() && e.kind != Kind::Web));
    store_look(s, ui.get_e_icon(), ui.get_e_color());
    crate::nettools::store_entry(ui, s);
    // Entrée : clés vides retirées (même résultat que la normalisation serveur).
    let mut check = s.clone();
    org::normalize(&mut check, false).map_err(|e| e.to_string())?;
    *s = check;
    Ok(())
}

pub fn load_folder(ui: &AppWindow, f: Option<&Folder>) {
    let empty = Map::new();
    let s = f.map_or(&empty, |f| &f.settings);
    ui.set_f_icon(icon_index(s));
    ui.set_f_color(color_index(s));
}

pub fn store_folder(ui: &AppWindow, f: &mut Folder) {
    // Rien à envoyer : les serveurs antérieurs refusent le champ settings.
    let had = f.settings.contains_key("icon") || f.settings.contains_key("color");
    if ui.get_f_icon() == 0 && ui.get_f_color() == 0 && !had {
        return;
    }
    store_look(&mut f.settings, ui.get_f_icon(), ui.get_f_color());
}

/// Avant l'ouverture : identifiants à utiliser, `None` si le dialogue est affiché.
pub fn before_launch(ui: &AppWindow, e: &Entry, tree: &Tree, creds: &[Credential], external: bool) -> Option<Option<Prompted>> {
    let found = PROMPT.with(|p| {
        let mut p = p.borrow_mut();
        match p.once.take() {
            Some((id, c)) if id == e.id => Some(c),
            _ => p.remembered.get(&e.id).cloned(),
        }
    });
    // Windows asks by itself for a server that only accepts typed passwords.
    let windows_asks = e.kind == Kind::Rdp && !external && crate::rdptyped::mode(&e.host).is_some();
    if found.is_some() || windows_asks || !org::needs_prompt(tree, e) {
        return Some(found);
    }
    let cred = effective_credential(tree, e).and_then(|id| creds.iter().find(|c| c.id == id));
    let username = if e.username.is_empty() {
        cred.map(|c| c.username.clone()).unwrap_or_default()
    } else {
        e.username.clone()
    };
    PROMPT.with(|p| p.borrow_mut().pending = Some((e.id.clone(), external)));
    ui.set_p_title(format!("Connexion — {}", e.name).into());
    ui.set_p_username(username.into());
    ui.set_p_password("".into());
    ui.set_p_domain(cred.map(|c| c.domain.clone()).unwrap_or_default().into());
    ui.set_p_rdp(e.kind == Kind::Rdp);
    ui.set_p_remember(false);
    ui.set_dialog_error("".into());
    ui.set_dialog("cred-prompt".into());
    None
}

pub fn submit_prompt(ui: &AppWindow) {
    let c = Prompted {
        username: ui.get_p_username().trim().into(),
        password: Zeroizing::new(ui.get_p_password().to_string()),
        domain: ui.get_p_domain().trim().into(),
    };
    ui.set_p_password("".into());
    if c.username.is_empty() && c.password.is_empty() {
        ui.set_dialog_error("Saisissez un utilisateur ou un mot de passe.".into());
        return;
    }
    let Some((id, external)) = PROMPT.with(|p| {
        let mut p = p.borrow_mut();
        let pending = p.pending.take()?;
        if ui.get_p_remember() {
            p.remembered.insert(pending.0.clone(), c.clone());
        }
        p.once = Some((pending.0.clone(), c));
        Some(pending)
    }) else {
        return close_dialog(ui);
    };
    close_dialog(ui);
    launch(ui, &id, external);
}

/// Actions « org-* » du ruban et des dialogues.
pub fn act(ui: &AppWindow, id: &str) -> bool {
    if id == "org-filter" {
        rebuild(ui);
    } else if id == "org-cf-add" {
        let mut rows: Vec<CfRow> = ui.get_e_fields().iter().collect();
        rows.push(CfRow::default());
        ui.set_e_fields(ModelRc::new(VecModel::from(rows)));
    } else if let Some(i) = id.strip_prefix("org-cf-del:").and_then(|i| i.parse::<usize>().ok()) {
        let mut rows: Vec<CfRow> = ui.get_e_fields().iter().collect();
        if i < rows.len() {
            rows.remove(i);
        }
        ui.set_e_fields(ModelRc::new(VecModel::from(rows)));
    } else if let Some(i) = id.strip_prefix("org-copy:").and_then(|i| i.parse::<usize>().ok()) {
        if let Some(r) = ui.get_detail_cfields().row_data(i) {
            let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(r.value.as_str())).is_ok();
            ui.set_status(
                if ok {
                    format!("{} copié", r.name)
                } else {
                    "Presse-papiers indisponible".into()
                }
                .into(),
            );
        }
    } else {
        return false;
    }
    true
}
