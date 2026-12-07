//! Bounded window-local recovery, independent of a discarded surface's timers.
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::{KillTimer, SetTimer}};

const RECOVERY_RETRY: usize = 0x4c50_4752;
const DELAYS: [u32; 3] = [100, 250, 1000];
const PRESENTATION_RESET_CODES: &[&str] = &[
    "0x8899000c", // D2DERR_RECREATE_TARGET
    "0x887a0005", // DXGI_ERROR_DEVICE_REMOVED
    "0x887a0006", // DXGI_ERROR_DEVICE_HUNG
    "0x887a0007", // DXGI_ERROR_DEVICE_RESET
    "0x887a0020", // DXGI_ERROR_DRIVER_INTERNAL_ERROR
];

static BACKDROP_CIRCUIT_OPEN: AtomicBool = AtomicBool::new(false);
static BACKDROP_BREAKER: Mutex<BackdropCircuitBreaker> = Mutex::new(BackdropCircuitBreaker::new());

/// Returns whether repeated DWM/GPU presentation resets have tripped the HostBackdrop circuit breaker.
pub(crate) fn backdrop_circuit_open() -> bool {
    BACKDROP_CIRCUIT_OPEN.load(Ordering::Relaxed)
}

fn is_presentation_reset_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    PRESENTATION_RESET_CODES.iter().any(|code| lower.contains(code))
}

struct BackdropCircuitBreaker {
    open: bool,
    last_incident: Option<Instant>,
    window_start: Option<Instant>,
    incidents: usize,
}

impl BackdropCircuitBreaker {
    const WINDOW: Duration = Duration::from_secs(120);
    const DEBOUNCE: Duration = Duration::from_secs(3);
    const THRESHOLD: usize = 2;

    const fn new() -> Self {
        Self {
            open: false,
            last_incident: None,
            window_start: None,
            incidents: 0,
        }
    }

    fn record_at(&mut self, now: Instant) -> bool {
        if self.open {
            return false;
        }
        if self
            .last_incident
            .is_some_and(|prev| now.saturating_duration_since(prev) < Self::DEBOUNCE)
        {
            return false;
        }
        if self
            .window_start
            .is_none_or(|start| now.saturating_duration_since(start) > Self::WINDOW)
        {
            self.window_start = Some(now);
            self.incidents = 0;
        }
        self.last_incident = Some(now);
        self.incidents += 1;
        if self.incidents >= Self::THRESHOLD {
            self.open = true;
            return true;
        }
        false
    }
}

fn note_presentation_failure(component: &str, message: &str) {
    if !is_presentation_reset_error(message) {
        return;
    }
    let tripped = BACKDROP_BREAKER
        .lock()
        .map(|mut breaker| breaker.record_at(Instant::now()))
        .unwrap_or(false);
    if tripped {
        BACKDROP_CIRCUIT_OPEN.store(true, Ordering::Relaxed);
        luciddesk_diagnostics::log(
            luciddesk_diagnostics::Level::Warn,
            component,
            "Repeated graphics presentation resets detected; disabling HostBackdrop blur for this session to prevent DWM crash loops.",
        );
    }
}

#[derive(Default)]
pub(crate) struct PaintRecovery {
    failures: usize,
    retry_at: Option<Instant>,
}

impl PaintRecovery {
    pub(crate) fn cancel(&mut self, hwnd: HWND) {
        *self = Self::default();
        unsafe { KillTimer(hwnd, RECOVERY_RETRY); }
    }

    /// `false` means rasterization was deferred; it must not reset recovery.
    pub fn paint<T, E: std::fmt::Display>(
        &mut self,
        hwnd: HWND,
        resource: &mut Option<T>,
        component: &str,
        paint: impl FnOnce(&mut Option<T>) -> Result<bool, E>,
    ) {
        if let Some(at) = self.retry_at {
            let remaining = at.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                unsafe { SetTimer(hwnd, RECOVERY_RETRY, remaining.as_millis() as u32 + 1, Some(super::retry_present)); }
                return;
            }
        }
        match paint(resource) {
            Ok(true) if self.failures != 0 => {
                *self = Self::default();
                unsafe { KillTimer(hwnd, RECOVERY_RETRY); }
            }
            Ok(_) => {}
            Err(error) => {
                // Surface::drop cancels presentation retries. Release it before
                // scheduling recovery, and keep the two timer IDs separate.
                *resource = None;
                let error_text = error.to_string();
                note_presentation_failure(component, &error_text);
                if self.failures == 0 {
                    luciddesk_diagnostics::log(luciddesk_diagnostics::Level::Error, component,
                        &format!("Rendering failed; recreating graphics resources: {error_text}"));
                }
                self.retry_at = None;
                if let Some(&delay) = DELAYS.get(self.failures) {
                    self.retry_at = Some(Instant::now() + Duration::from_millis(u64::from(delay)));
                    // The callback is one-shot and only invalidates this window.
                    if unsafe { SetTimer(hwnd, RECOVERY_RETRY, delay, Some(super::retry_present)) } == 0 {
                        self.retry_at = None;
                        luciddesk_diagnostics::log(luciddesk_diagnostics::Level::Error, component,
                            "Could not schedule graphics recovery");
                    }
                    self.failures += 1;
                } else {
                    // Stop automatic retries; a later user interaction may retry.
                    unsafe { KillTimer(hwnd, RECOVERY_RETRY); }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    #[test]
    fn material_errors_release_surface_and_use_bounded_recovery() {
        use super::super::Surface;
        let _sta = crate::pane::test_support::apartment();
        let window = windows_window::Window::new("Material recovery")
            .size(96, 64).style(WS_POPUP).ex_style(WS_EX_NOREDIRECTIONBITMAP)
            .create().unwrap();
        let hwnd = windows::Win32::Foundation::HWND(window.hwnd().cast());
        let material = luciddesk_core::Backdrop::Solid { color: 0x123456, opacity: 1.0 };
        let mut recovery = PaintRecovery::default();
        let mut surface = None;
        for attempt in 0..4 {
            recovery.retry_at = None;
            recovery.paint(hwnd.0, &mut surface, "test.material", |slot| -> windows::core::Result<bool> {
                *slot = Some(Surface::new_settings(hwnd)?);
                let surface = slot.as_mut().unwrap();
                surface.acrylic.as_ref().unwrap().fail_material_once.set(true);
                surface.material(hwnd, material)?;
                panic!("material failure must prevent a successful frame");
            });
            assert!(surface.is_none(), "failed composition resources must be dropped");
            assert_eq!(unsafe { KillTimer(hwnd.0, RECOVERY_RETRY) } != 0, attempt < 3);
        }
        recovery.paint(hwnd.0, &mut surface, "test.material", |slot| -> windows::core::Result<bool> {
            *slot = Some(Surface::new_settings(hwnd)?);
            let surface = slot.as_mut().unwrap();
            surface.material(hwnd, material)?;
            let target = surface.begin_frame(96, 64)?;
            crate::pane::canvas::draw(&target, 1.0, |pass| {
                pass.clear(windows_canvas::ColorF::new(0.0, 0.0, 0.0, 0.0));
                pass.finish()
            })?;
            surface.end_frame()?;
            Ok(true)
        });
        assert!(surface.as_ref().unwrap().native);
        assert_eq!(recovery.failures, 0);
        assert!(recovery.retry_at.is_none());
    }

    #[test]
    fn failed_resources_are_dropped_and_retries_stop_until_external_redraw() {
        let _sta = crate::pane::test_support::apartment();
        let window = windows_window::Window::new("Recovery test").size(96, 64)
            .style(WS_POPUP).create().unwrap();
        let hwnd = window.hwnd().cast();
        let mut recovery = PaintRecovery::default();
        let mut resource = Some(std::sync::Arc::new(()));
        let released = std::sync::Arc::downgrade(resource.as_ref().unwrap());
        for attempt in 0..4 {
            recovery.retry_at = None; // Advance to the next scheduled attempt.
            recovery.paint(hwnd, &mut resource, "test.render", |_| Err::<bool, _>("device lost"));
            assert!(resource.is_none());
            assert!(released.upgrade().is_none());
            assert_eq!(unsafe { KillTimer(hwnd, RECOVERY_RETRY) } != 0, attempt < 3);
        }
        recovery.paint(hwnd, &mut resource, "test.render", |slot| {
            *slot = Some(std::sync::Arc::new(()));
            Ok::<_, &str>(true)
        });
        assert!(resource.is_some());
        assert_eq!(recovery.failures, 0);
        recovery.paint(hwnd, &mut resource, "test.render", |_| Err::<bool, _>("device lost again"));
        assert_ne!(unsafe { KillTimer(hwnd, RECOVERY_RETRY) }, 0);
    }

    #[test]
    fn early_callback_preserves_wakeup_and_deferred_frames_do_not_reset_recovery() {
        let _sta = crate::pane::test_support::apartment();
        let window = windows_window::Window::new("Recovery wakeup test").size(96, 64)
            .style(WS_POPUP).create().unwrap();
        let hwnd = window.hwnd().cast();
        let mut resource = Some(());
        let mut recovery = PaintRecovery::default();
        recovery.paint(hwnd, &mut resource, "test.render", |_| Err::<bool, _>("device lost"));
        // Simulate an early native timer callback which cancels its own timer.
        unsafe { super::super::retry_present(hwnd, WM_TIMER, RECOVERY_RETRY, 0); }
        recovery.paint(hwnd, &mut resource, "test.render", |_| -> Result<bool, &str> {
            panic!("must wait before recreating resources");
        });
        assert_ne!(unsafe { KillTimer(hwnd, RECOVERY_RETRY) }, 0);
        recovery.retry_at = None;
        recovery.paint(hwnd, &mut resource, "test.render", |_| Ok::<_, &str>(false));
        assert_eq!(recovery.failures, 1);
        recovery.paint(hwnd, &mut resource, "test.render", |_| Ok::<_, &str>(true));
        assert_eq!(recovery.failures, 0);
    }

    #[test]
    fn backdrop_circuit_breaker_debounces_single_reset_and_trips_on_repeat() {
        assert!(is_presentation_reset_error(
            "存在可以恢复的演示错误。 (0x8899000C)"
        ));
        assert!(is_presentation_reset_error("DXGI device removed (0x887A0005)"));
        assert!(!is_presentation_reset_error("generic E_FAIL (0x80004005)"));
        assert!(!is_presentation_reset_error("device lost"));

        let base = Instant::now();
        let mut breaker = BackdropCircuitBreaker::new();
        // Multiple panes failing from one DWM restart within debounce window count as one incident.
        assert!(!breaker.record_at(base));
        assert!(!breaker.record_at(base + Duration::from_millis(500)));
        assert!(!breaker.record_at(base + Duration::from_secs(2)));
        assert!(!breaker.open);

        // An incident after the 2-minute rolling window resets the counter.
        let later = base + Duration::from_secs(125);
        assert!(!breaker.record_at(later));
        assert!(!breaker.open);

        // A second distinct DWM reset within 2 minutes opens the circuit once.
        assert!(breaker.record_at(later + Duration::from_secs(10)));
        assert!(breaker.open);
        assert!(!breaker.record_at(later + Duration::from_secs(20)));
    }
}
