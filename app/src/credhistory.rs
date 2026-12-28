//! Historique d'un identifiant : consultation, copie, restauration et purge
//! (dialogue « cred-history », app/ui/credhistory.slint).

use crate::{bg, features, focus, source, strings, with, AppWindow, CredHistory, CredVersionRow};
use relay_desktop_core::model::local_time;
use relay_desktop_core::{Credential, CredentialVersion, SecretField};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;
use zeroize::Zeroizing;

#[derive(Default)]
struct Current {
    cred: Credential,
    versions: Vec<CredentialVersion>,
    /// Version à restaurer si l'utilisateur confirme (`None` : purge).
    pending: Option<String>,
}

thread_local! {
    static CURRENT: RefCell<Current> = RefCell::new(Current::default());
}

fn state<R>(f: impl FnOnce(&mut Current) -> R) -> R {
    CURRENT.with(|c| f(&mut c.borrow_mut()))
}

fn label(f: SecretField) -> &'static str {
    match f {
        SecretField::Password => "Mot de passe",
        SecretField::PrivateKey => "Clé privée SSH",
        SecretField::Passphrase => "Phrase secrète de la clé",
        SecretField::Totp => "Secret TOTP",
    }
}

fn account(username: &str, domain: &str) -> String {
    match (domain, username) {
        ("", "") => "—".into(),
        ("", u) => u.into(),
        (d, u) => format!("{d}\\{u}"),
    }
}

pub fn install(ui: &AppWindow) {
    let w = ui.as_weak();
    ui.global::<CredHistory>().on_act(move |id| {
        if let Some(ui) = w.upgrade() {
            act(&ui, &id);
            if matches!(id.as_str(), "restore" | "purge" | "yes" | "no") {
                focus::dialog(&ui);
            }
        }
    });
}

fn act(ui: &AppWindow, id: &str) {
    let g = ui.global::<CredHistory>();
    g.set_error("".into());
    if id != "copy" {
        g.set_info("".into());
    }
    match id {
        "open" => {
            let i = ui.get_cred_selected();
            let Some(cred) = with(|s| usize::try_from(i).ok().and_then(|i| s.creds.get(i).cloned())) else {
                return;
            };
            g.set_name(cred.name.as_str().into());
            state(|c| {
                *c = Current {
                    cred,
                    ..Default::default()
                }
            });
            show(&g);
            ui.set_dialog_error("".into());
            ui.set_dialog("cred-history".into());
            load(ui, "");
        }
        "select" => {
            g.set_value("".into());
            g.set_question("".into());
            g.set_field(0);
            let fields = selected(&g).map(|v| v.fields()).unwrap_or_default();
            g.set_fields(strings(fields.into_iter().map(|f| label(f).to_string()).collect()));
        }
        "field" | "hide" => g.set_value("".into()),
        "reveal" => secret(ui, &g, |ui, v| ui.global::<CredHistory>().set_value(v.as_str().into())),
        "copy" => secret(ui, &g, |ui, v| {
            ui.global::<CredHistory>().set_info(
                if features::copy_secret(v) {
                    "Copié. Le presse-papiers sera vidé dans 30 secondes."
                } else {
                    "Presse-papiers indisponible."
                }
                .into(),
            );
        }),
        "restore" => {
            let Some(v) = selected(&g) else { return };
            g.set_value("".into());
            g.set_question(
                format!(
                    "Remettre le compte {} et ses secrets dans « {} » ? La version actuelle passera dans l'historique.",
                    account(&v.username, &v.domain),
                    g.get_name()
                )
                .into(),
            );
            state(|c| c.pending = Some(v.id));
        }
        "purge" => {
            g.set_value("".into());
            g.set_question(format!("Effacer définitivement les anciennes versions de « {} » ?", g.get_name()).into());
            state(|c| c.pending = None);
        }
        "yes" => confirmed(ui, &g),
        "no" => g.set_question("".into()),
        "close" => {
            state(|c| *c = Current::default());
            show(&g);
            features::open_creds(ui);
        }
        _ => {}
    }
}

fn selected(g: &CredHistory) -> Option<CredentialVersion> {
    let i = usize::try_from(g.get_selected()).ok()?;
    state(|c| c.versions.get(i).cloned())
}

/// Vrai si le dialogue montre encore l'identifiant `id` (réponse tardive sinon).
fn showing(ui: &AppWindow, id: &str) -> bool {
    ui.get_dialog() == "cred-history" && state(|c| c.cred.id == id)
}

fn show(g: &CredHistory) {
    g.set_selected(-1);
    g.set_value("".into());
    g.set_question("".into());
    let rows: Vec<CredVersionRow> = state(|c| {
        c.versions
            .iter()
            .map(|v| {
                let changed: Vec<&str> = v
                    .changed
                    .iter()
                    .map(|name| match name.as_str() {
                        "password" => "mot de passe",
                        "privateKey" => "clé privée SSH",
                        "passphrase" => "phrase secrète",
                        "totp" => "secret TOTP",
                        other => other,
                    })
                    .collect();
                CredVersionRow {
                    when: local_time(&v.created_at, false).into(),
                    author: v.author.as_str().into(),
                    account: account(&v.username, &v.domain).into(),
                    changed: changed.join(", ").into(),
                }
            })
            .collect()
    });
    g.set_rows(ModelRc::new(VecModel::from(rows)));
}

fn load(ui: &AppWindow, info: &'static str) {
    let Some(src) = source() else { return };
    let id = state(|c| c.cred.id.clone());
    let asked = id.clone();
    bg(
        ui,
        "Chargement de l'historique…",
        move || src.credential_history(&asked),
        move |ui, r| {
            if !showing(ui, &id) {
                return;
            }
            let g = ui.global::<CredHistory>();
            match r {
                Ok(list) => {
                    state(|c| c.versions = list);
                    show(&g);
                    g.set_info(info.into());
                }
                Err(e) => g.set_error(e.to_string().into()),
            }
        },
    );
}

/// Lit le secret choisi puis le confie à `then`.
fn secret(ui: &AppWindow, g: &CredHistory, then: fn(&AppWindow, Zeroizing<String>)) {
    let (Some(src), Some(v)) = (source(), selected(g)) else { return };
    let Some(field) = usize::try_from(g.get_field()).ok().and_then(|i| v.fields().get(i).copied()) else {
        return;
    };
    let id = state(|c| c.cred.id.clone());
    let asked = id.clone();
    let wanted = v.id.clone();
    bg(
        ui,
        "Lecture du coffre…",
        move || src.reveal_version(&asked, &wanted, field).map(Zeroizing::new),
        move |ui, r| {
            let g = ui.global::<CredHistory>();
            // Une autre version a pu être choisie pendant la lecture.
            if !showing(ui, &id) || selected(&g).is_none_or(|s| s.id != v.id) {
                return;
            }
            match r {
                Ok(value) => then(ui, value),
                Err(e) => g.set_error(e.to_string().into()),
            }
        },
    );
}

fn confirmed(ui: &AppWindow, g: &CredHistory) {
    let Some(src) = source() else { return };
    g.set_question("".into());
    let (id, version) = state(|c| (c.cred.id.clone(), c.pending.take()));
    let restoring = version.is_some();
    bg(
        ui,
        if restoring { "Restauration…" } else { "Suppression…" },
        move || match version {
            Some(v) => src.restore_credential_version(&id, &v).map(Some),
            None => src.purge_history(&id).map(|_| None),
        },
        move |ui, r| match r {
            Ok(saved) => {
                if let Some(c) = saved {
                    with(|s| {
                        if let Some(slot) = s.creds.iter_mut().find(|x| x.id == c.id) {
                            *slot = c;
                        }
                    });
                }
                if ui.get_dialog() == "cred-history" {
                    load(ui, if restoring { "Version restaurée." } else { "Historique effacé." });
                }
            }
            Err(e) => ui.global::<CredHistory>().set_error(e.to_string().into()),
        },
    );
}
