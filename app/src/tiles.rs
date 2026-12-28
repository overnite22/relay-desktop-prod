//! Side-by-side view (2 or 4 sessions in the tab area) and tabs detached into
//! their own window. Sessions keep running while they move: the RDP control is
//! re-parented, terminals and consoles are drawn where they are shown.

use crate::{fit_session, parent_hwnd, redraw, show_tabs, webtab, with, AppWindow, Session, SessionWindow, State, TileInfo};
use relay_desktop_core::layout::{self, Mode, Rect, Tiling};
use slint::{ComponentHandle, Model, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Pane header, pane border and gap between panes (logical pixels).
const HEADER: f32 = 32.0;
const BORDER: f32 = 2.0;
const GAP: f32 = 4.0;
/// A tab released this far from the tab bar is detached.
const DRAG_OUT: f32 = 40.0;

type Slot = ((i32, i32, i32, i32), bool, bool);

struct Win {
    id: u64,
    win: SessionWindow,
    area: (f32, f32, f32, f32),
    /// The RDP control was moved into the window (its handle exists once
    /// the event loop has created it).
    parented: bool,
}

thread_local! {
    static TILING: RefCell<Tiling> = RefCell::new(Tiling::default());
    static WINS: RefCell<Vec<Win>> = const { RefCell::new(Vec::new()) };
    static TILES: Rc<VecModel<TileInfo>> = Rc::new(VecModel::default());
    /// Session receiving the input of a detached window.
    static TARGET: Cell<Option<u64>> = const { Cell::new(None) };
    /// Last RDP rectangle of each pane / window (resolution follows once stable).
    static LAST: RefCell<HashMap<u64, (i32, i32, i32, i32)>> = RefCell::new(HashMap::new());
}

pub fn install(ui: &AppWindow) {
    ui.set_tiles(TILES.with(|m| m.clone()).into());
    let w = ui.as_weak();
    ui.on_tile_focus(move |p| {
        if let Some(ui) = w.upgrade() {
            focus_pane(&ui, p.max(0) as usize);
        }
    });
    let w = ui.as_weak();
    ui.on_tile_assign(move |p, i| {
        if let Some(ui) = w.upgrade() {
            assign(&ui, p.max(0) as usize, i);
        }
    });
    let w = ui.as_weak();
    ui.on_tab_menu(move |i, a| {
        let Some(ui) = w.upgrade() else { return };
        match (a.as_str(), id_at(i)) {
            ("detach", _) => detach(&ui, i, false),
            ("attach", Some(id)) => attach(&ui, id, true),
            ("raise", Some(id)) => raise(id),
            _ => {}
        }
    });
    let w = ui.as_weak();
    ui.on_tab_drag(move |i, y, h| {
        if let Some(ui) = w.upgrade() {
            if layout::dragged_out(y, h, DRAG_OUT) {
                detach(&ui, i, true);
            }
        }
    });
}

/// Ribbon actions handled here ("Disposition" group).
pub fn act(ui: &AppWindow, id: &str) -> bool {
    match id {
        "detach" => detach(ui, ui.get_active_tab(), false),
        _ if id.starts_with("layout-") => set_mode(ui, Mode::from_key(&id[7..])),
        _ => return false,
    }
    true
}

/// Session in a native child window placed over the interface.
fn native(x: &Session) -> bool {
    x.rdp.is_some() || webtab::is_web(x)
}

pub fn is_detached(id: u64) -> bool {
    WINS.with(|w| w.borrow().iter().any(|x| x.id == id))
}

fn tiled() -> bool {
    TILING.with(|t| t.borrow().tiled())
}

fn tiling() -> Tiling {
    TILING.with(|t| t.borrow().clone())
}

fn id_at(i: i32) -> Option<u64> {
    if i < 0 {
        return None;
    }
    with(|s| s.sessions.get(i as usize).map(|x| x.id))
}

fn index_of(id: u64) -> Option<i32> {
    with(|s| s.sessions.iter().position(|x| x.id == id).map(|i| i as i32))
}

fn open_ids(s: &mut State) -> Vec<u64> {
    s.sessions.iter().map(|x| x.id).filter(|&id| !is_detached(id)).collect()
}

/// Index of the session receiving the input of a detached window.
pub fn target(s: &State) -> Option<i32> {
    TARGET
        .with(|t| t.get())
        .and_then(|id| s.sessions.iter().position(|x| x.id == id))
        .map(|i| i as i32)
}

/// Clears the input target while the main window is drawn (restored on drop).
pub struct Suspend(Option<u64>);

pub fn suspend_target() -> Suspend {
    Suspend(TARGET.with(|t| t.take()))
}

impl Drop for Suspend {
    fn drop(&mut self) {
        TARGET.with(|t| t.set(self.0));
    }
}

/// Runs the main window handler `f` for the session of a detached window.
fn for_session(ui: &slint::Weak<AppWindow>, id: u64, f: impl FnOnce(&AppWindow)) {
    let Some(ui) = ui.upgrade() else { return };
    let prev = TARGET.with(|t| t.replace(Some(id)));
    f(&ui);
    TARGET.with(|t| t.set(prev));
}

/// The session is drawn outside the tab (pane or window).
pub fn shown(id: u64) -> bool {
    is_detached(id) || TILING.with(|t| t.borrow().tiled() && t.borrow().pane_of(id).is_some())
}

/// A console is shown in a pane or a window (refreshed by the frame timer).
pub fn any_console() -> bool {
    let ids: Vec<u64> = with(|s| s.sessions.iter().filter(|x| x.pve.is_some()).map(|x| x.id).collect());
    ids.into_iter().any(shown)
}

/// The active tab is drawn by this module (side-by-side view, detached tab).
pub fn takes_active(ui: &AppWindow) -> bool {
    tiled() || id_at(ui.get_active_tab()).is_some_and(is_detached)
}

fn frame(x: &Session) -> slint::Image {
    x.pve
        .as_ref()
        .and_then(|c| c.frame.lock().unwrap().image())
        .or_else(|| x.term.as_ref().map(|t| t.lock().unwrap().render()))
        .map(slint::Image::from_rgba8)
        .unwrap_or_default()
}

fn client_cursor(x: &Session) -> bool {
    x.pve.as_ref().is_some_and(|c| c.frame.lock().unwrap().cursor.is_some())
}

fn set_mode(ui: &AppWindow, mode: Mode) {
    let active = ui.get_active_tab();
    let open = with(open_ids);
    let focused = id_at(active).filter(|id| !is_detached(*id)).or(open.first().copied());
    TILING.with(|t| t.borrow_mut().set_mode(mode, &open, focused));
    ui.set_tiled(mode != Mode::Tabs);
    if let Some(i) = focused.and_then(index_of) {
        ui.set_active_tab(i);
    }
    let p = TILING.with(|t| t.borrow().focus);
    ui.set_status(
        match mode {
            Mode::Tabs => "Disposition : onglets",
            Mode::Columns => "Disposition : 2 sessions côte à côte",
            Mode::Rows => "Disposition : 2 sessions l'une au-dessus de l'autre",
            Mode::Grid => "Disposition : mosaïque de 4 sessions",
        }
        .into(),
    );
    refresh(ui);
    if mode != Mode::Tabs {
        focus_pane(ui, p);
    }
}

/// After a layout change: terminals fitted, images drawn, RDP windows placed.
fn refresh(ui: &AppWindow) {
    crate::fit_terminal(ui);
    crate::focus::sync_soon(ui);
}

fn focus_pane(ui: &AppWindow, p: usize) {
    let id = TILING.with(|t| {
        let mut t = t.borrow_mut();
        if p < t.panes.len() {
            t.focus = p;
        }
        t.focused()
    });
    let rdp = id.is_some_and(|id| with(|s| s.sessions.iter().any(|x| x.id == id && native(x))));
    if !rdp {
        crate::focus::claim(ui);
    }
    match id.and_then(index_of) {
        Some(i) if i != ui.get_active_tab() => {
            ui.set_active_tab(i);
            ui.invoke_tab_activated(i);
        }
        Some(_) if rdp => ui.invoke_tab_activated(ui.get_active_tab()),
        _ => redraw(ui),
    }
}

fn assign(ui: &AppWindow, p: usize, i: i32) {
    let id = id_at(i);
    if let Some(id) = id.filter(|id| is_detached(*id)) {
        attach(ui, id, false);
    }
    let focused = TILING.with(|t| {
        let mut t = t.borrow_mut();
        t.assign(p, id);
        if t.focused().is_none() {
            t.focus = t.panes.iter().position(|x| x.is_some()).unwrap_or(p);
        }
        t.focused()
    });
    ui.set_active_tab(focused.and_then(index_of).unwrap_or(-1));
    refresh(ui);
}

/// The active tab is shown: its pane is focused, or the focused pane (an empty
/// one first) shows it — a session just opened, Ctrl+Tab…
fn follow_active(ui: &AppWindow) {
    if !tiled() {
        return;
    }
    let Some(id) = id_at(ui.get_active_tab()).filter(|id| !is_detached(*id)) else {
        return;
    };
    TILING.with(|t| {
        let mut t = t.borrow_mut();
        if t.pane_of(id).is_none() {
            if let Some(p) = t.panes.iter().position(|x| x.is_none()) {
                t.focus = p;
            }
        }
        t.show(id);
    });
}

/// Tab clicked: a detached session brings its window forward.
pub fn activated(ui: &AppWindow, i: i32) {
    if let Some(id) = id_at(i).filter(|id| is_detached(*id)) {
        raise(id);
    }
    follow_active(ui);
}

/// A tab was closed (session `id`).
pub fn closed(ui: &AppWindow, id: u64) {
    if let Some(w) = take_window(id) {
        drop_window(w);
    }
    LAST.with(|l| l.borrow_mut().remove(&id));
    let open = with(open_ids);
    let focused = TILING.with(|t| {
        let mut t = t.borrow_mut();
        t.remove(id, &open);
        t.tiled().then(|| t.focused()).flatten()
    });
    if let Some(i) = focused.and_then(index_of) {
        ui.set_active_tab(i);
    }
    if tiled() {
        refresh(ui);
    }
}

/// Draws the panes and the detached windows.
pub fn draw(ui: &AppWindow) {
    follow_active(ui);
    if tiled() {
        let t = tiling();
        let (_, _, w, h) = with(|s| s.session_area);
        let rects = layout::rects(t.mode, Rect::new(0.0, 0.0, w, h), GAP);
        let rows: Vec<TileInfo> = with(|s| {
            t.panes
                .iter()
                .zip(&rects)
                .enumerate()
                .map(|(p, (id, r))| {
                    let i = id.and_then(|id| s.sessions.iter().position(|x| x.id == id));
                    let x = i.map(|i| &s.sessions[i]);
                    TileInfo {
                        idx: i.map_or(-1, |i| i as i32),
                        title: x.map(|x| x.title.clone()).unwrap_or_default().into(),
                        kind: x.map_or("", |x| x.kind).into(),
                        state: x.map_or("", |x| x.state).into(),
                        banner: x.map(|x| x.banner.clone()).unwrap_or_default().into(),
                        closed: x.is_some_and(|x| x.state == "closed"),
                        image: x.map(frame).unwrap_or_default(),
                        cursor: x.is_some_and(client_cursor),
                        web: id.filter(|_| x.is_some_and(webtab::is_web)).map(webtab::info).unwrap_or_default(),
                        focused: p == t.focus,
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                    }
                })
                .collect()
        });
        TILES.with(|m| {
            if m.row_count() != rows.len() {
                m.set_vec(rows);
            } else {
                for (i, r) in rows.into_iter().enumerate() {
                    m.set_row_data(i, r);
                }
            }
        });
    }
    let wins: Vec<(u64, SessionWindow)> = WINS.with(|w| w.borrow().iter().map(|x| (x.id, x.win.clone_strong())).collect());
    for (id, win) in wins {
        let Some((title, kind, banner, closed, image, cursor)) = with(|s| {
            s.sessions.iter().find(|x| x.id == id).map(|x| {
                (
                    x.title.clone(),
                    x.kind,
                    x.banner.clone(),
                    x.state == "closed",
                    frame(x),
                    client_cursor(x),
                )
            })
        }) else {
            continue;
        };
        win.set_session_title(title.into());
        win.set_kind(kind.into());
        if kind == "web" {
            win.set_web(webtab::info(id));
        }
        win.set_banner(banner.into());
        win.set_closed(closed);
        win.set_image(image);
        win.set_client_cursor(cursor);
        win.set_scale(ui.get_scale());
    }
}

/// Session choices of the pane headers (tab order, "" = empty pane).
pub fn tabs_changed(ui: &AppWindow) {
    let titles: Vec<String> = with(|s| s.sessions.iter().map(|x| x.title.clone()).collect());
    ui.set_tile_choices(crate::strings(std::iter::once(String::new()).chain(titles).collect()));
}

/// Fits the terminals of the panes and windows to their size.
pub fn fit(ui: &AppWindow, scale: f32) {
    let mut sizes: Vec<(u64, f32, f32)> = Vec::new();
    if tiled() && ui.get_active_tab() >= 0 {
        let t = tiling();
        let (_, _, w, h) = with(|s| s.session_area);
        for (id, r) in t.panes.iter().zip(layout::rects(t.mode, Rect::new(0.0, 0.0, w, h), GAP)) {
            if let Some(id) = id {
                let b = r.inset(HEADER, BORDER);
                sizes.push((*id, b.w, b.h));
            }
        }
    }
    WINS.with(|w| sizes.extend(w.borrow().iter().filter(|x| x.area.2 > 0.0).map(|x| (x.id, x.area.2, x.area.3))));
    with(|s| {
        for (id, w, h) in sizes {
            if let Some(x) = s.sessions.iter_mut().find(|x| x.id == id) {
                fit_session(x, w, h, scale);
            }
        }
    });
}

pub fn phys(r: Rect, scale: f32) -> (i32, i32, i32, i32) {
    (
        (r.x * scale).round() as i32,
        (r.y * scale).round() as i32,
        (r.w * scale).round() as i32,
        (r.h * scale).round() as i32,
    )
}

/// Placement of the RDP sessions shown in a pane or a window: rectangle in
/// their parent window (physical pixels), visible, focused pane.
pub fn rdp_slots(ui: &AppWindow, covered: bool) -> HashMap<u64, Slot> {
    adopt();
    let ids: Vec<u64> = with(|s| s.sessions.iter().filter(|x| native(x)).map(|x| x.id).collect());
    let web: HashMap<u64, bool> = with(|s| {
        let web = s.sessions.iter().filter(|x| webtab::is_web(x));
        web.map(|x| (x.id, !x.banner.is_empty())).collect()
    });
    let page = |id: u64, r: Rect| web.get(&id).map_or(r, |banner| webtab::body(r, *banner));
    let t = tiling();
    let scale = ui.window().scale_factor();
    let (ax, ay, aw, ah) = with(|s| s.session_area);
    let rects = layout::rects(t.mode, Rect::new(ax, ay, aw, ah), GAP);
    let hidden = covered || ui.get_active_tab() < 0 || takes_active(ui) && !tiled() || ui.get_active_kind() == "detached";
    let mut out = HashMap::new();
    for id in ids {
        let win = WINS.with(|w| {
            w.borrow()
                .iter()
                .find(|x| x.id == id)
                .map(|x| (x.area, x.win.window().scale_factor(), x.win.window().is_minimized()))
        });
        if let Some((a, scale, minimized)) = win {
            let r = phys(page(id, Rect::new(a.0, a.1, a.2, a.3)), scale);
            out.insert(id, (r, !minimized && r.2 > 0 && r.3 > 0, true));
        } else if t.tiled() {
            let slot = match t.pane_of(id) {
                Some(p) => {
                    let r = phys(page(id, rects[p].inset(HEADER, BORDER)), scale);
                    (r, !hidden && r.2 > 0 && r.3 > 0, p == t.focus)
                }
                None => ((0, 0, 1, 1), false, false),
            };
            out.insert(id, slot);
        }
    }
    out
}

/// The rectangle of session `id` did not move since the last tick.
pub fn stable(id: u64, r: (i32, i32, i32, i32)) -> bool {
    LAST.with(|l| l.borrow_mut().insert(id, r) == Some(r))
}

/// A click in the RDP session of a pane gives it the focus.
pub fn track_focus(ui: &AppWindow) {
    if !tiled() {
        return;
    }
    let Some(id) = with(|s| {
        s.sessions
            .iter()
            .find(|x| x.rdp.as_ref().is_some_and(|r| r.has_focus()) || webtab::is_web(x) && webtab::has_focus(x.id))
            .map(|x| x.id)
    }) else {
        return;
    };
    let t = tiling();
    if let Some(p) = t.pane_of(id).filter(|&p| p != t.focus) {
        TILING.with(|t| t.borrow_mut().focus = p);
        if let Some(i) = index_of(id) {
            ui.set_active_tab(i);
        }
        redraw(ui);
    }
}

#[cfg(windows)]
fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) }.ok()?;
    Some((p.x, p.y))
}

#[cfg(not(windows))]
fn cursor_pos() -> Option<(i32, i32)> {
    None
}

fn window_hwnd(w: &slint::Window) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match w.window_handle().window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

fn reparent(id: u64, parent: Option<isize>) {
    let Some(h) = parent else { return };
    webtab::reparent(id, h);
    with(|s| {
        if let Some(r) = s.sessions.iter_mut().find(|x| x.id == id).and_then(|x| x.rdp.as_mut()) {
            r.reparent(h);
        }
    });
}

/// Opens the tab `i` in its own window ("Détacher dans une nouvelle fenêtre"
/// or tab dragged out of the bar): the session is not interrupted.
fn detach(ui: &AppWindow, i: i32, at_cursor: bool) {
    let Some(id) = id_at(i) else { return };
    if is_detached(id) {
        raise(id);
        return;
    }
    let Ok(win) = SessionWindow::new() else {
        ui.set_status("Impossible d'ouvrir une nouvelle fenêtre.".into());
        return;
    };
    let (_, _, w, h) = with(|s| s.session_area);
    let (w, h) = if w > 320.0 && h > 240.0 {
        ((w * 0.8).max(800.0), (h * 0.8).max(560.0) + 36.0)
    } else {
        (1024.0, 700.0)
    };
    win.window().set_size(slint::LogicalSize::new(w, h));
    let main = ui.window().position();
    let (x, y) = cursor_pos()
        .filter(|_| at_cursor)
        .map_or((main.x + 80, main.y + 80), |(x, y)| (x - 120, y - 16));
    win.window().set_position(slint::PhysicalPosition::new(x, y));
    win.set_scale(ui.get_scale());
    connect(ui, &win, id);
    // Registered first: showing the window reports its session area.
    WINS.with(|w| {
        w.borrow_mut().push(Win {
            id,
            win: win.clone_strong(),
            area: (0.0, 0.0, 0.0, 0.0),
            parented: false,
        })
    });
    if win.show().is_err() {
        drop(take_window(id));
        return;
    }
    adopt();
    let open = with(open_ids);
    TILING.with(|t| t.borrow_mut().remove(id, &open));
    if ui.get_active_tab() == i {
        let next = if tiled() {
            TILING.with(|t| t.borrow().focused()).and_then(index_of)
        } else {
            // The nearest tab still in the main window.
            let ids: Vec<u64> = with(|s| s.sessions.iter().map(|x| x.id).collect());
            let n = ids.len() as i32;
            (1..n)
                .flat_map(|d| [i + d, i - d])
                .find(|&j| j >= 0 && j < n && !is_detached(ids[j as usize]))
        };
        ui.set_active_tab(next.unwrap_or(-1));
    }
    ui.set_status("Session détachée dans une nouvelle fenêtre (la fermer la rattache).".into());
    show_tabs(ui);
    refresh(ui);
}

fn connect(ui: &AppWindow, win: &SessionWindow, id: u64) {
    // An RDP session has the keyboard of its window as soon as it is activated.
    {
        use slint::winit_030::{winit::event::WindowEvent, EventResult, WinitWindowAccessor};
        win.window().on_winit_window_event(move |_, event| {
            if matches!(event, WindowEvent::Focused(true)) {
                slint::Timer::single_shot(std::time::Duration::from_millis(1), move || {
                    with(|s| {
                        if let Some(r) = s.sessions.iter().find(|x| x.id == id).and_then(|x| x.rdp.as_ref()) {
                            r.focus();
                        }
                    });
                    webtab::focus(id);
                });
            }
            EventResult::Propagate
        });
    }
    let u = ui.as_weak();
    win.on_term_key(move |a, b, c, d| for_session(&u, id, |ui| ui.invoke_term_key(a, b, c, d)));
    let u = ui.as_weak();
    win.on_term_mouse(move |a, b, c, d, e, f, g| for_session(&u, id, |ui| ui.invoke_term_mouse(a, b, c, d, e, f, g)));
    let u = ui.as_weak();
    win.on_term_wheel(move |a, b, c, d| for_session(&u, id, |ui| ui.invoke_term_wheel(a, b, c, d)));
    let u = ui.as_weak();
    win.on_console_key(move |a, b| for_session(&u, id, |ui| ui.invoke_console_key(a, b)));
    let u = ui.as_weak();
    win.on_console_pointer(move |a, b, c, d, e| for_session(&u, id, |ui| ui.invoke_console_pointer(a, b, c, d, e)));
    let u = ui.as_weak();
    win.on_web_act(move |a| for_session(&u, id, |ui| ui.invoke_web_act(a)));
    let u = ui.as_weak();
    win.on_reconnect(move || {
        if let Some(ui) = u.upgrade() {
            attach(&ui, id, true);
            ui.invoke_reconnect_tab();
        }
    });
    let u = ui.as_weak();
    win.on_area(move |x, y, w, h| {
        WINS.with(|v| {
            if let Some(v) = v.borrow_mut().iter_mut().find(|v| v.id == id) {
                v.area = (x, y, w, h);
            }
        });
        if let Some(ui) = u.upgrade() {
            refresh(&ui);
        }
    });
    let u = ui.as_weak();
    win.on_act(move |a| {
        let Some(ui) = u.upgrade() else { return };
        match a.as_str() {
            "attach" => attach(&ui, id, true),
            "close" => {
                if let Some(i) = index_of(id) {
                    ui.invoke_tab_closed(i);
                }
            }
            "fullscreen" => full_screen(id),
            "cad" => for_session(&u, id, |ui| ui.invoke_act("cad".into())),
            _ => {}
        }
    });
    // Closing the window puts the session back in the main window: it is
    // never cut by mistake ("Fermer la session" / Ctrl+W end it).
    let u = ui.as_weak();
    win.window().on_close_requested(move || {
        if let Some(ui) = u.upgrade() {
            attach(&ui, id, true);
        }
        slint::CloseRequestResponse::HideWindow
    });
}

fn find_window(id: u64) -> Option<SessionWindow> {
    WINS.with(|w| w.borrow().iter().find(|x| x.id == id).map(|x| x.win.clone_strong()))
}

fn take_window(id: u64) -> Option<Win> {
    WINS.with(|w| {
        let mut w = w.borrow_mut();
        let p = w.iter().position(|x| x.id == id)?;
        Some(w.remove(p))
    })
}

/// Hides the window now, frees it once its own callback has returned.
fn drop_window(w: Win) {
    let _ = w.win.hide();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || drop(w));
}

/// Full screen of a detached window: the RDP control's own full screen
/// (connection bar), the window itself for the other sessions.
pub fn full_screen(id: u64) {
    let rdp = with(|s| {
        s.sessions
            .iter_mut()
            .find(|x| x.id == id)
            .and_then(|x| x.rdp.as_mut())
            .map(|r| r.enter_full_screen())
    });
    if rdp == Some(true) {
        return;
    }
    if let Some(win) = find_window(id) {
        let full = !win.get_full();
        win.window().set_fullscreen(full);
        win.set_full(full);
    }
}

/// Brings the window of a detached session forward.
fn raise(id: u64) {
    use slint::winit_030::WinitWindowAccessor;
    if let Some(win) = find_window(id) {
        win.window().with_winit_window(|w| {
            w.set_minimized(false);
            w.focus_window();
        });
    }
}

/// Puts a detached session back in the main window ("Rattacher").
fn attach(ui: &AppWindow, id: u64, activate: bool) {
    let Some(w) = take_window(id) else { return };
    reparent(id, parent_hwnd(ui));
    drop_window(w);
    LAST.with(|l| l.borrow_mut().remove(&id));
    show_tabs(ui);
    if activate {
        if let Some(i) = index_of(id) {
            ui.set_active_tab(i);
            ui.invoke_tab_activated(i);
        }
    }
    ui.set_status("Session rattachée à la fenêtre principale.".into());
    refresh(ui);
}

/// Moves the RDP control of each new detached window into it, once the
/// window handle exists.
fn adopt() {
    let pending: Vec<(u64, Option<isize>)> = WINS.with(|w| {
        w.borrow()
            .iter()
            .filter(|x| !x.parented)
            .map(|x| (x.id, window_hwnd(x.win.window())))
            .collect()
    });
    for (id, h) in pending {
        if h.is_some() {
            reparent(id, h);
            WINS.with(|w| {
                if let Some(x) = w.borrow_mut().iter_mut().find(|x| x.id == id) {
                    x.parented = true;
                }
            });
        }
    }
}
