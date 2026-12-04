//! OLE drop registration, drag previews, and temporary drop descriptions.
mod description;
pub(super) mod image;
mod source;
pub(super) mod target;

pub(super) use source::run_pane_drag;

use luciddesk_core::{PanelId, PointDip, ShellIdentity};
use std::{cell::RefCell, mem::DropGuard, rc::Rc};
use windows::{
    Win32::{Foundation::E_UNEXPECTED, System::Com::IDataObject},
    core::{Error, IUnknown, Interface, Result},
};

#[derive(Clone)]
pub(super) struct PaneDrag {
    pub source: PanelId,
    pub grabbed: ShellIdentity,
    pub items: Vec<ShellIdentity>,
    pub offset: PointDip,
}

thread_local! {
    static ACTIVE_DRAG: RefCell<Option<(IUnknown, Rc<PaneDrag>)>> = const { RefCell::new(None) };
}

/// Associate pane state with the exact Shell object for the duration of the OLE loop.
pub(super) fn with_pane_drag(
    data: &IDataObject,
    drag: PaneDrag,
    run: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let identity = data.cast::<IUnknown>()?;
    ACTIVE_DRAG.with(|slot| {
        let mut active = slot.borrow_mut();
        if active.is_some() {
            return Err(Error::from_hresult(E_UNEXPECTED));
        }
        *active = Some((identity, Rc::new(drag)));
        Ok(())
    })?;
    let _reset = DropGuard::new((), |()| {
        let active = ACTIVE_DRAG.with(|slot| slot.borrow_mut().take());
        drop(active);
    });
    run()
}

fn pane_drag(data: &IDataObject) -> Option<Rc<PaneDrag>> {
    let (source, drag) = ACTIVE_DRAG.with(|slot| slot.borrow().clone())?;
    let identity = data.cast::<IUnknown>().ok()?;
    (source.as_raw() == identity.as_raw()).then_some(drag)
}

pub(super) fn is_desktop_drop(view: isize, point: windows_sys::Win32::Foundation::POINT) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetParent, WindowFromPoint,
    };
    unsafe {
        let desktop = view as windows_sys::Win32::Foundation::HWND;
        let hit = WindowFromPoint(point);
        !desktop.is_null() && !hit.is_null()
            && (hit == desktop || hit == GetParent(desktop) || hit == GetAncestor(desktop, GA_ROOT))
    }
}

/// Pane sorting and desktop membership use internal drag handling; other
/// applications need an OLE data object to receive the dragged files.
///
/// Shell surfaces (desktop, taskbar, shadows) and topmost floating overlays
/// (screenshot tools, HUDs) stay internal so passing over them never hijacks a
/// drag.
pub(super) fn over_external_window(point: windows_sys::Win32::Foundation::POINT) -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetWindow, GetWindowLongW,
        GetWindowThreadProcessId, WindowFromPoint,
    };
    const GW_OWNER: u32 = 4;
    const WS_EX_TOPMOST: i32 = 0x0000_0008;
    const WS_EX_TOOLWINDOW: i32 = 0x0000_0080;
    const WS_EX_LAYERED: i32 = 0x0008_0000;
    unsafe {
        let target = GetAncestor(WindowFromPoint(point), GA_ROOT);
        if target.is_null() {
            return false;
        }
        let mut process = 0;
        GetWindowThreadProcessId(target, &mut process);
        let mut class = [0u16; 64];
        let length = GetClassNameW(target, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
        let ex = GetWindowLongW(target, GWL_EXSTYLE);
        hands_off(&Target {
            name: String::from_utf16_lossy(&class[..length.min(class.len())]),
            topmost: ex & WS_EX_TOPMOST != 0,
            tool: ex & WS_EX_TOOLWINDOW != 0,
            layered: ex & WS_EX_LAYERED != 0,
            owned: !GetWindow(target, GW_OWNER).is_null(),
            same_process: process == GetCurrentProcessId(),
        })
    }
}

struct Target {
    name: String,
    topmost: bool,
    tool: bool,
    layered: bool,
    owned: bool,
    same_process: bool,
}

fn hands_off(target: &Target) -> bool {
    if target.same_process || is_internal_surface(&target.name) {
        return false;
    }
    // A floating overlay is a tool, layered or owned topmost window rather than
    // an application the user could drop files into.
    !(target.topmost && (target.tool || target.layered || target.owned))
}

fn is_internal_surface(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "SysShadow"
            | "windows-window.Window"
    )
}

#[cfg(test)]
mod tests {
    use super::{Target, hands_off, is_internal_surface};

    fn target(class: &str) -> Target {
        Target {
            name: class.to_owned(),
            topmost: false,
            tool: false,
            layered: false,
            owned: false,
            same_process: false,
        }
    }

    #[test]
    fn internal_surfaces_stay_on_the_membership_path() {
        for class in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "SysShadow",
            "windows-window.Window",
        ] {
            assert!(is_internal_surface(class), "{class} must stay internal");
            assert!(!hands_off(&target(class)), "{class} must not hand off");
        }
    }

    #[test]
    fn other_programs_receive_the_drag() {
        for class in [
            "CabinetWClass",
            "Qt51514QWindowIcon",
            "Chrome_WidgetWin_1",
            "OpusApp",
            "ApplicationFrameWindow",
        ] {
            assert!(!is_internal_surface(class), "{class} must be a target");
            assert!(hands_off(&target(class)), "{class} must hand off");
        }
    }

    #[test]
    fn own_process_windows_never_hand_off() {
        let mut own = target("Chrome-like-foreign");
        own.same_process = true;
        assert!(!hands_off(&own));
    }

    #[test]
    fn floating_overlays_do_not_hijack_a_passing_drag() {
        for (tool, layered, owned) in [
            (true, true, false),
            (false, false, true),
            (true, false, false),
        ] {
            let mut overlay = target("HwndWrapper[VibeGauge]");
            overlay.topmost = true;
            overlay.tool = tool;
            overlay.layered = layered;
            overlay.owned = owned;
            assert!(!hands_off(&overlay), "overlay must not take the drag");
        }
        let mut pinned = target("Qt51514QWindowIcon");
        pinned.topmost = true;
        assert!(
            hands_off(&pinned),
            "an always-on-top chat window still accepts files"
        );
    }
}
