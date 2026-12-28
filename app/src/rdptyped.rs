//! Servers that refuse saved passwords (Windows policy "Always prompt for
//! password upon connection"): the password has to be typed at each connection.
//!
//! Windows reports it as "Your credentials did not work", which wrongly blames
//! the credentials. Relay detects the refusal (reason 10), explains it, then
//! connects again without the saved password so that Windows asks for it.
//! The policy is respected: the saved password is never passed off as typed.

use crate::{close_dialog, features, fit_terminal, focus, show_tabs, with, AppWindow};
use slint::ComponentHandle;
use std::cell::Cell;

thread_local! {
    /// Session being handled: one refusal must lead to a single new connection,
    /// although `sync_rdp` reports it on each tick.
    static STEP: Cell<Step> = const { Cell::new(Step::Idle) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    /// The dialog is open for this session.
    Asking(u64),
    /// The new connection is about to start or starting.
    Connecting(u64),
}

/// How to connect to a server known to refuse saved passwords.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Windows asks for the password.
    Prompt,
    /// Same, with the saved password copied for the user to paste.
    Copy,
}

fn key(host: &str) -> String {
    host.trim().trim_end_matches('.').to_lowercase()
}

pub fn mode(host: &str) -> Option<Mode> {
    with(|s| {
        s.settings
            .rdp_typed
            .get(&key(host))
            .map(|m| if m == "copy" { Mode::Copy } else { Mode::Prompt })
    })
}

/// The server refused the saved password of the session `id`: connects again as
/// chosen for this server, or asks (called again on each tick until it can).
pub fn refused(ui: &AppWindow, id: u64, host: &str) {
    if STEP.with(Cell::get) != Step::Idle {
        return;
    }
    if let Some(m) = mode(host) {
        return retry(ui, id, m);
    }
    if !ui.get_dialog().is_empty() {
        return;
    }
    STEP.with(|w| w.set(Step::Asking(id)));
    ui.set_rt_host(host.into());
    ui.set_rt_copy(true);
    ui.set_rt_remember(true);
    ui.set_dialog_error("".into());
    ui.set_dialog("rdp-typed".into());
    ui.set_status(format!("{host} refuse les mots de passe enregistrés : à saisir à la main.").into());
}

/// "Continuer" in the dialog.
pub fn submit(ui: &AppWindow) {
    let m = if ui.get_rt_copy() { Mode::Copy } else { Mode::Prompt };
    if ui.get_rt_remember() {
        let host = key(&ui.get_rt_host());
        with(|s| {
            s.settings
                .rdp_typed
                .insert(host, if m == Mode::Copy { "copy" } else { "prompt" }.into());
            let _ = s.settings.save();
        });
    }
    let Step::Asking(id) = STEP.with(Cell::get) else {
        return close_dialog(ui);
    };
    STEP.with(|w| w.set(Step::Connecting(id)));
    close_dialog(ui);
    // Out of the click handler: the Windows prompt runs its own message loop.
    let weak = ui.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(30), move || {
        if let Some(ui) = weak.upgrade() {
            retry(&ui, id, m);
        }
    });
}

/// The dialog was cancelled: the tab stays closed with the explanation.
pub fn cancelled(ui: &AppWindow) {
    let Step::Asking(id) = STEP.with(Cell::get) else { return };
    STEP.with(|w| w.set(Step::Idle));
    with(|s| {
        if let Some(x) = s.sessions.iter_mut().find(|x| x.id == id) {
            x.state = "closed";
            x.banner = relay_desktop_core::conn::RDP_TYPED_TEXT.into();
        }
    });
    show_tabs(ui);
    crate::redraw(ui);
}

fn retry(ui: &AppWindow, id: u64, m: Mode) {
    STEP.with(|w| w.set(Step::Connecting(id)));
    // The control is taken out of the state: it may pump messages while connecting.
    let control = with(|s| {
        let x = s.sessions.iter_mut().find(|x| x.id == id)?;
        x.state = "connecting";
        x.rdp.take()
    });
    let Some(mut r) = control else {
        return STEP.with(|w| w.set(Step::Idle));
    };
    if m == Mode::Copy {
        if let Some(pw) = r.saved_password() {
            features::copy_secret(pw);
        }
    }
    let ok = r.connect_typed();
    STEP.with(|w| w.set(Step::Idle));
    with(|s| {
        // Tab closed meanwhile: dropping the control ends the connection.
        if let Some(x) = s.sessions.iter_mut().find(|x| x.id == id) {
            x.rdp = Some(r);
            if !ok {
                x.state = "closed";
                x.banner = relay_desktop_core::conn::RDP_TYPED_TEXT.into();
            }
        }
    });
    if ok {
        ui.set_status(hint(m).into());
        focus::give_to_session(ui);
    }
    show_tabs(ui);
    fit_terminal(ui);
}

/// Status shown while Windows asks for the password.
pub fn hint(m: Mode) -> &'static str {
    match m {
        Mode::Copy => "Mot de passe copié : collez-le (Ctrl+V) dans l'invite Windows. Il sera effacé du presse-papiers.",
        Mode::Prompt => "Ce serveur impose de saisir le mot de passe à chaque connexion.",
    }
}
