//! macOS window presentation and status item. The task coordinator lives in lib.rs.
use crate::{app_exiting, build_flavor};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSWindow};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};
use tauri::{
    image::Image,
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, WindowEvent,
};

const WINDOW_EVENT: &str = "main-window-presented";
const CLOSE_TIMEOUT: Duration = Duration::from_secs(6);

pub(super) struct Desktop {
    presented: AtomicBool,
    close: Mutex<CloseFlow>,
}

#[derive(Default)]
struct CloseFlow {
    sequence: u64,
    pending: Option<(u64, bool)>,
    fullscreen_transition: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum CloseStep {
    ExitFullscreen,
    Hide,
}

impl CloseFlow {
    fn request(&mut self) -> Option<u64> {
        if self.pending.is_some() {
            return None;
        }
        self.sequence += 1;
        self.pending = Some((self.sequence, false));
        Some(self.sequence)
    }

    fn transitioning(&self) -> bool {
        self.fullscreen_transition
            .is_some_and(|start| start.elapsed() < CLOSE_TIMEOUT)
    }

    fn step(&mut self, request: u64, fullscreen: bool) -> Option<CloseStep> {
        if self.pending != Some((request, false)) || self.transitioning() {
            return None;
        }
        if fullscreen {
            Some(CloseStep::ExitFullscreen)
        } else {
            self.pending = Some((request, true));
            Some(CloseStep::Hide)
        }
    }

    fn finish_hide(&mut self) -> bool {
        if !self.pending.is_some_and(|(_, hiding)| hiding) {
            return false;
        }
        self.pending = None;
        true
    }

    fn owns(&self, request: u64) -> bool {
        self.pending.is_some_and(|(pending, _)| pending == request)
    }

    fn expire(&mut self, request: u64, retry: bool) -> Option<u64> {
        if !self.owns(request) {
            return None;
        }
        self.pending = None;
        if retry {
            self.request()
        } else {
            None
        }
    }
}

pub(super) fn setup(app: &tauri::App) -> tauri::Result<()> {
    app.manage(Desktop {
        presented: AtomicBool::new(true),
        close: Mutex::new(CloseFlow::default()),
    });
    observe_presentation(app.handle());
    TrayIconBuilder::with_id("backup-status")
        .icon(Image::new(
            include_bytes!("../icons/tray-template.rgba"),
            36,
            36,
        ))
        .icon_as_template(true)
        .tooltip(build_flavor::APP_NAME)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

pub(super) fn on_event(app: &AppHandle, event: RunEvent) {
    match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } if label == "main" && !app_exiting() => {
            api.prevent_close();
            request_close(app);
        }
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::Focused(true),
            ..
        } if label == "main" => {
            // Do not infer that a window was hidden merely because it lost focus.
            sync_presentation(app);
        }
        RunEvent::Reopen { .. } => show_main(app),
        RunEvent::ExitRequested { .. } | RunEvent::Exit => crate::stop_app_runtime(app),
        _ => {}
    }
}

fn request_close(app: &AppHandle) {
    let state = app.state::<Desktop>();
    let Some(request) = state
        .close
        .lock()
        .ok()
        .and_then(|mut close| close.request())
    else {
        return;
    };
    advance_close(app, request);
    watch_close(app, request, true);
}

fn watch_close(app: &AppHandle, request: u64, allow_retry: bool) {
    if !app
        .state::<Desktop>()
        .close
        .lock()
        .is_ok_and(|c| c.owns(request))
    {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(CLOSE_TIMEOUT).await;
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            if app_exiting() {
                return;
            }
            let state = handle.state::<Desktop>();
            if !state.close.lock().is_ok_and(|c| c.owns(request)) {
                return;
            }
            sync_presentation(&handle);
            let visible = handle.get_webview_window("main").is_some_and(|window| {
                window.is_visible().unwrap_or(false)
                    && !window.is_minimized().unwrap_or(true)
                    && window.ns_window().is_ok_and(|ptr| {
                        // Only inspect the live main window on the AppKit thread.
                        unsafe { ptr.cast::<NSWindow>().as_ref() }
                            .is_some_and(|native| native.attachedSheet().is_none())
                    })
            });
            let retry = {
                let Ok(mut close) = state.close.lock() else {
                    return;
                };
                if !close.owns(request) {
                    return;
                }
                close.expire(request, allow_retry && visible && presented(&handle))
            };
            if let Some(next) = retry {
                eprintln!("Main window close timed out; retrying once");
                advance_close(&handle, next);
                watch_close(&handle, next, false);
            } else {
                eprintln!("Main window close timed out; stopped pending close");
            }
        });
    });
}

fn advance_close(app: &AppHandle, request: u64) {
    if app_exiting() {
        return;
    }
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let Ok(fullscreen) = window.is_fullscreen() else {
        return;
    };
    let step = app
        .state::<Desktop>()
        .close
        .lock()
        .ok()
        .and_then(|mut close| close.step(request, fullscreen));
    match step {
        Some(CloseStep::ExitFullscreen) => {
            // Completion is observed separately; never hide a fullscreen Space.
            if let Err(error) = window.set_fullscreen(false) {
                eprintln!("Could not exit full screen for main window close: {error}");
            }
        }
        Some(CloseStep::Hide) => {
            let can_hide_app = may_hide_app(
                app.webview_windows()
                    .iter()
                    .map(|(label, other)| (label.as_str(), other.is_visible().unwrap_or(true))),
            );
            let (Some(mtm), Ok(pointer)) = (MainThreadMarker::new(), window.ns_window()) else {
                return;
            };
            // The WebviewWindow keeps this NSWindow alive on the main thread.
            let native = unsafe { &*pointer.cast::<NSWindow>() };
            if native.attachedSheet().is_some() {
                return;
            }
            if can_hide_app {
                // AppKit transfers focus when hiding the app, unlike ordering out its last window.
                NSApplication::sharedApplication(mtm).hide(None);
            } else {
                native.orderOut(None);
            }
            sync_presentation(app);
        }
        None => {}
    }
}

fn may_hide_app<'a>(windows: impl IntoIterator<Item = (&'a str, bool)>) -> bool {
    !windows
        .into_iter()
        .any(|(label, visible)| label != "main" && visible)
}

fn show_main(app: &AppHandle) {
    if app_exiting() {
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        if let Ok(mut close) = app.state::<Desktop>().close.lock() {
            close.pending = None;
        }
        let _ = app.show();
        let _ = window.show();
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        let _ = window.set_focus();
        sync_presentation(app);
    }
}

fn observe_presentation(app: &AppHandle) {
    use block2::RcBlock;
    use objc2_app_kit::{
        NSApplicationDidHideNotification, NSApplicationDidUnhideNotification,
        NSWindowDidDeminiaturizeNotification, NSWindowDidEnterFullScreenNotification,
        NSWindowDidExitFullScreenNotification, NSWindowDidMiniaturizeNotification,
        NSWindowWillEnterFullScreenNotification, NSWindowWillExitFullScreenNotification,
    };
    use objc2_foundation::NSNotificationCenter;
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let Ok(pointer) = window.ns_window() else {
        return;
    };
    let center = NSNotificationCenter::defaultCenter();
    let handle = app.clone();
    let block = RcBlock::new(move |_| sync_presentation(&handle));
    let handle = app.clone();
    let will_transition = RcBlock::new(move |_| {
        if let Ok(mut close) = handle.state::<Desktop>().close.lock() {
            close.fullscreen_transition = Some(Instant::now());
        };
    });
    let handle = app.clone();
    let did_transition = RcBlock::new(move |_| {
        let request = handle
            .state::<Desktop>()
            .close
            .lock()
            .ok()
            .and_then(|mut close| {
                close.fullscreen_transition = None;
                close.pending.map(|(request, _)| request)
            });
        let handle = handle.clone();
        // Queue after AppKit/Tao have finished the delegate callbacks for this transition.
        tauri::async_runtime::spawn(async move {
            let app = handle.clone();
            let _ = handle.run_on_main_thread(move || {
                if let Some(request) = request {
                    advance_close(&app, request);
                }
                sync_presentation(&app);
            });
        });
    });
    // AppKit delivers these notifications on the main thread; the center
    // retains the observers for the app's lifetime.
    unsafe {
        let Some(window) = pointer.cast::<NSWindow>().as_ref() else {
            return;
        };
        for notification in [
            NSWindowDidMiniaturizeNotification,
            NSWindowDidDeminiaturizeNotification,
        ] {
            center.addObserverForName_object_queue_usingBlock(
                Some(notification),
                Some(window),
                None,
                &block,
            );
        }
        for notification in [
            NSApplicationDidHideNotification,
            NSApplicationDidUnhideNotification,
        ] {
            center.addObserverForName_object_queue_usingBlock(
                Some(notification),
                None,
                None,
                &block,
            );
        }
        for notification in [
            NSWindowWillEnterFullScreenNotification,
            NSWindowWillExitFullScreenNotification,
        ] {
            center.addObserverForName_object_queue_usingBlock(
                Some(notification),
                Some(window),
                None,
                &will_transition,
            );
        }
        for notification in [
            NSWindowDidEnterFullScreenNotification,
            NSWindowDidExitFullScreenNotification,
        ] {
            center.addObserverForName_object_queue_usingBlock(
                Some(notification),
                Some(window),
                None,
                &did_transition,
            );
        }
    }
}

fn sync_presentation(app: &AppHandle) {
    let (Some(mtm), Some(window)) = (MainThreadMarker::new(), app.get_webview_window("main"))
    else {
        return;
    };
    let (Ok(visible), Ok(minimized)) = (window.is_visible(), window.is_minimized()) else {
        return;
    };
    let app_hidden = NSApplication::sharedApplication(mtm).isHidden();
    let presented = visible && !minimized && !app_hidden;
    let state = app.state::<Desktop>();
    if let Ok(mut close) = state.close.lock() {
        if close.transitioning() && !visible && !app_hidden && !minimized {
            return; // In-flight fullscreen changes can temporarily order out the window.
        }
        if !presented && !minimized {
            close.finish_hide();
        }
    }
    // Do not show a separate AppKit panel to explain the background state here.
    // NSPanel::orderFrontRegardless can asynchronously unhide the application
    // and restore its main window, undoing the user's close. The menu-bar item
    // already exposes status, reopening and the explicit Quit action.
    set_presented(app, presented);
}

fn set_presented(app: &AppHandle, presented: bool) {
    if let Some(state) = app.try_state::<Desktop>() {
        if state.presented.swap(presented, Ordering::AcqRel) != presented {
            let _ = app.emit_to("main", WINDOW_EVENT, presented);
        }
    }
}

pub(super) fn presented(app: &AppHandle) -> bool {
    app.try_state::<Desktop>()
        .is_none_or(|state| state.presented.load(Ordering::Acquire))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_timeout_rechecks_native_state_and_retries_only_once() {
        let mut state = CloseFlow::default();
        let first = state.request().unwrap();
        assert_eq!(state.step(first, true), Some(CloseStep::ExitFullscreen));
        let second = state.expire(first, true).unwrap();
        assert_eq!(state.step(first, false), None);
        assert_eq!(state.step(second, false), Some(CloseStep::Hide));
        assert_eq!(state.expire(second, false), None);
        assert_eq!(state.pending, None);
        let next = state.request().unwrap();
        assert_eq!(state.expire(first, true), None);
        assert_eq!(state.step(next, false), Some(CloseStep::Hide));
        assert!(state.finish_hide());
        assert_eq!(state.expire(next, true), None);
    }

    #[test]
    fn coalesced_close_waits_for_fullscreen_exit_then_native_hide() {
        let mut state = CloseFlow::default();
        let request = state.request().unwrap();
        assert!(state.request().is_none());
        assert_eq!(state.step(request, true), Some(CloseStep::ExitFullscreen));
        state.fullscreen_transition = Some(Instant::now());
        assert_eq!(state.step(request, false), None);
        assert!(!state.finish_hide());
        state.fullscreen_transition = None;
        assert_eq!(state.step(request, false), Some(CloseStep::Hide));
        assert!(
            state.request().is_none(),
            "a hide command is not a hide confirmation"
        );
        assert!(state.finish_hide());
        assert!(!state.finish_hide());
        assert!(state.request().is_some());
    }

    #[test]
    fn first_and_repeated_closes_finish_without_leaving_a_pending_reopen() {
        let mut state = CloseFlow::default();
        for _ in 0..2 {
            let request = state.request().unwrap();
            assert_eq!(state.step(request, false), Some(CloseStep::Hide));
            assert!(state.finish_hide());
            assert_eq!(state.pending, None);
            // A delayed close watchdog cannot return the window to presentation.
            assert_eq!(state.expire(request, true), None);
        }
    }

    #[test]
    fn cancelled_fullscreen_close_cannot_hide_a_reopened_window() {
        let mut state = CloseFlow {
            fullscreen_transition: Some(Instant::now()),
            ..Default::default()
        };
        let first = state.request().unwrap();
        assert_eq!(
            state.step(first, true),
            None,
            "let the system finish entering fullscreen"
        );
        state.expire(first, false);
        state.fullscreen_transition = None;
        assert_eq!(state.step(first, false), None);
        let retry = state.request().unwrap();
        state.expire(first, false); // The expired request's watchdog cannot cancel a newer close.
        assert_eq!(state.step(retry, false), Some(CloseStep::Hide));
    }

    #[test]
    fn app_hide_is_only_used_when_no_secondary_window_is_visible() {
        assert!(may_hide_app([("main", true)]));
        assert!(may_hide_app([("main", true), ("settings", false)]));
        assert!(!may_hide_app([("main", true), ("settings", true)]));
    }
}
