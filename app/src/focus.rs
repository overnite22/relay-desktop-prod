//! Who has the keyboard: the Slint window or a native session (RDP, web page).
//!
//! An RDP session is a child window. Windows never gives the keyboard back to
//! the parent when the user clicks next to it (only Alt+Tab did, by re-activating
//! the window), so fields of the application looked dead after using a session.
//! The owner is therefore tracked here: a click in the application takes the
//! keyboard, a click in a session (or opening / activating its tab) gives it to it,
//! and whoever owned it gets it back when the window is activated again.

use crate::{files, parent_hwnd, with, AppWindow};
use slint::ComponentHandle;
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Owner {
    App,
    Session,
}

thread_local! {
    static OWNER: Cell<Owner> = const { Cell::new(Owner::App) };
    /// The session of the active tab must take the focus on the next `sync_rdp`.
    static REQUEST: Cell<bool> = const { Cell::new(false) };
}

pub fn owner() -> Owner {
    OWNER.with(Cell::get)
}

/// The keyboard goes to the application (SSH tab, dialog…).
///
/// `SetFocus` sends window messages at once. Called while Slint builds its items
/// (`init` callbacks, possibly for the accessibility tree) it re-enters the
/// accessibility hook of the window, which aborts the program: always deferred.
pub fn claim(ui: &AppWindow) {
    OWNER.with(|o| o.set(Owner::App));
    let weak = ui.as_weak();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade().filter(|_| owner() == Owner::App) {
            take(&ui);
        }
    });
}

fn take(ui: &AppWindow) {
    // Another program or a detached window may be active: leave it alone.
    if let Some(h) = parent_hwnd(ui).filter(|h| sys::focused() != *h && sys::active() == *h) {
        sys::set_focus(h);
    }
}

/// The keyboard goes to the RDP session of the active tab.
pub fn give_to_session(ui: &AppWindow) {
    REQUEST.with(|r| r.set(true));
    if OWNER.with(|o| o.replace(Owner::Session)) != Owner::Session {
        // No field keeps the Slint focus: it would take it back on the next click.
        ui.invoke_park_focus();
    }
    sync_soon(ui);
}

/// The session shown must take the focus now (asked by `give_to_session`).
pub fn requested() -> bool {
    REQUEST.with(Cell::take)
}

/// Places the RDP controls as soon as the event loop is idle (never from an
/// `init` or `changed` callback, see `claim`).
pub fn sync_soon(ui: &AppWindow) {
    let weak = ui.as_weak();
    slint::Timer::single_shot(std::time::Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade() {
            crate::sync_rdp(&ui);
        }
    });
}

/// Called on every tick with the session that has the keyboard, if any
/// (`inside`: the pointer is over it).
pub fn track(ui: &AppWindow, session_has_focus: bool, inside: bool) {
    if !session_has_focus || owner() == Owner::Session {
        return;
    }
    if inside {
        give_to_session(ui);
    } else {
        // The control took it by itself (reconnection…) while the user was typing here.
        claim(ui);
    }
}

/// Keyboard to the content of the active tab, or to the tree on the dashboard.
pub fn active_tab(ui: &AppWindow) {
    let rdp = usize::try_from(ui.get_active_tab()).ok().is_some_and(|i| {
        with(|s| {
            s.sessions
                .get(i)
                .is_some_and(|x| matches!(x.kind, "rdp" | "web") && x.state != "closed" && !crate::tiles::is_detached(x.id))
        })
    });
    if rdp {
        return give_to_session(ui);
    }
    claim(ui);
    if ui.get_active_tab() >= 0 {
        ui.invoke_focus_session();
    } else {
        ui.invoke_focus_tree();
    }
}

/// After a dialog: keyboard back where it was (tree, search field, session).
pub fn restore(ui: &AppWindow) {
    if ui.get_focus_zone() == 2 {
        active_tab(ui);
    } else {
        claim(ui);
        ui.invoke_restore_focus();
    }
}

/// The element of the open dialog that had the keyboard may just have been removed.
pub fn dialog(ui: &AppWindow) {
    let g = ui.global::<crate::DialogKeys>();
    g.set_tick(g.get_tick().wrapping_add(1));
}

/// Window events of the main window: clicks take the keyboard back from the
/// RDP session; files dropped from the Explorer.
pub fn install(ui: &AppWindow) {
    use slint::winit_030::{winit::event::ElementState, winit::event::WindowEvent, EventResult, WinitWindowAccessor};
    let weak = ui.as_weak();
    let mut drops = files::drop_handler();
    ui.window().on_winit_window_event(move |_, event| {
        if let Some(ui) = weak.upgrade() {
            if let WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            } = event
            {
                OWNER.with(|o| o.set(Owner::App));
                take(&ui);
            }
            drops(&ui, event);
        }
        EventResult::Propagate
    });
}

#[cfg(windows)]
pub mod sys {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetFocus, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};

    pub fn focused() -> isize {
        unsafe { GetFocus() }.0 as isize
    }
    /// Active window of the program, 0 when another program is in front.
    pub fn active() -> isize {
        unsafe { GetActiveWindow() }.0 as isize
    }
    pub fn set_focus(h: isize) {
        unsafe {
            let _ = SetFocus(Some(HWND(h as *mut _)));
        }
    }
    /// The pointer is over the window `h`.
    pub fn pointer_in(h: isize) -> bool {
        unsafe {
            let (mut p, mut r) = (POINT::default(), RECT::default());
            GetCursorPos(&mut p).is_ok()
                && GetWindowRect(HWND(h as *mut _), &mut r).is_ok()
                && (r.left..r.right).contains(&p.x)
                && (r.top..r.bottom).contains(&p.y)
        }
    }
}

#[cfg(not(windows))]
pub mod sys {
    pub fn focused() -> isize {
        0
    }
    pub fn active() -> isize {
        0
    }
    pub fn set_focus(_: isize) {}
}
