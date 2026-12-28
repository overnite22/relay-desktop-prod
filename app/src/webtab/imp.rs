use super::{body, loader, shortcut, Area, Login, Secret};
use crate::{add_session, close_dialog, features, focus, parent_hwnd, redraw, settings, show_tabs, source, tiles, with};
use crate::{AppWindow, Session, WebInfo};
use relay_desktop_core::layout::Rect;
use relay_desktop_core::nettools as net;
use relay_desktop_core::route::{Router, Way, WebProxy};
use relay_desktop_core::webfill::{self as wf, CertChoice, Done, Found, WebOptions};
use relay_desktop_core::{Entry, SecretField};
use serde_json::{json, Value};
use slint::ComponentHandle;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::rc::Rc;
use std::time::{Duration, Instant};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler, BasicAuthenticationRequestedEventHandler, CallDevToolsProtocolMethodCompletedHandler,
    ContentLoadingEventHandler, CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DocumentTitleChangedEventHandler, DownloadStartingEventHandler,
    FocusChangedEventHandler, HistoryChangedEventHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, ProcessFailedEventHandler, ServerCertificateErrorDetectedEventHandler, SourceChangedEventHandler,
    WindowCloseRequestedEventHandler, ZoomFactorChangedEventHandler,
};
use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, GetKeyState, SetFocus, VK_CONTROL, VK_F11, VK_F4, VK_MENU, VK_SHIFT, VK_TAB};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetParent, GetWindowRect, IsChild, MoveWindow, RegisterClassW, SetParent, ShowWindow,
    SW_HIDE, SW_SHOWNA, WINDOW_EX_STYLE, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
};
use zeroize::Zeroizing;

type Task = Box<dyn FnOnce(&AppWindow)>;
type Password = Result<Zeroizing<String>, String>;
type Revealed = Box<dyn FnOnce(&AppWindow, Password)>;
type Env = Result<ICoreWebView2Environment, String>;

const NOT_LOADED: &str = "La page n'a pas pu être chargée";
/// A login form is looked for during this time after a page is loaded, then
/// the password field of the next step once the name is filled.
const WATCH: Duration = Duration::from_secs(20);
const WATCH_NEXT_STEP: Duration = Duration::from_secs(180);

enum EnvState {
    None,
    Creating(Vec<Box<dyn FnOnce(Env)>>),
    Ready(ICoreWebView2Environment),
}

thread_local! {
    static UI: RefCell<Option<slint::Weak<AppWindow>>> = const { RefCell::new(None) };
    static QUEUE: RefCell<VecDeque<Task>> = const { RefCell::new(VecDeque::new()) };
    static WAITING: RefCell<HashMap<u64, Revealed>> = RefCell::new(HashMap::new());
    /// Engines of the pages opened from here, and through the server.
    static ENVS: RefCell<[EnvState; 2]> = const { RefCell::new([EnvState::None, EnvState::None]) };
    static PROXY: RefCell<Option<WebProxy>> = const { RefCell::new(None) };
    static WEBS: RefCell<HashMap<u64, Rc<WebSession>>> = RefCell::new(HashMap::new());
    /// Untrusted certificates accepted while Relay runs (host, SHA-256).
    static ACCEPTED: RefCell<HashSet<(String, String)>> = RefCell::new(HashSet::new());
}

fn window() -> Option<AppWindow> {
    UI.with(|u| u.borrow().as_ref().and_then(|w| w.upgrade()))
}

/// Runs `f` from the event loop, out of any WebView2 call.
fn later(f: impl FnOnce(&AppWindow) + 'static) {
    QUEUE.with(|q| q.borrow_mut().push_back(Box::new(f)));
    let _ = slint::invoke_from_event_loop(|| {
        while let Some(f) = QUEUE.with(|q| q.borrow_mut().pop_front()) {
            if let Some(ui) = window() {
                f(&ui);
            }
        }
    });
}

fn status(msg: impl Into<slint::SharedString>) {
    let msg = msg.into();
    later(move |ui| ui.set_status(msg));
}

fn text(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut p = PWSTR::null();
    if get(&mut p).is_err() {
        return String::new();
    }
    take_pwstr(p)
}

fn flag(get: impl FnOnce(*mut BOOL) -> windows::core::Result<()>) -> bool {
    let mut b = BOOL(0);
    get(&mut b).is_ok() && b.as_bool()
}

fn wide(s: &str) -> Zeroizing<Vec<u16>> {
    let mut v = Zeroizing::new(Vec::with_capacity(s.len() + 1));
    v.extend(s.encode_utf16());
    v.push(0);
    v
}

pub fn available() -> bool {
    loader::version().is_some()
}

/// Local proxy of the pages that go through the server.
fn proxy<R>(f: impl FnOnce(&WebProxy) -> R) -> Result<R, String> {
    PROXY.with(|p| {
        let mut p = p.borrow_mut();
        if p.is_none() {
            *p = Some(crate::rt().block_on(WebProxy::start())?);
        }
        Ok(f(p.as_ref().unwrap()))
    })
}

/// The WebView2 environment, shared by every tab (one browser process). The
/// proxy is an option of the browser: the pages that go through the server
/// (`relay`) have another one, with its own data folder.
fn environment(relay: bool, then: Box<dyn FnOnce(Env)>) {
    enum Next {
        Use(ICoreWebView2Environment, Box<dyn FnOnce(Env)>),
        Start,
        Wait,
    }
    let next = ENVS.with(|e| {
        let e = &mut e.borrow_mut()[usize::from(relay)];
        match e {
            EnvState::Ready(env) => Next::Use(env.clone(), then),
            EnvState::Creating(v) => {
                v.push(then);
                Next::Wait
            }
            EnvState::None => {
                *e = EnvState::Creating(vec![then]);
                Next::Start
            }
        }
    });
    match next {
        Next::Use(env, then) => then(Ok(env)),
        Next::Wait => {}
        Next::Start => {
            let data = std::env::var_os("LOCALAPPDATA")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(settings::dir)
                .join("Relay")
                .join(if relay { "WebView2-Relay" } else { "WebView2" });
            let done = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |r, env| {
                created(
                    relay,
                    r.map_err(|e| e.message())
                        .and_then(|()| env.ok_or_else(|| "environnement absent".into())),
                );
                Ok(())
            }));
            let options = CoreWebView2EnvironmentOptions::default();
            if relay {
                match proxy(WebProxy::addr) {
                    Ok(a) => unsafe { options.set_additional_browser_arguments(format!("--proxy-server=socks5://{a}")) },
                    Err(e) => return created(relay, Err(e)),
                }
            }
            let options: ICoreWebView2EnvironmentOptions = options.into();
            if let Err(e) = loader::create(&HSTRING::from(data.as_os_str()), &options, &done) {
                created(relay, Err(e.message()));
            }
        }
    }
}

fn created(relay: bool, env: Env) {
    let state = match &env {
        Ok(env) => EnvState::Ready(env.clone()),
        Err(_) => EnvState::None,
    };
    if let EnvState::Creating(waiting) = ENVS.with(|e| std::mem::replace(&mut e.borrow_mut()[usize::from(relay)], state)) {
        for then in waiting {
            then(env.clone());
        }
    }
}

/// Request of a page for a new window, answered when dropped.
struct Popup {
    args: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
}

impl Drop for Popup {
    fn drop(&mut self) {
        unsafe {
            let _ = self.args.SetHandled(true);
            let _ = self.deferral.Complete();
        }
    }
}

/// Untrusted certificate shown to the user.
struct CertAsk {
    url: String,
    host: String,
    sha256: String,
    details: String,
}

pub struct WebSession {
    id: u64,
    /// Entry of the tab ("": quick connection) and its name.
    entry_id: String,
    name: String,
    home: String,
    /// Origin of the entry: the only one its login is given to.
    origin: String,
    profile: String,
    opts: RefCell<WebOptions>,
    login: Rc<Login>,
    host: HWND,
    controller: RefCell<Option<ICoreWebView2Controller>>,
    view: RefCell<Option<ICoreWebView2>>,
    closed: Cell<bool>,
    visible: Cell<bool>,
    area: Cell<Area>,
    screen: Cell<RECT>,
    /// The page has the keyboard (events of the controller).
    focused: Cell<bool>,
    dirty: Cell<bool>,
    url: RefCell<String>,
    title: RefCell<String>,
    /// Navigation in progress, or the last one.
    target: RefCell<String>,
    loading: Cell<bool>,
    loaded: Cell<bool>,
    /// The last navigation succeeded: the page is the one of the address.
    ok: Cell<bool>,
    back: Cell<bool>,
    forward: Cell<bool>,
    zoom: Cell<f64>,
    ask: RefCell<Option<CertAsk>>,
    done: Cell<Done>,
    watch: Cell<Option<Instant>>,
    filling: Cell<Option<Instant>>,
    auth_tries: Cell<u32>,
    /// Page reached through the Relay server.
    relayed: Cell<bool>,
}

fn get(id: u64) -> Option<Rc<WebSession>> {
    WEBS.with(|w| w.borrow().get(&id).cloned())
}

fn all() -> Vec<Rc<WebSession>> {
    WEBS.with(|w| w.borrow().values().cloned().collect())
}

/// Window of the page: WebView2 fills it, Relay places it.
fn host_window(parent: isize) -> Result<HWND, String> {
    unsafe extern "system" fn proc(
        h: HWND,
        m: u32,
        w: windows::Win32::Foundation::WPARAM,
        l: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        // Fails when already registered: harmless.
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("RelayWebHost"),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        });
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("RelayWebHost"),
            w!(""),
            WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            0,
            0,
            1,
            1,
            Some(HWND(parent as *mut c_void)),
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("fenêtre de la page : {e}"))
    }
}

/// Opens the entry in a new tab (or in the tab being reconnected).
pub fn open(ui: &AppWindow, entry: &Entry, login: Login) -> Result<(), String> {
    let home = wf::entry_url(&entry.url, &entry.host, entry.port)?;
    let origin = wf::origin(&home).ok_or("adresse invalide")?;
    let host = host_window(parent_hwnd(ui).ok_or("fenêtre principale introuvable")?)?;
    let source = with(|s| s.settings.last.clone()).unwrap_or_default();
    let address = Entry {
        url: home.clone(),
        ..entry.clone()
    };
    let router = crate::router_of(entry).and_then(|r| net::entry_target(&address).map(|(host, port)| (r, host, port)));
    let web = WebSession::new(
        entry.id.clone(),
        entry.name.clone(),
        home,
        origin,
        wf::profile_name(&source),
        WebOptions::from_settings(&entry.settings),
        Rc::new(login),
        host,
    );
    show(ui, web, entry.id.clone(), None, router);
    Ok(())
}

/// New window asked for by a page: opened in a new tab, linked to its opener.
fn open_popup(ui: &AppWindow, from: &WebSession, popup: Popup) {
    let Some(host) = parent_hwnd(ui).and_then(|p| host_window(p).ok()) else {
        return;
    };
    let web = WebSession::new(
        from.entry_id.clone(),
        from.name.clone(),
        from.home.clone(),
        from.origin.clone(),
        from.profile.clone(),
        from.opts.borrow().clone(),
        from.login.clone(),
        host,
    );
    // No entry id: not reopened by "Reconnecter" or by a workspace.
    web.relayed.set(from.relayed.get());
    show(ui, web, String::new(), Some(popup), None);
}

fn show(ui: &AppWindow, web: Rc<WebSession>, entry_id: String, popup: Option<Popup>, router: Option<(Router, String, u16)>) {
    WEBS.with(|w| w.borrow_mut().insert(web.id, web.clone()));
    let index = with(|s| {
        add_session(
            s,
            Session {
                id: web.id,
                entry_id,
                title: web.name.clone(),
                icon: "web",
                state: "connecting",
                banner: String::new(),
                kind: "web",
                term: None,
                input: None,
                rdp: None,
                pve: None,
                pt: 0.0,
                rec: None,
                player: None,
                files: None,
                replay: None,
            },
        )
    });
    show_tabs(ui);
    ui.set_active_tab(index);
    redraw(ui);
    focus::active_tab(ui);
    ui.set_status(web.opening().into());
    let Some((router, host, port)) = router else {
        return start(&web, popup);
    };
    let id = web.id;
    crate::rt().spawn(async move {
        let reached = router.connect(&host, port).await.map(|(_, way)| way);
        let (r, h) = (router.clone(), host.clone());
        let by_relay = tokio::task::spawn_blocking(move || r.ways(&h)[0] == Way::Relay)
            .await
            .unwrap_or(false);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(web) = get(id) else { return };
            let way = match reached {
                Ok(way) => way,
                Err(e) if by_relay => return web.fail(format!("Page inaccessible : {e}")),
                // The page tells it, or the proxy of Windows reaches the site.
                Err(_) => Way::Direct,
            };
            if way == Way::Relay && proxy(|p| p.add(&host, port, router)).is_ok() {
                web.relayed.set(true);
                status(format!("{} : page par le serveur Relay", web.name));
            }
            start(&web, None);
        });
    });
}

/// Creates the page in the engine of its way.
fn start(web: &Rc<WebSession>, popup: Option<Popup>) {
    let (weak, relay) = (Rc::downgrade(web), web.relayed.get());
    later(move |_| {
        environment(
            relay,
            Box::new(move |env| {
                let Some(web) = weak.upgrade() else { return };
                if let Err(e) = env.and_then(|env| web.create(&env, popup).map_err(|e| e.message())) {
                    web.fail(format!("Moteur web indisponible : {e}"));
                }
            }),
        );
    });
}

macro_rules! event {
    ($handler:ident, $web:expr, |$t:ident, $a:ident| $body:block) => {{
        let weak = Rc::downgrade($web);
        $handler::create(Box::new(move |_, $a| {
            if let (Some($t), Some($a)) = (weak.upgrade(), $a) {
                $body
            }
            Ok(())
        }))
    }};
    ($handler:ident, $web:expr, |$t:ident| $body:block) => {{
        let weak = Rc::downgrade($web);
        $handler::create(Box::new(move |_, _| {
            if let Some($t) = weak.upgrade() {
                $body
            }
            Ok(())
        }))
    }};
}

impl WebSession {
    #[allow(clippy::too_many_arguments)]
    fn new(
        entry_id: String,
        name: String,
        home: String,
        origin: String,
        profile: String,
        opts: WebOptions,
        login: Rc<Login>,
        host: HWND,
    ) -> Rc<WebSession> {
        let id = with(|s| {
            s.next_session += 1;
            s.next_session
        });
        Rc::new(WebSession {
            id,
            entry_id,
            name,
            url: RefCell::new(home.clone()),
            target: RefCell::new(home.clone()),
            home,
            origin,
            profile,
            opts: RefCell::new(opts),
            login,
            host,
            controller: RefCell::new(None),
            view: RefCell::new(None),
            closed: Cell::new(false),
            visible: Cell::new(false),
            area: Cell::new((0, 0, 1, 1)),
            screen: Cell::new(RECT::default()),
            focused: Cell::new(false),
            dirty: Cell::new(false),
            title: RefCell::new(String::new()),
            loading: Cell::new(true),
            loaded: Cell::new(false),
            ok: Cell::new(false),
            back: Cell::new(false),
            forward: Cell::new(false),
            zoom: Cell::new(1.0),
            ask: RefCell::new(None),
            done: Cell::new(Done::default()),
            watch: Cell::new(None),
            filling: Cell::new(None),
            auth_tries: Cell::new(0),
            relayed: Cell::new(false),
        })
    }

    fn opening(&self) -> String {
        format!("Ouverture de {}…", self.name)
    }

    fn view(&self) -> Option<ICoreWebView2> {
        self.view.borrow().clone()
    }

    fn controller(&self) -> Option<ICoreWebView2Controller> {
        self.controller.borrow().clone()
    }

    fn create(self: &Rc<Self>, env: &ICoreWebView2Environment, popup: Option<Popup>) -> windows::core::Result<()> {
        if self.closed.get() {
            return Ok(());
        }
        let env: ICoreWebView2Environment10 = env.cast()?;
        let weak = Rc::downgrade(self);
        let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |r, controller| {
            let Some(web) = weak.upgrade().filter(|w| !w.closed.get()) else {
                if let Some(c) = controller {
                    let _ = unsafe { c.Close() };
                }
                return Ok(());
            };
            let ready = r.and_then(|()| match controller {
                Some(c) => web.ready(c, popup),
                None => Err(windows::Win32::Foundation::E_FAIL.into()),
            });
            if let Err(e) = ready {
                web.fail(format!("Moteur web indisponible : {}", e.message()));
            }
            Ok(())
        }));
        unsafe {
            let options = env.CreateCoreWebView2ControllerOptions()?;
            options.SetProfileName(&HSTRING::from(self.profile.as_str()))?;
            options.SetIsInPrivateModeEnabled(self.opts.borrow().private)?;
            env.CreateCoreWebView2ControllerWithOptions(self.host, &options, &done)
        }
    }

    fn ready(self: &Rc<Self>, controller: ICoreWebView2Controller, popup: Option<Popup>) -> windows::core::Result<()> {
        unsafe {
            let view = controller.CoreWebView2()?;
            let s = view.Settings()?;
            s.SetAreDevToolsEnabled(false)?;
            s.SetAreHostObjectsAllowed(false)?;
            s.SetIsWebMessageEnabled(false)?;
            let s: ICoreWebView2Settings4 = s.cast()?;
            s.SetIsPasswordAutosaveEnabled(false)?;
            s.SetIsGeneralAutofillEnabled(false)?;
            self.page_events(&view)?;
            self.window_events(&controller)?;
            let (_, _, w, h) = self.area.get();
            controller.SetBounds(RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            })?;
            controller.SetIsVisible(self.visible.get())?;
            *self.controller.borrow_mut() = Some(controller);
            *self.view.borrow_mut() = Some(view.clone());
            match popup {
                Some(p) => p.args.SetNewWindow(&view)?,
                None => view.Navigate(&HSTRING::from(self.home.as_str()))?,
            }
        }
        // The keyboard was given to this tab before the page existed.
        let id = self.id;
        later(move |ui| {
            if focus::owner() == focus::Owner::Session && active(ui) == Some(id) {
                focus::active_tab(ui);
            }
        });
        Ok(())
    }

    fn page_events(self: &Rc<Self>, view: &ICoreWebView2) -> windows::core::Result<()> {
        let mut token = 0i64;
        unsafe {
            view.add_NavigationStarting(
                &event!(NavigationStartingEventHandler, self, |t, a| {
                    let url = text(|p| a.Uri(p));
                    if !wf::may_navigate(&url) {
                        a.SetCancel(true)?;
                        status(format!("Adresse bloquée : {}", url.chars().take(120).collect::<String>()));
                    } else {
                        *t.target.borrow_mut() = url;
                        t.loading.set(true);
                        t.changed();
                    }
                }),
                &mut token,
            )?;
            view.add_ContentLoading(
                &event!(ContentLoadingEventHandler, self, |t| {
                    t.done.set(Done::default());
                }),
                &mut token,
            )?;
            view.add_NavigationCompleted(
                &event!(NavigationCompletedEventHandler, self, |t, a| {
                    t.loading.set(false);
                    t.loaded.set(true);
                    let ok = flag(|p| a.IsSuccess(p));
                    t.ok.set(ok);
                    let mut code = 0;
                    if let Ok(a) = a.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                        let _ = a.HttpStatusCode(&mut code);
                    }
                    if ok && code != 401 && code != 407 {
                        t.auth_tries.set(0);
                    }
                    if ok {
                        t.watch_forms();
                    }
                    t.changed();
                }),
                &mut token,
            )?;
            view.add_SourceChanged(
                &event!(SourceChangedEventHandler, self, |t, a| {
                    if let Some(v) = t.view() {
                        *t.url.borrow_mut() = text(|p| v.Source(p));
                    }
                    if !flag(|p| a.IsNewDocument(p)) {
                        t.watch_forms();
                    }
                    t.changed();
                }),
                &mut token,
            )?;
            view.add_HistoryChanged(
                &event!(HistoryChangedEventHandler, self, |t| {
                    if let Some(v) = t.view() {
                        t.back.set(flag(|p| v.CanGoBack(p)));
                        t.forward.set(flag(|p| v.CanGoForward(p)));
                    }
                    t.changed();
                }),
                &mut token,
            )?;
            view.add_DocumentTitleChanged(
                &event!(DocumentTitleChangedEventHandler, self, |t| {
                    if let Some(v) = t.view() {
                        *t.title.borrow_mut() = text(|p| v.DocumentTitle(p));
                    }
                    t.changed();
                }),
                &mut token,
            )?;
            view.add_NewWindowRequested(
                &event!(NewWindowRequestedEventHandler, self, |t, a| {
                    let url = text(|p| a.Uri(p));
                    if !flag(|p| a.IsUserInitiated(p)) || !(url.is_empty() || wf::may_navigate(&url)) {
                        a.SetHandled(true)?;
                        status("Fenêtre surgissante bloquée (ouverte par la page sans clic).");
                    } else {
                        let popup = Popup {
                            deferral: a.GetDeferral()?,
                            args: a,
                        };
                        later(move |ui| open_popup(ui, &t, popup));
                    }
                }),
                &mut token,
            )?;
            view.add_WindowCloseRequested(
                &event!(WindowCloseRequestedEventHandler, self, |t| {
                    let id = t.id;
                    later(move |ui| shortcut(ui, id, "close-tab"));
                }),
                &mut token,
            )?;
            view.add_ProcessFailed(
                &event!(ProcessFailedEventHandler, self, |t, a| {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    a.ProcessFailedKind(&mut kind)?;
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                        let gone = ENVS.with(|e| {
                            let e = &mut e.borrow_mut()[usize::from(t.relayed.get())];
                            matches!(e, EnvState::Ready(_)).then(|| std::mem::replace(e, EnvState::None))
                        });
                        drop(gone);
                        t.fail("Le moteur web s'est arrêté.".into());
                    } else if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                        t.fail("La page s'est arrêtée de façon inattendue.".into());
                    }
                }),
                &mut token,
            )?;
            view.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
                &event!(DownloadStartingEventHandler, self, |t, a| {
                    let deferral = a.GetDeferral()?;
                    let _ = t;
                    later(move |ui| {
                        save_as(ui, &a);
                        let _ = deferral.Complete();
                    });
                }),
                &mut token,
            )?;
            view.cast::<ICoreWebView2_10>()?.add_BasicAuthenticationRequested(
                &event!(BasicAuthenticationRequestedEventHandler, self, |t, a| {
                    t.authenticate(a)?;
                }),
                &mut token,
            )?;
            view.cast::<ICoreWebView2_14>()?.add_ServerCertificateErrorDetected(
                &event!(ServerCertificateErrorDetectedEventHandler, self, |t, a| {
                    t.certificate(&a)?;
                }),
                &mut token,
            )
        }
    }

    fn window_events(self: &Rc<Self>, c: &ICoreWebView2Controller) -> windows::core::Result<()> {
        let mut token = 0i64;
        unsafe {
            c.add_GotFocus(&event!(FocusChangedEventHandler, self, |t| { t.focused.set(true) }), &mut token)?;
            c.add_LostFocus(&event!(FocusChangedEventHandler, self, |t| { t.focused.set(false) }), &mut token)?;
            c.add_ZoomFactorChanged(
                &event!(ZoomFactorChangedEventHandler, self, |t| {
                    if let Some(c) = t.controller() {
                        let mut z = 1.0;
                        c.ZoomFactor(&mut z)?;
                        t.zoom.set(z);
                    }
                    t.changed();
                }),
                &mut token,
            )?;
            c.add_AcceleratorKeyPressed(
                &event!(AcceleratorKeyPressedEventHandler, self, |t, a| {
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                    let mut key = 0u32;
                    a.KeyEventKind(&mut kind)?;
                    a.VirtualKey(&mut key)?;
                    let down = |k: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| GetKeyState(k.0.into()) < 0;
                    let is = |k: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| key == u32::from(k.0);
                    let ctrl = down(VK_CONTROL) && !down(VK_MENU);
                    let action = if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN {
                        None
                    } else if ctrl && is(VK_TAB) {
                        Some(if down(VK_SHIFT) { "prev-tab" } else { "next-tab" })
                    } else if ctrl && (key == u32::from(b'W') || is(VK_F4)) {
                        Some("close-tab")
                    } else if is(VK_F11) && tiles::is_detached(t.id) {
                        Some("fullscreen")
                    } else {
                        None
                    };
                    if let Some(action) = action {
                        a.SetHandled(true)?;
                        let id = t.id;
                        later(move |ui| shortcut(ui, id, action));
                    }
                }),
                &mut token,
            )
        }
    }

    /// Something shown in the tab or its address bar changed.
    fn changed(&self) {
        if !self.dirty.replace(true) {
            let id = self.id;
            later(move |ui| refresh(ui, id));
        }
    }

    /// The page is lost: message and "Reconnecter".
    fn fail(&self, msg: String) {
        let id = self.id;
        self.loading.set(false);
        later(move |ui| {
            with(|s| {
                if let Some(x) = s.sessions.iter_mut().find(|x| x.id == id) {
                    x.state = "closed";
                    x.banner = msg.clone();
                }
            });
            ui.set_status(msg.into());
            show_tabs(ui);
            redraw(ui);
        });
    }

    /// Automatic filling: looks for a login form for a while.
    fn watch_forms(&self) {
        if self.opts.borrow().auto_fill {
            self.watch.set(Some(Instant::now() + WATCH));
        }
    }

    // Same methods as RdpSession.

    /// Places the page (client pixels) and shows / hides it; true when it has
    /// just been hidden. `keyboard`: takes the focus when shown.
    pub fn place(&self, area: Area, visible: bool, keyboard: bool) -> bool {
        let was = self.visible.get();
        unsafe {
            if visible {
                if self.area.replace(area) != area || !was {
                    let (w, h) = (area.2.max(1), area.3.max(1));
                    let _ = MoveWindow(self.host, area.0, area.1, w, h, true);
                    if let Some(c) = self.controller() {
                        let _ = c.SetBounds(RECT {
                            left: 0,
                            top: 0,
                            right: w,
                            bottom: h,
                        });
                    }
                }
                // Drop-down lists and tooltips follow the window.
                let mut r = RECT::default();
                if GetWindowRect(self.host, &mut r).is_ok() && self.screen.replace(r) != r {
                    if let Some(c) = self.controller() {
                        let _ = c.NotifyParentWindowPositionChanged();
                    }
                }
            }
            if visible != was {
                let had_focus = was && self.has_focus();
                self.visible.set(visible);
                if let Some(c) = self.controller() {
                    let _ = c.SetIsVisible(visible);
                }
                let _ = ShowWindow(self.host, if visible { SW_SHOWNA } else { SW_HIDE });
                if had_focus {
                    // Never leave the keyboard in a hidden window.
                    let _ = SetFocus(GetParent(self.host).ok());
                } else if visible && keyboard {
                    self.focus();
                }
            }
        }
        was && !visible
    }

    pub fn focus(&self) {
        if self.visible.get() && !self.page_has_focus() {
            unsafe {
                let _ = match self.controller() {
                    Some(c) => c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC),
                    None => SetFocus(Some(self.host)).map(|_| ()),
                };
            }
        }
    }

    pub fn has_focus(&self) -> bool {
        self.visible.get() && (unsafe { GetFocus() } == self.host || self.page_has_focus())
    }

    /// The page itself has the keyboard, not only the window it is placed in.
    fn page_has_focus(&self) -> bool {
        let f = unsafe { GetFocus() };
        // The page belongs to another process: no window of this one may have the focus.
        (f.is_invalid() && self.focused.get()) || unsafe { IsChild(self.host, f) }.as_bool()
    }

    pub fn pointer_inside(&self) -> bool {
        focus::sys::pointer_in(self.host.0 as isize)
    }

    pub fn reparent(&self, parent: isize) {
        unsafe {
            let _ = SetParent(self.host, Some(HWND(parent as *mut c_void)));
        }
    }

    fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        unsafe {
            if self.has_focus() {
                let _ = SetFocus(GetParent(self.host).ok());
            }
            self.view.borrow_mut().take();
            let c = self.controller.borrow_mut().take();
            if let Some(c) = c {
                let _ = c.Close();
            }
            let _ = DestroyWindow(self.host);
        }
    }

    /// HTTP authentication (Basic, Digest, NTLM): answered once with the login
    /// of the entry, only to its origin; WebView2 asks the user otherwise.
    fn authenticate(self: &Rc<Self>, a: ICoreWebView2BasicAuthenticationRequestedEventArgs) -> windows::core::Result<()> {
        let url = text(|p| unsafe { a.Uri(p) });
        if !wf::same_origin(&url, &self.origin) {
            status(format!(
                "{} demande une authentification : ce n'est pas l'adresse de l'entrée, son identifiant n'est pas envoyé.",
                wf::origin(&url).unwrap_or_default()
            ));
            return Ok(());
        }
        if matches!(self.login.secret, Secret::None) {
            return Ok(());
        }
        if self.auth_tries.replace(self.auth_tries.get() + 1) > 0 {
            status("Identifiant de l'entrée refusé par le serveur : saisissez-le.");
            return Ok(());
        }
        let challenge = text(|p| unsafe { a.Challenge(p) });
        let user = wf::auth_user(&challenge, &self.login.username, &self.login.domain);
        let deferral = unsafe { a.GetDeferral() }?;
        reveal(&self.login, move |ui, r| {
            match r {
                Ok(pass) => unsafe {
                    if let Ok(answer) = a.Response() {
                        let _ = answer.SetUserName(&HSTRING::from(user));
                        let _ = answer.SetPassword(PCWSTR(wide(&pass).as_ptr()));
                    }
                    ui.set_status("Authentification HTTP avec l'identifiant de l'entrée.".into());
                },
                Err(e) => ui.set_status(format!("Identifiant illisible : {e}").into()),
            }
            let _ = unsafe { deferral.Complete() };
        });
        Ok(())
    }

    /// Certificate Windows does not trust: refused, unless it was accepted for
    /// this entry or while Relay runs; the user is asked about that of the page.
    fn certificate(self: &Rc<Self>, a: &ICoreWebView2ServerCertificateErrorDetectedEventArgs) -> windows::core::Result<()> {
        let url = text(|p| unsafe { a.RequestUri(p) });
        let cert = unsafe { a.ServerCertificate() }?;
        let host = wf::host(&url).unwrap_or_default();
        let sha256 = wf::cert_sha256(&text(|p| unsafe { cert.ToPemEncoding(p) })).unwrap_or_default();
        let key = (host.clone(), sha256.clone());
        let on_host = wf::host(&self.origin).as_deref() == Some(host.as_str());
        let choice = if sha256.is_empty() {
            CertChoice::Ask
        } else if ACCEPTED.with(|a| a.borrow().contains(&key)) {
            CertChoice::Accept
        } else {
            wf::cert_choice(&self.opts.borrow(), on_host, &sha256)
        };
        if choice != CertChoice::Ask {
            ACCEPTED.with(|a| a.borrow_mut().insert(key));
            if choice == CertChoice::AcceptAndPin {
                let web = self.clone();
                later(move |ui| web.pin(ui, sha256));
            }
            self.changed();
            return unsafe { a.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_ALWAYS_ALLOW) };
        }
        unsafe { a.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL) }?;
        if !wf::same_origin(&url, &self.target.borrow()) {
            status(format!("Contenu de {host} bloqué : certificat non vérifié."));
            return Ok(());
        }
        let mut why = COREWEBVIEW2_WEB_ERROR_STATUS::default();
        let (mut from, mut to) = (0.0, 0.0);
        unsafe {
            let _ = a.ErrorStatus(&mut why);
            let _ = cert.ValidFrom(&mut from);
            let _ = cert.ValidTo(&mut to);
        }
        let why = match why {
            COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT => "il est établi pour un autre nom",
            COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED => "il est expiré ou pas encore valable",
            COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED => "il a été révoqué",
            _ => "son émetteur n'est pas reconnu (auto-signé)",
        };
        let details = format!(
            "Motif : {why}.\nSujet : {}\nÉmetteur : {}\nValable du {} au {}\nEmpreinte SHA-256 : {sha256}",
            text(|p| unsafe { cert.Subject(p) }),
            text(|p| unsafe { cert.Issuer(p) }),
            wf::cert_date(from),
            wf::cert_date(to)
        );
        *self.ask.borrow_mut() = Some(CertAsk {
            url: self.target.borrow().clone(),
            host,
            sha256,
            details,
        });
        Ok(())
    }

    fn ask_certificate(self: &Rc<Self>, ui: &AppWindow) {
        let Some(q) = self.ask.borrow_mut().take() else { return };
        let known = self.opts.borrow().cert_sha256.clone();
        let on_host = wf::host(&self.origin).as_deref() == Some(q.host.as_str());
        let changed = if on_host && !known.is_empty() {
            format!("\n\nATTENTION : ce n'est pas le certificat accepté auparavant pour cette entrée.\nAncienne empreinte : {known}")
        } else {
            String::new()
        };
        let scope = if on_host {
            "ce choix est mémorisé pour l'entrée"
        } else {
            "ce choix vaut jusqu'à la fermeture de Relay"
        };
        let message = format!(
            "Le certificat de {} n'est pas vérifié par Windows.\n\n{}{changed}\n\n\
             Continuez seulement si vous reconnaissez cette empreinte ; sinon, quelqu'un intercepte peut-être la connexion. \
             Si vous continuez, {scope}.",
            q.host, q.details
        );
        let web = Rc::downgrade(self);
        features::confirm_as(ui, message, "Continuer", move |ui| {
            close_dialog(ui);
            let Some(web) = web.upgrade() else { return };
            ACCEPTED.with(|a| a.borrow_mut().insert((q.host, q.sha256.clone())));
            if on_host {
                web.pin(ui, q.sha256);
            }
            if let Some(v) = web.view() {
                let _ = unsafe { v.Navigate(&HSTRING::from(q.url)) };
            }
        });
    }

    /// Remembers the accepted certificate in the entry (`ignoreCert`, `certSha256`).
    fn pin(&self, ui: &AppWindow, sha256: String) {
        {
            let mut o = self.opts.borrow_mut();
            o.ignore_cert = Some(true);
            o.cert_sha256 = sha256.clone();
        }
        let entry = with(|s| s.tree.entries.iter().find(|e| e.id == self.entry_id).cloned());
        let (Some(mut e), Some(src)) = (entry, source()) else {
            return ui.set_status(format!("Certificat non vérifié accepté jusqu'à la fermeture de Relay : {sha256}").into());
        };
        let mut o = WebOptions::from_settings(&e.settings);
        o.ignore_cert = Some(true);
        o.cert_sha256 = sha256.clone();
        o.apply(&mut e.settings);
        crate::bg(
            ui,
            "Enregistrement du certificat accepté…",
            move || src.save_entry(&e),
            move |ui, r| match r {
                Ok(saved) => {
                    with(|s| {
                        if let Some(e) = s.tree.entries.iter_mut().find(|e| e.id == saved.id) {
                            *e = saved;
                        }
                    });
                    ui.set_status(format!("Certificat non vérifié accepté pour cette entrée : {sha256}").into());
                }
                Err(e) => ui.set_status(format!("Certificat accepté jusqu'à la fermeture de Relay (entrée non modifiée : {e})").into()),
            },
        );
    }
}

/// "Enregistrer sous" of a download; the progress is shown by WebView2.
fn save_as(ui: &AppWindow, a: &ICoreWebView2DownloadStartingEventArgs) {
    let proposed = std::path::PathBuf::from(text(|p| unsafe { a.ResultFilePath(p) }));
    let mut dlg = rfd::FileDialog::new()
        .set_title("Enregistrer le téléchargement")
        .set_parent(&ui.window().window_handle());
    if let Some(name) = proposed.file_name() {
        dlg = dlg.set_file_name(name.to_string_lossy());
    }
    if let Some(dir) = proposed.parent().filter(|d| d.is_dir()) {
        dlg = dlg.set_directory(dir);
    }
    unsafe {
        match dlg.save_file() {
            Some(path) => {
                let _ = a.SetResultFilePath(&HSTRING::from(path.as_os_str()));
                ui.set_status(format!("Téléchargement vers {}", path.display()).into());
            }
            None => {
                let _ = a.SetCancel(true);
                ui.set_status("Téléchargement annulé".into());
            }
        }
    }
}

/// Password of the entry, read from the vault now.
fn reveal(login: &Login, done: impl FnOnce(&AppWindow, Password) + 'static) {
    let (src, id) = match &login.secret {
        Secret::None => return later(move |ui| done(ui, Err("aucun mot de passe".into()))),
        Secret::Typed(p) => {
            let p = p.clone();
            return later(move |ui| done(ui, Ok(p)));
        }
        Secret::Vault(src, id) => match src.upgrade() {
            Some(src) => (src, id.clone()),
            None => return later(move |ui| done(ui, Err("la source de cette entrée n'est plus ouverte".into()))),
        },
    };
    let token = WAITING.with(|w| {
        let mut w = w.borrow_mut();
        let token = w.keys().max().map_or(0, |k| k + 1);
        w.insert(token, Box::new(done));
        token
    });
    std::thread::spawn(move || {
        let r = src
            .reveal(&id, SecretField::Password)
            .map(Zeroizing::new)
            .map_err(|e| e.to_string());
        drop(src);
        let _ = slint::invoke_from_event_loop(move || {
            if let (Some(f), Some(ui)) = (WAITING.with(|w| w.borrow_mut().remove(&token)), window()) {
                f(&ui, r);
            }
        });
    });
}

/// Call of the DevTools protocol; `None` when it failed (page gone…).
fn cdp(view: &ICoreWebView2, method: PCWSTR, params: PCWSTR, done: impl FnOnce(Option<Value>) + 'static) {
    let done = Rc::new(Cell::new(Some(done)));
    let d = done.clone();
    let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |r, json| {
        if let Some(f) = d.take() {
            f(r.ok().and_then(|()| serde_json::from_str(&json).ok()));
        }
        Ok(())
    }));
    if unsafe { view.CallDevToolsProtocolMethod(method, params, &handler) }.is_err() {
        if let Some(f) = done.take() {
            f(None);
        }
    }
}

/// One search and filling of the login form.
#[derive(Clone)]
struct Run {
    web: Rc<WebSession>,
    view: ICoreWebView2,
    manual: bool,
}

impl Run {
    fn call(&self, method: PCWSTR, params: &str, done: impl FnOnce(Option<Value>) + 'static) {
        cdp(&self.view, method, PCWSTR(HSTRING::from(params).as_ptr()), done);
    }

    fn say(&self, msg: &str) {
        if self.manual {
            status(msg);
        }
    }

    fn end(&self) {
        self.web.filling.set(None);
    }

    fn release(&self, handle: String) {
        self.call(w!("Runtime.releaseObject"), &json!({ "objectId": handle }).to_string(), |_| {});
    }

    /// Looks into the next frame, down to the one with the password field.
    fn search(self, mut left: VecDeque<String>, best: Option<(String, Found)>) {
        let next = if best.as_ref().is_some_and(|(_, f)| f.pass) {
            None
        } else {
            left.pop_front()
        };
        let Some(frame) = next else {
            return self.decide(best);
        };
        let world = json!({"frameId": frame, "worldName": "relay", "grantUniveralAccess": false}).to_string();
        let run = self.clone();
        self.call(w!("Page.createIsolatedWorld"), &world, move |r| {
            let Some(context) = r.and_then(|r| r["executionContextId"].as_i64()) else {
                return run.search(left, best);
            };
            let detect = wf::detect_params(&run.web.opts.borrow(), context);
            let run2 = run.clone();
            run.call(w!("Runtime.evaluate"), &detect, move |r| {
                let Some(handle) = r.and_then(|r| r["result"]["objectId"].as_str().map(str::to_owned)) else {
                    return run2.search(left, best);
                };
                let run3 = run2.clone();
                run2.call(w!("Runtime.callFunctionOn"), &wf::summary_params(&handle), move |r| {
                    let found = r.as_ref().and_then(wf::found).filter(|f| f.origin == run3.web.origin);
                    let better = found.as_ref().is_some_and(|f| f.pass || best.is_none());
                    let best = match (found, best) {
                        (Some(f), old) if better => {
                            if let Some((h, _)) = old {
                                run3.release(h);
                            }
                            Some((handle, f))
                        }
                        (_, old) => {
                            run3.release(handle);
                            old
                        }
                    };
                    run3.search(left, best);
                });
            });
        });
    }

    fn decide(self, best: Option<(String, Found)>) {
        let Some((handle, found)) = best else {
            self.say("La page ne répond pas : réessayez une fois qu'elle est chargée.");
            return self.end();
        };
        if found.bad_selector {
            status("Sélecteur CSS de l'entrée invalide : aucun champ rempli.");
        }
        let login = &self.web.login;
        let (has_user, has_pass) = (!login.username.is_empty(), !matches!(login.secret, Secret::None));
        let want = wf::plan(&found, self.web.done.get(), self.manual, has_user, has_pass);
        if !want.user && !want.pass {
            self.say(if !has_user && !has_pass {
                "Aucun identifiant n'est associé à cette entrée."
            } else if found.user || found.pass {
                "Les champs de cette page ne correspondent pas à l'identifiant de l'entrée (mot de passe absent du coffre ?)."
            } else {
                "Aucun champ d'identification trouvé : précisez les sélecteurs CSS dans l'entrée (onglet « Page web »)."
            });
            self.release(handle);
            return self.end();
        }
        // Proxmox: the realm is chosen first, in its own list.
        if let (true, true, (_, Some(realm))) = (want.user, found.realm, wf::split_realm(&login.username)) {
            let run = self.clone();
            return self.call(w!("Runtime.evaluate"), &wf::realm_params(realm), move |r| {
                match r.as_ref().and_then(|r| r["result"]["value"].as_str()) {
                    Some("wait") => {
                        run.web.watch.set(Some(Instant::now() + WATCH));
                        run.release(handle);
                        run.end();
                    }
                    answer => {
                        let user = &run.web.login.username;
                        let user = if answer == Some("ok") { wf::split_realm(user).0 } else { user };
                        let user = user.to_string();
                        run.fill(handle, want, user);
                    }
                }
            });
        }
        let user = login.username.clone();
        self.fill(handle, want, user);
    }

    fn fill(self, handle: String, want: Done, user: String) {
        let user = want.user.then_some(user);
        if !want.pass {
            return self.put(handle, user, None);
        }
        let web = self.web.clone();
        reveal(&web.login, move |ui, r| match r {
            Ok(pass) => self.put(handle, user, Some(pass)),
            Err(e) => {
                ui.set_status(format!("Identifiant illisible : {e}").into());
                self.web.watch.set(None);
                self.release(handle);
                self.end();
            }
        });
    }

    fn put(self, handle: String, user: Option<String>, pass: Option<Zeroizing<String>>) {
        let wanted_pass = pass.is_some();
        let params = wf::fill_params(&handle, &self.web.origin, user.as_deref(), pass.as_ref().map(|p| p.as_str()));
        let run = self.clone();
        cdp(&self.view, w!("Runtime.callFunctionOn"), PCWSTR(params.as_ptr()), move |r| {
            let web = &run.web;
            let filled = r.as_ref().and_then(wf::filled).unwrap_or_default();
            let done = web.done.get();
            web.done.set(Done {
                user: done.user || filled.user,
                pass: done.pass || filled.pass,
            });
            if filled.pass {
                web.watch.set(None);
                status("Identifiant rempli dans la page.");
            } else if filled.user {
                if !matches!(web.login.secret, Secret::None) {
                    web.watch.set(Some(Instant::now() + WATCH_NEXT_STEP));
                }
                status("Utilisateur rempli ; le mot de passe le sera quand la page le demandera.");
            } else if run.manual || wanted_pass {
                status("La page a refusé le remplissage.");
            }
            run.release(handle);
            run.end();
        });
    }
}

/// Looks for the login form of the page and fills it, if its origin is that of
/// the entry.
fn fill(web: &Rc<WebSession>, manual: bool) {
    if web.filling.get().is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
        return;
    }
    let Some(view) = web.view() else { return };
    let here = text(|p| unsafe { view.Source(p) });
    if !wf::same_origin(&here, &web.origin) {
        if manual {
            status(format!(
                "Remplissage refusé : la page affichée ({}) n'est pas à l'adresse de l'entrée ({}).",
                wf::origin(&here).unwrap_or_else(|| "sans adresse".into()),
                web.origin
            ));
        }
        return;
    }
    web.filling.set(Some(Instant::now()));
    let run = Run {
        web: web.clone(),
        view,
        manual,
    };
    let first = run.clone();
    run.call(w!("Page.getFrameTree"), "{}", move |r| {
        let frames = r.map(|r| wf::frames(&r, &first.web.origin)).unwrap_or_default();
        first.search(frames.into(), None);
    });
}

/// Session of the active tab.
fn active(ui: &AppWindow) -> Option<u64> {
    let i = usize::try_from(ui.get_active_tab()).ok()?;
    with(|s| s.sessions.get(i).map(|x| x.id))
}

fn refresh(ui: &AppWindow, id: u64) {
    let Some(web) = get(id) else { return };
    web.dirty.set(false);
    let title = wf::tab_title(&web.name, &web.title.borrow());
    let state = if web.loaded.get() { "connected" } else { "connecting" };
    let tabs = with(|s| {
        s.sessions.iter_mut().find(|x| x.id == id).is_some_and(|x| {
            let state = if x.state == "closed" { x.state } else { state };
            let changed = x.title != title || x.state != state;
            x.title = title;
            x.state = state;
            changed
        })
    });
    let shown = ui.get_status();
    if web.loaded.get() && (shown == web.opening().as_str() || shown == NOT_LOADED) {
        ui.set_status(if web.ok.get() { "Page ouverte" } else { NOT_LOADED }.into());
    }
    if tabs {
        show_tabs(ui);
    }
    redraw(ui);
}

/// Address bar of the session `id`.
pub fn info(id: u64) -> WebInfo {
    let Some(web) = get(id) else {
        return WebInfo::default();
    };
    let url = web.url.borrow().clone();
    let accepted = wf::host(&url).is_some_and(|h| ACCEPTED.with(|a| a.borrow().iter().any(|(x, _)| *x == h)));
    WebInfo {
        secure: match url.starts_with("https://") {
            _ if !web.ok.get() => 3,
            true if accepted => 2,
            true => 1,
            false => 0,
        },
        url: url.into(),
        back: web.back.get(),
        forward: web.forward.get(),
        loading: web.loading.get(),
        zoom: format!("{} %", (web.zoom.get() * 100.0).round()).into(),
        can_fill: !web.login.username.is_empty() || !matches!(web.login.secret, Secret::None),
    }
}

/// Buttons of the address bar.
pub fn act(ui: &AppWindow, id: u64, action: &str) {
    let Some(web) = get(id) else { return };
    let url = web.url.borrow().clone();
    if let (Some(v), Some(c)) = (web.view(), web.controller()) {
        unsafe {
            let _ = match action {
                "back" => v.GoBack(),
                "forward" => v.GoForward(),
                "reload" if web.loading.get() => v.Stop(),
                // A refused certificate leaves an empty document behind: reloading it would
                // show a blank page as if it were the site.
                "reload" if !web.ok.get() => {
                    let target = web.target.borrow().clone();
                    let target = if wf::host(&target).is_some() { target } else { web.home.clone() };
                    v.Navigate(&HSTRING::from(target.as_str()))
                }
                "reload" => v.Reload(),
                "home" => v.Navigate(&HSTRING::from(web.home.as_str())),
                "zoom-in" => c.SetZoomFactor(wf::zoom(web.zoom.get(), 1)),
                "zoom-out" => c.SetZoomFactor(wf::zoom(web.zoom.get(), -1)),
                "zoom-reset" => c.SetZoomFactor(1.0),
                _ => Ok(()),
            };
        }
    }
    match action {
        "fill" => fill(&web, true),
        "copy" => {
            let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(url)).is_ok();
            ui.set_status(if ok { "Adresse copiée" } else { "Presse-papiers indisponible" }.into());
        }
        "security" => {
            let host = wf::host(&url).unwrap_or_default();
            let known = ACCEPTED.with(|a| a.borrow().iter().find(|(h, _)| *h == host).map(|(_, f)| f.clone()));
            ui.set_status(
                match known {
                    _ if !web.ok.get() => "Page non chargée : sécurité de la connexion inconnue.".into(),
                    Some(f) => format!("Certificat de {host} non vérifié par Windows, accepté par vous. SHA-256 : {f}"),
                    None if url.starts_with("https://") => format!("Connexion chiffrée à {host}, certificat vérifié par Windows."),
                    None => format!("Connexion NON chiffrée à {host} : les mots de passe circulent en clair."),
                }
                .into(),
            );
        }
        "browser" => {
            let url = if wf::origin(&url).is_some() { url } else { web.home.clone() };
            let e = Entry {
                url,
                ..Entry::new(relay_desktop_core::Kind::Web)
            };
            let msg = super::browse(&e).unwrap_or_else(|e| format!("Ouverture impossible : {e}"));
            return ui.set_status(msg.into());
        }
        _ => {}
    }
    // The click gave the keyboard to the application: back to the page.
    if tiles::is_detached(id) {
        later(move |_| web.focus());
    } else {
        focus::active_tab(ui);
    }
}

pub fn focus(id: u64) {
    if let Some(w) = get(id) {
        w.focus();
    }
}

pub fn has_focus(id: u64) -> bool {
    get(id).is_some_and(|w| w.has_focus())
}

pub fn reparent(id: u64, parent: isize) {
    if let Some(w) = get(id) {
        w.reparent(parent);
    }
}

/// Keeps the pages over their tab, pane or window, like the RDP sessions (see
/// `sync_rdp`). Returns: a page has just been hidden; pointer over the page
/// that has the keyboard, if any.
pub fn sync(
    ui: &AppWindow,
    covered: bool,
    take_focus: bool,
    session_keys: bool,
    slots: &HashMap<u64, (Area, bool, bool)>,
) -> (bool, Option<bool>) {
    let (mut hidden, mut focused) = (false, None);
    let open: HashMap<u64, (bool, bool)> = with(|s| {
        let web = s.sessions.iter().filter(|x| super::is_web(x));
        web.map(|x| (x.id, (x.state != "closed", !x.banner.is_empty()))).collect()
    });
    // Closed tabs, tabs replaced by "Reconnecter".
    for web in all().into_iter().filter(|w| !open.contains_key(&w.id)) {
        WEBS.with(|w| w.borrow_mut().remove(&web.id));
        web.close();
        hidden = true;
    }
    let active = active(ui);
    let scale = ui.window().scale_factor();
    let (x, y, w, h) = with(|s| s.session_area);
    for web in all() {
        let Some(&(live, banner)) = open.get(&web.id) else { continue };
        let detached = tiles::is_detached(web.id);
        let (area, shown, first) = match slots.get(&web.id) {
            Some(slot) => *slot,
            None => {
                let r = tiles::phys(body(Rect::new(x, y, w, h), banner), scale);
                (r, active == Some(web.id) && !covered && r.2 > 0 && r.3 > 0, true)
            }
        };
        if shown && ui.get_dialog().is_empty() {
            web.ask_certificate(ui);
        }
        let shown = shown && live && (detached || ui.get_dialog().is_empty());
        let keyboard = first && !detached && session_keys;
        hidden |= web.place(area, shown, keyboard);
        if shown && keyboard && take_focus {
            web.focus();
        }
        if !detached && web.has_focus() {
            focused = Some(web.pointer_inside());
        }
    }
    (hidden, focused)
}

/// Timer of the automatic filling.
pub fn install(ui: &AppWindow) -> slint::Timer {
    UI.with(|u| *u.borrow_mut() = Some(ui.as_weak()));
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(600), || {
        for web in all() {
            if web.watch.get().is_some_and(|t| t > Instant::now()) && !web.loading.get() {
                fill(&web, false);
            }
        }
    });
    timer
}

/// End of the application: closes the pages while their engine still runs.
pub fn shutdown() {
    let webs: Vec<_> = WEBS.with(|w| w.borrow_mut().drain().map(|(_, w)| w).collect());
    for w in webs {
        w.close();
    }
    QUEUE.with(|q| q.borrow_mut().clear());
    WAITING.with(|w| w.borrow_mut().clear());
    let envs = ENVS.with(|e| e.replace([EnvState::None, EnvState::None]));
    drop(envs);
    PROXY.with(|p| p.borrow_mut().take());
}
