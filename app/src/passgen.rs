//! Générateur de mots de passe : dialogue « passgen » (app/ui/passgen.slint).

use crate::{close_dialog, features, AppWindow, PassGen};
use relay_desktop_core::passgen::{self, PasswordOptions, PhraseOptions};
use slint::ComponentHandle;
use zeroize::Zeroizing;

pub fn install(ui: &AppWindow) {
    let w = ui.as_weak();
    ui.global::<PassGen>().on_act(move |id| {
        if let Some(ui) = w.upgrade() {
            act(&ui, &id);
        }
    });
}

fn act(ui: &AppWindow, id: &str) {
    let g = ui.global::<PassGen>();
    match id {
        "open" | "credential" => {
            g.set_for_credential(id == "credential");
            g.set_info("".into());
            run(&g);
            ui.set_dialog_error("".into());
            ui.set_dialog("passgen".into());
        }
        "run" => {
            g.set_info("".into());
            run(&g);
        }
        "copy" => g.set_info(
            if features::copy_secret(Zeroizing::new(g.get_result().into())) {
                "Copié. Le presse-papiers sera vidé dans 30 secondes."
            } else {
                "Presse-papiers indisponible."
            }
            .into(),
        ),
        "use" => {
            if g.get_error().is_empty() {
                ui.set_c_password(g.get_result());
                leave(ui, &g);
            }
        }
        "close" => leave(ui, &g),
        _ => {}
    }
}

/// Retour à l'identifiant en cours d'édition, ou fermeture ; rien n'est gardé.
fn leave(ui: &AppWindow, g: &PassGen) {
    g.set_result("".into());
    if g.get_for_credential() {
        ui.set_dialog("credential".into());
    } else {
        close_dialog(ui);
    }
}

fn run(g: &PassGen) {
    let r = if g.get_mode() == 1 {
        passgen::phrase(&PhraseOptions {
            words: g.get_words().round() as usize,
            separator: g.get_separator().into(),
            capitalize: g.get_capitalize(),
            digit: g.get_digit(),
        })
    } else {
        passgen::password(&PasswordOptions {
            length: g.get_length().round() as usize,
            lower: g.get_lower(),
            upper: g.get_upper(),
            digits: g.get_digits(),
            symbols: g.get_symbols(),
            readable: g.get_readable(),
        })
    };
    match r {
        Ok(p) => {
            let (level, label) = passgen::strength(p.bits);
            g.set_result(p.text.as_str().into());
            g.set_level(level);
            g.set_strength(format!("{} bits d'entropie, {label}", p.bits.floor()).into());
            g.set_error("".into());
        }
        Err(e) => {
            g.set_result("".into());
            g.set_error(e.into());
        }
    }
}
