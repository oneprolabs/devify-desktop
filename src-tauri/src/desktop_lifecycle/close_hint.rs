use super::*;
use block2::RcBlock;
use objc2::{rc::Retained, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSFont, NSPanel, NSScreen, NSTextView, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSTimer};
use std::cell::RefCell;

thread_local! {
    static PANEL: RefCell<Option<Retained<NSPanel>>> = const { RefCell::new(None) };
}

pub(super) fn dismiss() {
    PANEL.with(|slot| {
        if let Some(panel) = slot.take() {
            panel.orderOut(None);
        }
    });
}

pub(super) fn offer(app: &AppHandle) {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let data = app_data(&handle);
        let Ok(value) = settings::load(&data) else {
            return;
        };
        if value.background_hint_seen {
            return;
        }
        let menu = labels(&data, &value, &MenuInputs::read(&handle, &data, &value));
        let message = message(&menu, value.backup.mode == "manual");
        let app = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            let state = app.state::<Desktop>();
            if app_exiting() || presented(&app) || state.hint_seen.load(Ordering::Relaxed) {
                return;
            }
            if show(&message) {
                state.hint_seen.store(true, Ordering::Relaxed);
                tauri::async_runtime::spawn_blocking(move || {
                    if let Err(error) = settings::update_if(&data, |s| {
                        if s.background_hint_seen {
                            return Ok(false);
                        }
                        s.background_hint_seen = true;
                        Ok(true)
                    }) {
                        eprintln!("Unable to remember the first close hint: {error}");
                    }
                });
            }
        });
    });
}

fn message(menu: &Labels, manual: bool) -> String {
    let english = menu.english;
    let status = match menu.phase {
        Phase::SignIn | Phase::Setup => menu.phase.label(english),
        _ if manual => Phase::Manual.label(english),
        _ if menu.paused => Phase::Paused.label(english),
        Phase::Authorization | Phase::Network | Phase::PendingConfig | Phase::Attention => {
            menu.phase.label(english)
        }
        _ if english => "Automatic backup will follow your schedule",
        _ => "自动备份将按设置继续",
    };
    if english {
        format!("Running in the background · {status}.\nReopen from the Dock or menu bar. To stop the app, choose Quit from the menu bar or reopen and press ⌘Q.")
    } else {
        format!("应用已在后台运行。{status}。\n从 Dock 或菜单栏重新打开；彻底退出请选菜单栏「退出」，或打开后按 ⌘Q。")
    }
}

fn show(message: &str) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Some(screen) = NSScreen::mainScreen(mtm) else {
        return false;
    };
    let screen = screen.visibleFrame();
    let width = screen.size.width.min(390.) - 32.;
    let height = 72.;
    let label = NSTextView::initWithFrame(
        NSTextView::alloc(mtm),
        NSRect::new(NSPoint::new(12., 8.), NSSize::new(width + 8., height)),
    );
    label.setString(&NSString::from_str(message));
    label.setFont(Some(&NSFont::systemFontOfSize(13.)));
    label.setEditable(false);
    label.setSelectable(false);
    label.setDrawsBackground(false);
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        NSRect::new(NSPoint::new(0., 0.), NSSize::new(width + 32., height + 16.)),
        NSWindowStyleMask::Titled | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setTitle(&NSString::from_str(build_flavor::APP_NAME));
    panel.setExcludedFromWindowsMenu(true);
    panel.setIgnoresMouseEvents(true);
    panel.setHidesOnDeactivate(false);
    panel.setFloatingPanel(true);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::IgnoresCycle,
    );
    let Some(content) = panel.contentView() else {
        return false;
    };
    content.addSubview(&label);
    panel.setFrameTopLeftPoint(NSPoint::new(
        screen.origin.x + screen.size.width - width - 48.,
        screen.origin.y + screen.size.height - 12.,
    ));
    // Notification permission is unnecessary, and the next app keeps keyboard focus.
    panel.orderFrontRegardless();
    if !panel.isVisible() {
        return false;
    }
    PANEL.with(|slot| slot.replace(Some(panel)));
    let block = RcBlock::new(|_| dismiss());
    // AppKit copies the block and owns the one-shot timer on the main run loop.
    unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(12., false, &block);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_close_copy_never_promises_backup_for_an_inactive_setup() {
        let mut menu = Labels {
            english: true,
            phase: Phase::Setup,
            confirmed: None,
            action_owner: None,
            paused: false,
        };
        assert!(message(&menu, false).contains("Backup not configured."));
        menu.phase = Phase::Waiting;
        assert!(message(&menu, true).contains("Manual backup only."));
        menu.paused = true;
        assert!(message(&menu, false).contains("Automatic backup paused."));
        menu.paused = false;
        assert!(message(&menu, false).contains("your schedule"));
        assert!(message(&menu, false).contains("⌘Q"));
    }
}
