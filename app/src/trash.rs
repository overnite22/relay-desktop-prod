//! Dialogues « Corbeille » et « Historique des versions », et suppression vers
//! la corbeille. Une source qui n'en a pas (serveur antérieur) garde la
//! suppression définitive et ses messages.

use super::*;
use relay_desktop_core::history::{self, Trash, Version};
use relay_desktop_core::moves::Item;

#[derive(Default)]
enum Ask {
    #[default]
    None,
    Delete(String),
    Empty,
    Days(u32),
    Version(i64),
}

#[derive(Default)]
struct Data {
    /// Faux pendant le premier chargement du dialogue.
    loaded: bool,
    trash: Trash,
    /// Éléments affichés (recherche), par position dans `trash`.
    shown: Vec<usize>,
    item: Option<Item>,
    versions: Vec<Version>,
    ask: Ask,
}

thread_local! {
    static DATA: RefCell<Data> = RefCell::new(Data::default());
}

fn data<R>(f: impl FnOnce(&mut Data) -> R) -> R {
    DATA.with(|d| f(&mut d.borrow_mut()))
}

fn date(s: &str) -> String {
    relay_desktop_core::model::local_time(s, false)
}

fn available() -> bool {
    source().is_some_and(|s| s.has_trash())
}

pub fn update_flags(ui: &AppWindow) {
    ui.global::<Recycle>().set_available(available());
}

pub fn install(ui: &AppWindow) {
    let w = ui.as_weak();
    ui.global::<Recycle>().on_act(move |id| {
        if let Some(ui) = w.upgrade() {
            view_act(&ui, &id);
            if matches!(id.as_str(), "restore" | "restore-version" | "delete" | "empty" | "yes" | "no") {
                focus::dialog(&ui);
            }
        }
    });
}

/// Actions du ruban et du menu contextuel ; faux pour les autres.
pub fn act(ui: &AppWindow, id: &str) -> bool {
    match id {
        "trash" => open_trash(ui),
        "history" => open_history(ui),
        _ => return false,
    }
    true
}

// ---------- Suppression ----------

/// Demande confirmation puis met la sélection en corbeille. Faux si la source
/// n'a pas de corbeille.
pub fn delete(ui: &AppWindow) -> bool {
    if !available() {
        return false;
    }
    let (items, text) = with(|s| {
        let items = history::blocks(&s.tree, &multisel::targets(s));
        (items.clone(), confirm_text(&s.tree, &items))
    });
    let Some(text) = text else { return true };
    features::confirm_as(ui, text, "Mettre en corbeille", move |ui| {
        let Some(src) = source() else { return };
        let n = items.len();
        bg(
            ui,
            "Mise en corbeille…",
            move || {
                let mut failed = Vec::new();
                for i in &items {
                    let r = match i {
                        Item::Entry(id) => src.delete_entry(id),
                        Item::Folder(id) => src.delete_folder(id),
                    };
                    match r {
                        Ok(()) | Err(Error::NotFound) => {}
                        Err(e) => failed.push(e.to_string()),
                    }
                }
                Ok(failed)
            },
            move |ui, r| {
                with(|s| {
                    s.marked.clear();
                    s.current = None;
                });
                close_dialog(ui);
                load(ui);
                let failed = r.unwrap_or_default();
                ui.set_status(
                    match failed.first() {
                        Some(first) => format!("{} suppression(s) refusée(s) : {first}", failed.len()),
                        None if n > 1 => format!("{n} éléments mis en corbeille"),
                        None => "Élément mis en corbeille (Administration → Corbeille)".into(),
                    }
                    .into(),
                );
            },
        );
    });
    true
}

/// Texte de confirmation, avec le contenu des dossiers ; `None` si rien à supprimer.
fn confirm_text(tree: &Tree, items: &[Item]) -> Option<String> {
    let (mut entries, mut folders) = (0, 0);
    for i in items {
        if let Item::Folder(id) = i {
            let (e, f) = history::content(tree, id);
            entries += e;
            folders += f;
        }
    }
    let inside = if entries + folders > 0 {
        format!(" et tout le contenu ({entries} entrée(s), {folders} sous-dossier(s))")
    } else {
        String::new()
    };
    Some(match items {
        [] => return None,
        [Item::Entry(id)] => format!(
            "Mettre en corbeille l'entrée « {} » ? Elle pourra être restaurée.",
            tree.entries.iter().find(|e| &e.id == id)?.name
        ),
        [Item::Folder(id)] => format!(
            "Mettre en corbeille le dossier « {} »{inside} ? Il pourra être restauré d'un bloc.",
            tree.folders.iter().find(|f| &f.id == id)?.name
        ),
        _ => format!(
            "Mettre en corbeille {} éléments{inside} ? Ils pourront être restaurés.",
            items.len()
        ),
    })
}

/// Confirmation de suppression d'un identifiant du coffre.
pub fn credential_text(name: &str) -> String {
    if available() {
        format!("Mettre en corbeille l'identifiant « {name} » ? Il pourra être restauré.")
    } else {
        format!("Supprimer définitivement l'identifiant « {name} » ?")
    }
}

// ---------- Corbeille ----------

fn open_trash(ui: &AppWindow) {
    if !available() {
        ui.set_status("Corbeille : disponible avec un coffre local ou un serveur Relay plus récent.".into());
        return;
    }
    let g = ui.global::<Recycle>();
    g.set_search("".into());
    data(|d| *d = Data::default());
    show_rows(ui);
    clear_ask(ui);
    ui.set_dialog_error("".into());
    ui.set_dialog("trash".into());
    reload(ui);
}

fn reload(ui: &AppWindow) {
    let Some(src) = source() else { return };
    bg(
        ui,
        "Chargement de la corbeille…",
        move || src.trash(),
        |ui, r| match r {
            Ok(t) => {
                let g = ui.global::<Recycle>();
                g.set_days(t.retention_days.to_string().into());
                g.set_saved_days(t.retention_days.to_string().into());
                data(|d| (d.trash, d.loaded) = (t, true));
                show_rows(ui);
            }
            Err(e) => fail(ui, e),
        },
    );
}

fn show_rows(ui: &AppWindow) {
    let g = ui.global::<Recycle>();
    let q = g.get_search().trim().to_lowercase();
    let rows: Vec<TrashRow> = data(|d| {
        let hit = |t: &history::TrashItem| {
            [&t.name, &t.detail, &t.origin, &t.deleted_by]
                .iter()
                .any(|v| v.to_lowercase().contains(&q))
        };
        d.shown = (0..d.trash.items.len()).filter(|i| hit(&d.trash.items[*i])).collect();
        d.shown
            .iter()
            .map(|i| {
                let t = &d.trash.items[*i];
                let files = if t.attachments > 0 {
                    format!(" · {} pièce(s) jointe(s)", t.attachments)
                } else {
                    String::new()
                };
                let origin = match (t.kind.as_str(), t.origin.is_empty()) {
                    ("credential", _) => "Coffre".into(),
                    (_, true) => "(racine)".into(),
                    _ => t.origin.clone(),
                };
                TrashRow {
                    kind: t.kind.clone().into(),
                    name: t.name.clone().into(),
                    detail: format!("{}{files}", t.detail).into(),
                    origin: if t.origin_exists { origin } else { format!("{origin} (disparu)") }.into(),
                    lost: !t.origin_exists,
                    at: date(&t.deleted_at).into(),
                    by: t.deleted_by.clone().into(),
                    expires: t
                        .expires_at
                        .as_deref()
                        .map_or("jamais".into(), |e| date(e).chars().take(10).collect::<String>())
                        .into(),
                }
            })
            .collect()
    });
    let total = data(|d| d.trash.items.len());
    g.set_count(total as i32);
    g.set_empty_text(
        match (data(|d| d.loaded), total) {
            (false, _) => "Chargement…",
            (_, 0) => "La corbeille est vide",
            _ => "Aucun résultat",
        }
        .into(),
    );
    g.set_rows(ModelRc::new(VecModel::from(rows)));
    g.set_selected(-1);
}

fn selected(ui: &AppWindow) -> Option<history::TrashItem> {
    let i = usize::try_from(ui.global::<Recycle>().get_selected()).ok()?;
    data(|d| d.trash.items.get(*d.shown.get(i)?).cloned())
}

fn ask(ui: &AppWindow, what: Ask, text: String, ok: &str) {
    data(|d| d.ask = what);
    let g = ui.global::<Recycle>();
    g.set_ask_ok(ok.into());
    g.set_ask(text.into());
}

fn clear_ask(ui: &AppWindow) {
    data(|d| d.ask = Ask::None);
    ui.global::<Recycle>().set_ask("".into());
}

/// Suppression ou réglage, puis relecture de la corbeille.
fn change(ui: &AppWindow, status: &str, done: String, work: impl FnOnce(&dyn DataSource) -> Result<(), Error> + Send + 'static) {
    let Some(src) = source() else { return };
    bg(
        ui,
        status,
        move || work(&*src),
        move |ui, r| match r {
            Ok(()) => {
                reload(ui);
                ui.set_status(done.into());
            }
            Err(e) => fail(ui, e),
        },
    );
}

fn view_act(ui: &AppWindow, id: &str) {
    ui.set_dialog_error("".into());
    match id {
        "search" => show_rows(ui),
        "select" | "no" => clear_ask(ui),
        "restore" => {
            let (Some(src), Some(t)) = (source(), selected(ui)) else { return };
            bg(
                ui,
                "Restauration…",
                move || src.restore_trash(&t.id),
                |ui, r| match r {
                    Ok(out) => {
                        load(ui);
                        reload(ui);
                        let mut text = format!("« {} » restauré", out.name);
                        if out.at_root {
                            text.push_str(" à la racine (dossier d'origine disparu)");
                        }
                        if out.detached > 0 {
                            text.push_str(" ; synchronisation non reprise");
                        }
                        ui.set_status(text.into());
                    }
                    Err(e) => fail(ui, e),
                },
            );
        }
        "delete" => {
            let Some(t) = selected(ui) else { return };
            let inside = if t.kind == "folder" {
                format!(" et son contenu ({})", t.detail)
            } else {
                String::new()
            };
            ask(
                ui,
                Ask::Delete(t.id),
                format!("Supprimer définitivement « {} »{inside} ? Il ne pourra plus être restauré.", t.name),
                "Supprimer définitivement",
            );
        }
        "empty" => {
            let n = data(|d| d.trash.items.len());
            let all = if ui.get_server_mode() { ", pour tous les utilisateurs" } else { "" };
            ask(
                ui,
                Ask::Empty,
                format!("Supprimer définitivement les {n} élément(s) de la corbeille{all} ? Ils ne pourront plus être restaurés."),
                "Vider la corbeille",
            );
        }
        "days" => {
            let days = match ui.global::<Recycle>().get_days().trim().parse::<u32>() {
                Ok(d) if d <= history::MAX_TRASH_DAYS => d,
                _ => return fail(ui, "Durée de conservation : nombre de jours attendu (0 à 3650, 0 = jamais)."),
            };
            let old = data(|d| d.trash.retention_days);
            if days > 0 && (old == 0 || days < old) && data(|d| !d.trash.items.is_empty()) {
                ask(
                    ui,
                    Ask::Days(days),
                    format!("Les éléments supprimés depuis plus de {days} jour(s) seront supprimés définitivement tout de suite."),
                    "Appliquer",
                );
            } else {
                set_days(ui, days);
            }
        }
        "yes" => {
            let what = data(|d| std::mem::take(&mut d.ask));
            clear_ask(ui);
            match what {
                Ask::Delete(id) => change(ui, "Suppression…", "Élément supprimé définitivement".into(), move |s| {
                    s.delete_trash(&id)
                }),
                Ask::Empty => change(ui, "Suppression…", "Corbeille vidée".into(), |s| s.empty_trash()),
                Ask::Days(days) => set_days(ui, days),
                Ask::Version(v) => restore_version(ui, v),
                Ask::None => {}
            }
        }
        "version" => {
            clear_ask(ui);
            show_version(ui);
        }
        "restore-version" => {
            let Some(v) = current_version(ui) else { return };
            let fields: Vec<&str> = v.fields.iter().filter(|f| f.changed).map(|f| f.label.as_str()).collect();
            ask(
                ui,
                Ask::Version(v.id),
                format!(
                    "Revenir à l'état d'avant le {} ({}) ? L'état actuel reste dans l'historique.",
                    date(&v.at),
                    fields.join(", ")
                ),
                "Restaurer",
            );
        }
        _ => {}
    }
}

fn set_days(ui: &AppWindow, days: u32) {
    let done = if days > 0 {
        format!("Purge automatique de la corbeille après {days} jour(s)")
    } else {
        "Purge automatique de la corbeille désactivée".into()
    };
    change(ui, "Enregistrement…", done, move |s| s.set_trash_days(days));
}

// ---------- Historique ----------

fn open_history(ui: &AppWindow) {
    let found = with(|s| match s.current.clone()? {
        Sel::Entry(id) => {
            let name = s.tree.entries.iter().find(|e| e.id == id)?.name.clone();
            Some((Item::Entry(id), name))
        }
        Sel::Folder(id) => {
            let name = s.tree.folders.iter().find(|f| f.id == id)?.name.clone();
            Some((Item::Folder(id), name))
        }
    });
    let Some((item, name)) = found.filter(|_| available()) else {
        return;
    };
    data(|d| {
        *d = Data {
            item: Some(item),
            ..Default::default()
        }
    });
    let g = ui.global::<Recycle>();
    g.set_all_fields(false);
    show_versions(ui);
    clear_ask(ui);
    ui.set_adm_title(format!("Historique — {name}").into());
    ui.set_dialog_error("".into());
    ui.set_dialog("history".into());
    load_versions(ui);
}

fn load_versions(ui: &AppWindow) {
    let (Some(src), Some(item)) = (source(), data(|d| d.item.clone())) else {
        return;
    };
    bg(
        ui,
        "Chargement de l'historique…",
        move || src.versions(&item),
        |ui, r| match r {
            Ok(v) => {
                data(|d| (d.versions, d.loaded) = (v, true));
                show_versions(ui);
            }
            Err(e) => fail(ui, e),
        },
    );
}

fn show_versions(ui: &AppWindow) {
    let rows: Vec<VersionRow> = data(|d| {
        d.versions
            .iter()
            .map(|v| VersionRow {
                at: date(&v.at).into(),
                user: v.user.clone().into(),
                changed: v.changed.join(", ").into(),
            })
            .collect()
    });
    let g = ui.global::<Recycle>();
    g.set_version(if rows.is_empty() { -1 } else { 0 });
    g.set_versions(ModelRc::new(VecModel::from(rows)));
    show_version(ui);
}

fn current_version(ui: &AppWindow) -> Option<Version> {
    let i = usize::try_from(ui.global::<Recycle>().get_version()).ok()?;
    data(|d| d.versions.get(i).cloned())
}

fn show_version(ui: &AppWindow) {
    let g = ui.global::<Recycle>();
    let version = current_version(ui);
    let all = g.get_all_fields();
    let or_dash = |s: &str| if s.is_empty() { "—".into() } else { SharedString::from(s) };
    let rows: Vec<VersionFieldRow> = version
        .iter()
        .flat_map(|v| &v.fields)
        .filter(|f| f.changed || (all && !(f.old.is_empty() && f.current.is_empty())))
        .map(|f| VersionFieldRow {
            label: f.label.clone().into(),
            old: or_dash(&f.old),
            current: or_dash(&f.current),
            changed: f.changed,
        })
        .collect();
    g.set_can_restore(version.as_ref().is_some_and(|v| v.fields.iter().any(|f| f.changed)));
    g.set_fields_text(
        match (&version, data(|d| d.loaded)) {
            (Some(_), _) => "Identique à la version actuelle (hors valeurs masquées)",
            (None, false) => "Chargement…",
            (None, true) => {
                "Aucune modification enregistrée. Les 20 dernières versions seront conservées ici, sans les valeurs masquées ni les secrets."
            }
        }
        .into(),
    );
    g.set_fields(ModelRc::new(VecModel::from(rows)));
}

fn restore_version(ui: &AppWindow, version: i64) {
    let (Some(src), Some(item)) = (source(), data(|d| d.item.clone())) else {
        return;
    };
    bg(
        ui,
        "Restauration de la version…",
        move || src.restore_version(&item, version),
        |ui, r| match r {
            Ok(()) => {
                load(ui);
                load_versions(ui);
                ui.set_status("Version restaurée".into());
            }
            Err(e) => fail(ui, e),
        },
    );
}
