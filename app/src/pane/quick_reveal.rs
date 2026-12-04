//! Raise panes above ordinary windows on demand, and return them to the desktop band afterwards.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use windows_sys::Win32::{
    Foundation::HWND,
    System::Threading::{AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId},
    UI::WindowsAndMessaging::*,
};

thread_local! {
    /// Whether a reveal currently holds the panes above ordinary windows.
    static REVEALED: Cell<bool> = const { Cell::new(false) };
    /// The window that owned the foreground before the reveal, so dismissing the
    /// panes also returns the user to the application they were working in if a
    /// pane took focus in the meantime.
    static PREVIOUS: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
}

pub(super) fn show(hwnd: HWND) {
    super::window::raise_once(hwnd);
}

/// Shared by the tray and the optional global shortcut. Release the app borrow
/// before changing window order, because native calls can dispatch messages.
///
/// Foreground must be acquired *before* the final raise: activating a pane
/// keeps our process in the foreground so releasing `Win` after `Win + Space`
/// does not bounce foreground back to the previous app and trigger
/// `reveal_guard` to retract the panes immediately.
pub(super) fn show_all(state: &Rc<RefCell<super::PaneApp>>) {
    luciddesk_diagnostics::emit!(
        luciddesk_diagnostics::Level::Info,
        "pane.desktop_state",
        "show_all requested; app_desktop_hidden={}",
        super::desktop_toggle::hidden()
    );
    if let Err(error) = super::desktop_toggle::restore(state) {
        luciddesk_diagnostics::emit!(
            luciddesk_diagnostics::Level::Error,
            "desktop.visibility",
            "Reveal restore: {error}"
        );
    }
    let (first, mut all_windows) = {
        let app = state.borrow();
        let first = app.views.first().map(|v| v.window.hwnd().cast::<std::ffi::c_void>());
        let mut windows = app.monitors.windows();
        windows.extend(app.views.iter().map(|v| v.window.hwnd().cast()));
        (first, windows)
    };
    // Each raise moves a pane to the front of its band. Raise back to front
    // so overlapping panes keep their current order instead of creation order.
    if all_windows.len() > 1 && let Some(order) = super::window::window_order() {
        all_windows.sort_by_cached_key(|&hwnd| std::cmp::Reverse(order.rank(hwnd).unwrap_or(usize::MAX)));
    }
    let Some(first) = first else {
        for hwnd in all_windows {
            show(hwnd);
        }
        return;
    };
    // Remember where the user came from so dismissing the panes can hand the
    // foreground back instead of stranding them on a pane that sinks below
    // ordinary windows.
    let foreground = unsafe { GetForegroundWindow() };
    PREVIOUS.with(|slot| slot.set(foreground));
    for &hwnd in &all_windows {
        show(hwnd);
    }
    activate(first);
    // Raise again now that the process is foreground: no further activation
    // rearrangement will clamp the panes back into the desktop band.
    for &hwnd in &all_windows {
        show(hwnd);
    }
    REVEALED.with(|slot| slot.set(true));
    luciddesk_diagnostics::emit!(
        luciddesk_diagnostics::Level::Info,
        "pane.desktop_state",
        "show_all activated; foreground_before={foreground:?} foreground_after={:?}",
        unsafe { GetForegroundWindow() }
    );
}

/// True while the panes are being held above ordinary windows by a reveal.
fn revealed() -> bool {
    REVEALED.with(Cell::get)
}

/// Returns every pane to the layer its own preferences describe. Panes the user
/// pinned stay topmost; the rest go back into the desktop band.
pub(super) fn restore_all(state: &Rc<RefCell<super::PaneApp>>) {
    // Resolve the targets before touching windows: the native calls below can
    // dispatch messages, so no borrow may still be held.
    let (targets, monitors): (Vec<(HWND, bool)>, Vec<HWND>) = {
        let s = state.borrow();
        let targets = s
            .views
            .iter()
            .filter_map(|view| {
                s.workspace
                    .panel(view.id)
                    .map(|panel| (view.window.hwnd().cast(), panel.always_on_top()))
            })
            .collect();
        let monitors = s.monitors.windows();
        (targets, monitors)
    };
    let previous = PREVIOUS.with(Cell::get);
    PREVIOUS.with(|slot| slot.set(std::ptr::null_mut()));
    // Only release foreground when one of our own windows currently holds it.
    // Windows keeps a foreground window above ordinary windows, so sinking
    // would otherwise be undone; when another app already took focus (e.g.
    // `reveal_guard`), leave that app in front.
    let current = unsafe { GetForegroundWindow() };
    if !current.is_null() && belongs_to_self(current) {
        let restore = (!previous.is_null()
            && unsafe { IsWindow(previous) } != 0
            && !belongs_to_self(previous))
        .then_some(previous)
        .unwrap_or_else(|| unsafe { GetShellWindow() });
        if !restore.is_null() && current != restore {
            activate(restore);
        }
    }
    for hwnd in monitors {
        if !super::window::is_pinned(hwnd) {
            super::window::sink_to_desktop(hwnd);
        }
    }
    for (hwnd, always_on_top) in targets {
        if always_on_top {
            super::window::set_layer(hwnd, true);
        } else {
            super::window::sink_to_desktop(hwnd);
        }
    }
    REVEALED.with(|slot| slot.set(false));
}

/// Whether `hwnd` belongs to this process.
fn belongs_to_self(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    pid == unsafe { GetCurrentProcessId() }
}

/// Reveals when the panes are on the desktop, and returns them when they are
/// already revealed, so one shortcut both opens and dismisses them.
pub(super) fn toggle(state: &Rc<RefCell<super::PaneApp>>) {
    if revealed() {
        restore_all(state);
    } else {
        show_all(state);
    }
}

/// Returns revealed panes when another application takes foreground.
pub(super) fn retract_if_revealed(state: &Rc<RefCell<super::PaneApp>>) {
    if !revealed() || super::shell_menu::active() {
        return;
    }
    // Ignore stale notifications if our own process already holds foreground
    // again (for example, right after an Explorer-hosted context menu closes).
    let current = unsafe { GetForegroundWindow() };
    if current.is_null() || belongs_to_self(current) {
        return;
    }
    restore_all(state);
}

#[cfg(test)]
pub(super) fn reset_revealed() {
    REVEALED.with(|slot| slot.set(false));
    PREVIOUS.with(|slot| slot.set(std::ptr::null_mut()));
}

/// Acquires the foreground for `hwnd`, borrowing the current foreground thread's
/// input state when `SetForegroundWindow` would otherwise be refused.
fn activate(hwnd: HWND) {
    unsafe {
        if GetForegroundWindow() == hwnd {
            return;
        }
        let own = GetCurrentThreadId();
        let foreground = GetForegroundWindow();
        let foreign = if foreground.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, std::ptr::null_mut())
        };
        let attached = foreign != 0
            && foreign != own
            && AttachThreadInput(own, foreign, 1) != 0;
        SetForegroundWindow(hwnd);
        if attached {
            AttachThreadInput(own, foreign, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::window::native_topmost;
    #[test]
    fn reveal_preserves_topmost_and_allows_other_windows_to_cover_it() {
        let make = || {
            windows_window::Window::new("LucidDesk reveal test")
                .size(100, 100)
                .style(WS_POPUP)
                .ex_style(WS_EX_TOOLWINDOW)
                .create()
                .unwrap()
        };
        let pane = make();
        let other = make();
        let hwnd = pane.hwnd().cast();
        let other_hwnd = other.hwnd().cast();
        super::super::window::set_layer(hwnd, false);
        show(hwnd);
        assert!(!native_topmost(hwnd));
        unsafe {
            // A temporary promotion must not survive a reveal on an unowned pane.
            assert_ne!(SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE), 0);
            assert!(native_topmost(hwnd) && !super::super::window::is_pinned(hwnd));
            show(hwnd);
            assert!(!native_topmost(hwnd));
            ShowWindow(other_hwnd, SW_SHOWNOACTIVATE);
            SetWindowPos(
                other_hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let mut next = GetWindow(other_hwnd, GW_HWNDNEXT);
            while !next.is_null() && next != hwnd {
                next = GetWindow(next, GW_HWNDNEXT);
            }
            assert_eq!(
                next, hwnd,
                "another ordinary window can cover the revealed pane"
            );
        }
        show(hwnd);
        assert!(!native_topmost(hwnd));
        unsafe {
            let mut next = GetWindow(hwnd, GW_HWNDNEXT);
            while !next.is_null() && next != other_hwnd {
                next = GetWindow(next, GW_HWNDNEXT);
            }
            assert_eq!(
                next, other_hwnd,
                "explicit reveal must actually rise above an ordinary window"
            );
        }
        super::super::window::set_layer(hwnd, true);
        show(hwnd);
        assert!(native_topmost(hwnd));
        super::super::window::set_layer(hwnd, false);
    }

    #[test]
    fn toggle_reveals_then_returns_panes_to_their_own_layer() {
        let _apartment = crate::pane::test_support::apartment();
        REVEALED.with(|slot| slot.set(false));
        let mut app = super::super::tests::test_state();
        let mut expected = Vec::new();
        for (n, always_on_top) in [(10, false), (11, true)] {
            let id = luciddesk_core::PanelId::new(n);
            let mut panel = luciddesk_core::Panel::new(id, format!("Panel {n}"), Default::default());
            panel.set_always_on_top(always_on_top);
            app.workspace.add_panel(panel).unwrap();
            let model = Rc::new(RefCell::new(
                super::super::create_model(&app, id).unwrap(),
            ));
            let window = windows_window::Window::new("Reveal toggle view")
                .style(WS_POPUP)
                .size(100, 100)
                .create()
                .unwrap();
            super::super::window::set_layer(window.hwnd().cast(), always_on_top);
            unsafe {
                ShowWindow(window.hwnd().cast(), SW_HIDE);
            }
            expected.push((id, always_on_top));
            app.views.push(super::super::View {
                id,
                target: Rc::new(std::cell::Cell::new(id)),
                window,
                model,
            });
        }
        let state = Rc::new(RefCell::new(app));

        toggle(&state);
        assert!(revealed(), "first toggle reveals");
        for view in &state.borrow().views {
            assert_ne!(
                unsafe { IsWindowVisible(view.window.hwnd().cast()) },
                0,
                "a revealed pane is visible"
            );
        }

        toggle(&state);
        assert!(!revealed(), "second toggle retracts");
        for (view, (id, always_on_top)) in state.borrow().views.iter().zip(&expected) {
            assert_eq!(&view.id, id);
            assert_eq!(
                super::super::window::is_pinned(view.window.hwnd().cast()),
                *always_on_top,
                "each pane returns to its own topmost preference"
            );
        }
    }

    #[test]
    fn retract_is_a_noop_while_the_panes_are_on_the_desktop() {
        REVEALED.with(|slot| slot.set(false));
        let state = Rc::new(RefCell::new(super::super::tests::test_state()));
        assert!(!revealed());
        retract_if_revealed(&state);
        assert!(!revealed());
    }
}
