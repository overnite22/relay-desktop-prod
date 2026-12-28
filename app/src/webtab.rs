//! Web entries (iDRAC, iLO, Proxmox, NAS…) in a tab: Microsoft WebView2 hosted
//! in a child window of the Slint window, like the RDP control.
//!
//! The web sessions live here, by session id: a tab of kind "web" in
//! `State::sessions` only holds its title and state. WebView2 calls the
//! handlers from the message loop, sometimes in the middle of a call made by
//! Relay: they never touch the application state, they queue it (`later`).

use crate::{tiles, with, AppWindow, Session};
use relay_desktop_core::layout::Rect;
use relay_desktop_core::webfill::{OpenIn, WebOptions, NO_RUNTIME};
use relay_desktop_core::{effective_credential, Credential, DataSource, Entry, Tree};
use std::sync::{Arc, Weak};
use zeroize::Zeroizing;

pub type Area = (i32, i32, i32, i32);

/// Height of the address bar and of the banner (logical pixels, see WebBar).
const BAR: f32 = 36.0;
const BANNER: f32 = 34.0;

/// Where the login of an entry comes from. The password is only read from the
/// vault when a form asks for it, and not kept.
pub enum Secret {
    None,
    /// Typed in the quick connection dialog.
    Typed(Zeroizing<String>),
    Vault(Weak<dyn DataSource>, String),
}

pub struct Login {
    pub username: String,
    pub domain: String,
    pub secret: Secret,
}

impl Login {
    pub fn of(src: &Arc<dyn DataSource>, tree: &Tree, creds: &[Credential], entry: &Entry) -> Login {
        let id = effective_credential(tree, entry);
        Login::with_credential(src, creds.iter().find(|c| Some(&c.id) == id.as_ref()), &entry.username)
    }

    pub fn with_credential(src: &Arc<dyn DataSource>, cred: Option<&Credential>, username: &str) -> Login {
        Login {
            username: cred
                .map(|c| c.username.clone())
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| username.into()),
            domain: cred.map(|c| c.domain.clone()).unwrap_or_default(),
            secret: match cred {
                Some(c) if c.has_password => Secret::Vault(Arc::downgrade(src), c.id.clone()),
                _ => Secret::None,
            },
        }
    }
}

/// Opens a web entry: tab or browser, according to the entry and the Options.
pub fn launch(ui: &AppWindow, entry: &Entry, login: Login, external: bool) {
    let global = with(|s| OpenIn::from_key(s.settings.web_open.as_deref().unwrap_or("")));
    let tab = !external && WebOptions::from_settings(&entry.settings).open.or(global) == OpenIn::Tab;
    let mut note = None;
    if tab {
        if available() {
            if let Err(e) = open(ui, entry, login) {
                with(|s| s.replace_tab = None);
                ui.set_status(format!("Ouverture impossible : {e}").into());
            }
            return;
        }
        note = Some(NO_RUNTIME);
    }
    with(|s| s.replace_tab = None);
    let opened = browse(entry);
    ui.set_status(match (opened, note) {
        (Ok(_), Some(n)) => n.into(),
        (Ok(m), None) => m.into(),
        (Err(e), _) => format!("Ouverture impossible : {e}").into(),
    });
}

fn browse(entry: &Entry) -> Result<String, String> {
    crate::session::open(crate::session::Target {
        kind: relay_desktop_core::Kind::Web,
        host: entry.host.clone(),
        port: entry.port,
        url: relay_desktop_core::webfill::entry_url(&entry.url, &entry.host, entry.port)?,
        username: String::new(),
        domain: String::new(),
        password: None,
    })
}

pub fn is_web(x: &Session) -> bool {
    x.kind == "web"
}

/// Part of the session area `r` left to the page (logical pixels).
pub fn body(r: Rect, banner: bool) -> Rect {
    let h = r.h - BAR - if banner { BANNER } else { 0.0 };
    Rect::new(r.x, r.y + BAR, r.w, h.max(0.0))
}

fn index_of(id: u64) -> Option<i32> {
    with(|s| s.sessions.iter().position(|x| x.id == id).map(|i| i as i32))
}

/// Keyboard shortcuts of the application, pressed in a page.
#[cfg_attr(not(windows), allow(dead_code))]
fn shortcut(ui: &AppWindow, id: u64, key: &str) {
    match key {
        "close-tab" => {
            if let Some(i) = index_of(id) {
                ui.invoke_tab_closed(i);
            }
        }
        "fullscreen" => tiles::full_screen(id),
        _ if !tiles::is_detached(id) => ui.invoke_shortcut(key.into()),
        _ => {}
    }
}

#[cfg(windows)]
mod loader;

#[cfg(windows)]
mod imp;

#[cfg(windows)]
pub use imp::{act, available, focus, has_focus, info, install, reparent, shutdown, sync};

#[cfg(windows)]
use imp::open;

#[cfg(not(windows))]
mod stub {
    use super::*;
    use crate::WebInfo;
    use std::collections::HashMap;

    pub fn available() -> bool {
        false
    }
    pub fn install(_: &AppWindow) -> slint::Timer {
        slint::Timer::default()
    }
    pub fn open(_: &AppWindow, _: &Entry, l: Login) -> Result<(), String> {
        let _ = (l.username, l.domain, l.secret, index_of(0));
        Err("disponible uniquement sous Windows".into())
    }
    pub fn info(_: u64) -> WebInfo {
        WebInfo::default()
    }
    pub fn act(_: &AppWindow, _: u64, _: &str) {}
    pub fn focus(_: u64) {}
    pub fn has_focus(_: u64) -> bool {
        false
    }
    pub fn reparent(_: u64, _: isize) {}
    pub fn sync(_: &AppWindow, _: bool, _: bool, _: bool, _: &HashMap<u64, (Area, bool, bool)>) -> (bool, Option<bool>) {
        (false, None)
    }
    pub fn shutdown() {}
}

#[cfg(not(windows))]
pub use stub::*;

#[cfg(all(test, windows))]
mod tests {
    use super::loader;
    use std::sync::mpsc;
    use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Environment, ICoreWebView2EnvironmentOptions};
    use webview2_com::{wait_with_pump, CoreWebView2EnvironmentOptions, CreateCoreWebView2EnvironmentCompletedHandler};
    use windows::core::HSTRING;

    /// The loader linked in this build creates an environment (CI: static
    /// MSVC loader against the runtime of the Windows image).
    #[test]
    fn loader_creates_an_environment() {
        let version = loader::version().expect("WebView2 runtime installed");
        println!("WebView2 {version}");
        assert!(version.starts_with(|c: char| c.is_ascii_digit()));
        unsafe {
            let _ = windows::Win32::System::Ole::OleInitialize(None);
        }
        let data = std::env::temp_dir().join(format!("relay-webview2-test-{}", std::process::id()));
        let (tx, rx) = mpsc::channel::<Result<ICoreWebView2Environment, String>>();
        let done = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |r, env| {
            let _ = tx.send(r.map_err(|e| e.to_string()).and_then(|()| env.ok_or("no environment".into())));
            Ok(())
        }));
        let options: ICoreWebView2EnvironmentOptions = CoreWebView2EnvironmentOptions::default().into();
        loader::create(&HSTRING::from(data.as_os_str()), &options, &done).expect("loader");
        let env = wait_with_pump(rx).expect("message loop").expect("environment");
        let mut v = windows::core::PWSTR::null();
        unsafe { env.BrowserVersionString(&mut v) }.expect("version");
        assert_eq!(webview2_com::take_pwstr(v), version);
        let _ = std::fs::remove_dir_all(data);
    }
}
