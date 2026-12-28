//! Side panel "Extraits": library of command snippets (the saved commands of
//! the source), sent to the active SSH session, to every open SSH session or
//! to the clipboard. Variables and rules live in `relay_desktop_core::snippets`.

use super::*;
use relay_desktop_core::command::SavedCommand;
use relay_desktop_core::snippets::{self as core, Key, Shortcut, Vars};
use slint::Model;
use std::collections::HashMap;

#[derive(Clone)]
enum Dest {
    /// SSH sessions (ids): the active one, or all of them after a confirmation.
    Sessions(Vec<u64>, bool),
    Clipboard(Vars),
}

#[derive(Default)]
struct Panel {
    list: Vec<SavedCommand>,
    /// Ids of the rows shown.
    shown: Vec<String>,
    categories: Vec<String>,
    /// Values of the variables of each SSH session.
    vars: HashMap<u64, Vars>,
    /// Snippet being edited.
    editing: SavedCommand,
    /// Snippet waiting for the answers of the "snippet-ask" dialog.
    asked: Option<(SavedCommand, Dest)>,
}

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::new(Panel::default());
}

fn panel<R>(f: impl FnOnce(&mut Panel) -> R) -> R {
    PANEL.with(|p| f(&mut p.borrow_mut()))
}

pub fn install(ui: &AppWindow) {
    let g = ui.global::<Snip>();
    let w = ui.as_weak();
    g.on_act(move |id| {
        if let Some(ui) = w.upgrade() {
            act(&ui, &id);
        }
    });
    let w = ui.as_weak();
    g.on_answer(move |i, text| {
        let Some(ui) = w.upgrade() else { return };
        let asks = ui.global::<Snip>().get_asks();
        if let Some(mut row) = usize::try_from(i).ok().and_then(|i| asks.row_data(i)) {
            row.value = text;
            asks.set_row_data(i as usize, row);
        }
    });
}

/// Remembers the variable values of a new SSH session.
pub fn opened(id: u64, entry: &Entry, username: &str) {
    let open: Vec<u64> = with(|s| s.sessions.iter().map(|x| x.id).collect());
    panel(|p| {
        p.vars.retain(|k, _| open.contains(k));
        p.vars.insert(id, vars_of(entry, username));
    });
}

fn vars_of(e: &Entry, username: &str) -> Vars {
    Vars {
        host: e.host.clone(),
        port: e.port,
        user: if username.is_empty() { &e.username } else { username }.to_owned(),
        name: e.name.clone(),
    }
}

/// Loads the library of the current source.
pub fn refresh(ui: &AppWindow) {
    let Some(src) = source() else { return };
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let r = src.saved_commands();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            // Another source was chosen meanwhile.
            if !source().is_some_and(|s| Arc::ptr_eq(&s, &src)) {
                return;
            }
            match r {
                Ok(list) => set(&ui, list),
                Err(e) => {
                    set(&ui, Vec::new());
                    ui.global::<Snip>().set_empty_text(format!("Extraits indisponibles : {e}").into());
                }
            }
        });
    });
}

pub fn set(ui: &AppWindow, list: Vec<SavedCommand>) {
    let g = ui.global::<Snip>();
    g.set_empty_text("Aucun extrait. « + » pour en créer un.".into());
    let current = usize::try_from(g.get_category() - 1)
        .ok()
        .and_then(|i| panel(|p| p.categories.get(i).cloned()));
    let categories = core::categories(&list);
    let index = current
        .and_then(|c| categories.iter().position(|x| *x == c))
        .map_or(0, |i| i as i32 + 1);
    g.set_categories(strings(
        std::iter::once("Toutes les catégories".to_owned())
            .chain(categories.iter().cloned())
            .collect(),
    ));
    g.set_category(index);
    panel(|p| {
        p.list = list;
        p.categories = categories;
    });
    fill(ui);
}

/// Shows the snippets matching the search, keeping the selected one.
fn fill(ui: &AppWindow) {
    let g = ui.global::<Snip>();
    let selected = selection(ui).map(|c| c.id);
    let query = g.get_query().to_string();
    let rows: Vec<SnipRow> = panel(|p| {
        let category = usize::try_from(g.get_category() - 1)
            .ok()
            .and_then(|i| p.categories.get(i).cloned())
            .unwrap_or_default();
        let hits = core::search(&p.list, &query, &category);
        let rows = hits
            .iter()
            .map(|c| SnipRow {
                name: c.name.clone().into(),
                detail: c.command.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().into(),
                category: c.category.clone().into(),
                shortcut: core::shortcut_label(&c.shortcut).into(),
                enter: c.enter,
            })
            .collect();
        p.shown = hits.iter().map(|c| c.id.clone()).collect();
        rows
    });
    let index = selected.and_then(|id| panel(|p| p.shown.iter().position(|x| *x == id)));
    // A search always has a result ready for Enter.
    let index = index.or((!query.trim().is_empty() && !rows.is_empty()).then_some(0));
    g.set_rows(ModelRc::new(VecModel::from(rows)));
    g.set_selected(index.map_or(-1, |i| i as i32));
    show_selection(ui);
}

fn selection(ui: &AppWindow) -> Option<SavedCommand> {
    let i = usize::try_from(ui.global::<Snip>().get_selected()).ok()?;
    panel(|p| {
        let id = p.shown.get(i)?;
        p.list.iter().find(|c| c.id == *id).cloned()
    })
}

fn show_selection(ui: &AppWindow) {
    let c = selection(ui).unwrap_or_default();
    let g = ui.global::<Snip>();
    let mut preview: String = c.command.chars().take(600).collect();
    if preview.len() < c.command.len() {
        preview.push('…');
    }
    g.set_description(c.description.into());
    g.set_preview(preview.into());
}

/// Connected SSH terminals: id and tab title.
fn ssh_sessions() -> Vec<(u64, String)> {
    with(|s| {
        s.sessions
            .iter()
            .filter(|x| x.kind == "ssh" && x.state == "connected" && x.input.is_some())
            .map(|x| (x.id, x.title.clone()))
            .collect()
    })
}

/// Connected SSH session receiving the keyboard (tab, pane or window).
fn active_ssh(ui: &AppWindow) -> Option<u64> {
    active_session(ui, |x| (x.kind == "ssh" && x.state == "connected").then_some(x.id)).flatten()
}

fn send_active(ui: &AppWindow, c: SavedCommand) {
    match active_ssh(ui).filter(|_| ui.get_active_tab() >= 0) {
        Some(id) => ask(ui, c, Dest::Sessions(vec![id], false)),
        None => ui.set_status("Extraits : ouvrez d'abord une session SSH connectée.".into()),
    }
}

/// Values for "Copier": the active session, otherwise the selected entry.
fn copy_vars(ui: &AppWindow) -> Vars {
    let session = active_session(ui, |x| (x.id, x.entry_id.clone())).filter(|_| ui.get_active_tab() >= 0);
    if let Some(v) = session.as_ref().and_then(|(id, _)| panel(|p| p.vars.get(id).cloned())) {
        return v;
    }
    with(|s| {
        let id = match (&session, &s.current) {
            (Some((_, entry)), _) => entry.clone(),
            (None, Some(Sel::Entry(id))) => id.clone(),
            _ => return Vars::default(),
        };
        let Some(e) = s.tree.entries.iter().find(|e| e.id == id) else {
            return Vars::default();
        };
        let user = effective_credential(&s.tree, e)
            .and_then(|c| s.creds.iter().find(|x| x.id == c))
            .map(|c| c.username.clone())
            .unwrap_or_default();
        vars_of(e, &user)
    })
}

/// Asks the `{?Libellé}` values if there are any, then goes on.
fn ask(ui: &AppWindow, c: SavedCommand, dest: Dest) {
    let labels = core::questions(&c.command);
    if labels.is_empty() {
        return go(ui, c, dest, HashMap::new());
    }
    let g = ui.global::<Snip>();
    g.set_ask_title(format!("Extrait « {} »", c.name).into());
    let rows: Vec<AskRow> = labels
        .into_iter()
        .map(|l| AskRow {
            masked: core::masked(&l),
            label: l.into(),
            value: "".into(),
        })
        .collect();
    g.set_asks(ModelRc::new(VecModel::from(rows)));
    panel(|p| p.asked = Some((c, dest)));
    ui.set_dialog_error("".into());
    ui.set_dialog("snippet-ask".into());
}

/// Forgets the answers typed in the dialog (they may be secrets).
pub fn forget_answers(ui: &AppWindow) {
    if panel(|p| p.asked.take()).is_some() {
        ui.global::<Snip>().set_asks(ModelRc::default());
    }
}

fn go(ui: &AppWindow, c: SavedCommand, dest: Dest, answers: HashMap<String, String>) {
    match dest {
        Dest::Clipboard(vars) => {
            let text = core::expand(&c.command, &vars, &core::now(), &answers);
            let ok = arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)).is_ok();
            ui.set_status(
                if ok {
                    format!("Extrait « {} » copié", c.name)
                } else {
                    "Presse-papiers indisponible".into()
                }
                .into(),
            );
        }
        Dest::Sessions(ids, false) => send(ui, &ids, &c, &answers),
        Dest::Sessions(ids, true) => {
            let titles: Vec<String> = ssh_sessions()
                .into_iter()
                .filter(|(id, _)| ids.contains(id))
                .map(|(_, t)| t)
                .collect();
            let shown = titles.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
            let more = titles.len().saturating_sub(8);
            let mut preview: String = c.command.lines().take(6).collect::<Vec<_>>().join("\n");
            if c.command.lines().count() > 6 {
                preview.push_str("\n…");
            }
            let text = format!(
                "Envoyer l'extrait « {} » à {} session(s) SSH : {shown}{} ?\n\n{preview}\n\n{}",
                c.name,
                titles.len(),
                if more > 0 { format!(" et {more} autre(s)") } else { String::new() },
                if c.enter {
                    "La commande sera exécutée aussitôt sur chaque serveur."
                } else {
                    "Entrée n'est pas envoyée après le texte."
                }
            );
            features::confirm_as(ui, text, "Envoyer partout", move |ui| {
                close_dialog(ui);
                send(ui, &ids, &c, &answers);
            });
        }
    }
}

/// Sends the snippet like a paste; each session gets its own variable values.
fn send(ui: &AppWindow, ids: &[u64], c: &SavedCommand, answers: &HashMap<String, String>) {
    let now = core::now();
    let mut sent = Vec::new();
    let mut loose = false;
    with(|s| {
        for x in s.sessions.iter().filter(|x| ids.contains(&x.id) && x.state == "connected") {
            let (Some(term), Some(input)) = (&x.term, &x.input) else { continue };
            let vars = panel(|p| p.vars.get(&x.id).cloned()).unwrap_or_default();
            let text = core::expand(&c.command, &vars, &now, answers);
            let mut t = term.lock().unwrap();
            let bracketed = t.bracketed_paste();
            loose |= core::runs_line_by_line(&text, bracketed);
            t.clear_selection();
            t.scroll(-1_000_000);
            let bytes = t.encode_input(core::payload(&text, c.enter, bracketed));
            if input.send(ssh::Input::Data(bytes)).is_ok() {
                sent.push(x.title.clone());
            }
        }
    });
    let mut msg = match sent.as_slice() {
        [] => "Extrait non envoyé : la session SSH est fermée.".to_owned(),
        [one] => format!("Extrait « {} » envoyé à {one}", c.name),
        many => format!("Extrait « {} » envoyé à {} sessions SSH", c.name, many.len()),
    };
    if loose {
        msg.push_str(" ; lignes exécutées au fur et à mesure (pas de collage encadré)");
    }
    if c.sudo && !sent.is_empty() {
        msg.push_str(" ; l'option sudo ne vaut que pour les commandes en masse");
    }
    ui.set_status(msg.into());
    redraw(ui);
    // The keyboard goes back to the terminal (a detached window kept it).
    if with(|s| tiles::target(s)).is_none() {
        focus::active_tab(ui);
    }
}

/// Shortcut of a snippet typed in an SSH terminal; false for other keys.
pub fn shortcut(ui: &AppWindow, text: &SharedString, ctrl: bool, alt: bool, shift: bool) -> bool {
    use slint::platform::Key as K;
    if !(ctrl || alt || shift) {
        return false;
    }
    const F: [K; 12] = [
        K::F1,
        K::F2,
        K::F3,
        K::F4,
        K::F5,
        K::F6,
        K::F7,
        K::F8,
        K::F9,
        K::F10,
        K::F11,
        K::F12,
    ];
    let mut chars = text.chars();
    let key = match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => Key::Letter(c.to_ascii_lowercase()),
        (Some(c), None) => match F.iter().position(|k| char::from(*k) == c) {
            Some(i) => Key::F(i as u8 + 1),
            None => return false,
        },
        _ => return false,
    };
    let pressed = Shortcut { ctrl, alt, shift, key };
    let Some(c) = panel(|p| core::find_shortcut(&p.list, pressed).cloned()) else {
        return false;
    };
    send_active(ui, c);
    true
}

fn edit(ui: &AppWindow, c: SavedCommand) {
    let g = ui.global::<Snip>();
    g.set_f_title(if c.id.is_empty() { "Nouvel extrait" } else { "Modifier l'extrait" }.into());
    g.set_f_name(c.name.clone().into());
    g.set_f_category(c.category.clone().into());
    g.set_f_description(c.description.clone().into());
    g.set_f_text(c.command.clone().into());
    g.set_f_shortcut(core::shortcut_label(&c.shortcut).into());
    g.set_f_enter(c.enter);
    panel(|p| p.editing = c);
    ui.set_dialog_error("".into());
    ui.set_dialog("snippet".into());
}

/// Dialogs of this module; returns false for the others.
pub fn submit(ui: &AppWindow) -> bool {
    let g = ui.global::<Snip>();
    match ui.get_dialog().as_str() {
        "snippet" => {
            let Some(src) = source() else { return true };
            let checked = panel(|p| {
                core::checked(
                    SavedCommand {
                        name: g.get_f_name().into(),
                        category: g.get_f_category().into(),
                        description: g.get_f_description().into(),
                        command: g.get_f_text().into(),
                        shortcut: g.get_f_shortcut().into(),
                        enter: g.get_f_enter(),
                        ..p.editing.clone()
                    },
                    &p.list,
                )
            });
            let c = match checked {
                Ok(c) => c,
                Err(e) => {
                    fail(ui, e);
                    return true;
                }
            };
            bg(
                ui,
                "Enregistrement de l'extrait…",
                move || src.save_command(&c),
                |ui, r| match r {
                    Ok(c) => {
                        close_dialog(ui);
                        ui.set_status(format!("Extrait « {} » enregistré", c.name).into());
                        refresh(ui);
                    }
                    Err(e) => fail(ui, e),
                },
            );
        }
        "snippet-ask" => {
            let rows: Vec<AskRow> = g.get_asks().iter().collect();
            if let Some(r) = rows.iter().find(|r| r.value.is_empty()) {
                fail(ui, format!("Renseignez « {} ».", r.label));
                return true;
            }
            let answers = rows.into_iter().map(|r| (r.label.into(), r.value.into())).collect();
            let asked = panel(|p| p.asked.take());
            g.set_asks(ModelRc::default());
            close_dialog(ui);
            if let Some((c, dest)) = asked {
                go(ui, c, dest, answers);
            }
        }
        _ => return false,
    }
    true
}

fn import(ui: &AppWindow) {
    let Some(src) = source() else { return };
    let Some(path) = admin::pick("Importer des extraits", ("Extraits Relay", &["json"])) else {
        return;
    };
    let known = panel(|p| p.list.clone());
    bg(
        ui,
        "Import des extraits…",
        move || {
            let json = std::fs::read_to_string(&path).map_err(|e| Error::Invalid(format!("Lecture impossible : {e}")))?;
            let (add, skipped) = core::import(&json, &known).map_err(Error::Invalid)?;
            for c in &add {
                src.save_command(c)?;
            }
            Ok((add.len(), skipped))
        },
        |ui, r| {
            ui.set_status(
                match r {
                    Ok((n, 0)) => format!("{n} extrait(s) importé(s)"),
                    Ok((n, skipped)) => format!("{n} extrait(s) importé(s), {skipped} déjà présent(s)"),
                    Err(e) => format!("Import des extraits : {e}"),
                }
                .into(),
            );
            refresh(ui);
        },
    );
}

fn export(ui: &AppWindow) {
    let (json, n) = panel(|p| (core::export(&p.list), p.list.len()));
    if n == 0 {
        return ui.set_status("Aucun extrait à exporter.".into());
    }
    let Some(path) = admin::save_as("Exporter les extraits", "relay-extraits.json") else {
        return;
    };
    ui.set_status(
        match std::fs::write(&path, json) {
            Ok(()) => format!("{n} extrait(s) exporté(s) dans {}", path.display()),
            Err(e) => format!("Export impossible : {e}"),
        }
        .into(),
    );
}

/// Actions "snippets" (ribbon) and "snip-…" (panel); false for other ids.
pub fn act(ui: &AppWindow, id: &str) -> bool {
    match id {
        "snippets" => {
            let g = ui.global::<Side>();
            let open = g.get_page() == 1;
            g.set_page(if open { 0 } else { 1 });
            if !open {
                refresh(ui);
            }
        }
        "snip-filter" => fill(ui),
        "snip-select" => show_selection(ui),
        "snip-new" if ui.get_connected() => edit(ui, SavedCommand::default()),
        "snip-import" if ui.get_connected() => import(ui),
        "snip-new" | "snip-import" => ui.set_status("Extraits : connectez d'abord une source.".into()),
        "snip-export" => export(ui),
        "snip-edit" | "snip-del" | "snip-send" | "snip-send-all" | "snip-copy" => {
            let Some(c) = selection(ui) else { return true };
            match id {
                "snip-edit" => edit(ui, c),
                "snip-send" => send_active(ui, c),
                "snip-copy" => {
                    let vars = copy_vars(ui);
                    ask(ui, c, Dest::Clipboard(vars));
                }
                "snip-send-all" => {
                    let ids: Vec<u64> = ssh_sessions().into_iter().map(|(id, _)| id).collect();
                    if ids.is_empty() {
                        ui.set_status("Aucune session SSH connectée.".into());
                    } else {
                        ask(ui, c, Dest::Sessions(ids, true));
                    }
                }
                _ => {
                    let Some(src) = source() else { return true };
                    let text = format!(
                        "Supprimer l'extrait « {} » ? Il disparaît aussi des commandes enregistrées{}.",
                        c.name,
                        if ui.get_server_mode() {
                            ", pour tous les utilisateurs du serveur"
                        } else {
                            ""
                        }
                    );
                    features::confirm(ui, text, move |ui| {
                        close_dialog(ui);
                        bg(
                            ui,
                            "Suppression…",
                            move || src.delete_command(&c.id),
                            |ui, r| {
                                if let Err(e) = r {
                                    ui.set_status(e.to_string().into());
                                }
                                refresh(ui);
                            },
                        );
                    });
                }
            }
        }
        _ => return false,
    }
    true
}
