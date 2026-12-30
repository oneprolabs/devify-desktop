//! macOS window presentation and status item. The task coordinator lives in lib.rs.
use crate::{
    app_data, app_exiting, build_flavor, capabilities, config_runtime, entitlements, settings,
    UploadState,
};
use chrono::{DateTime, Local};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSWindow};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Manager, RunEvent, WindowEvent,
};

mod close_hint;

const WINDOW_EVENT: &str = "main-window-presented";
const TRAY: &str = "backup-status";
const CLOSE_TIMEOUT: Duration = Duration::from_secs(6);

pub(super) struct Desktop {
    presented: AtomicBool,
    close: Mutex<CloseFlow>,
    hint_seen: AtomicBool,
    network_wait: AtomicBool,
    menu: OnceLock<Items>,
    menu_state: Mutex<MenuState>,
    pause_busy: AtomicBool,
    pause_failed: AtomicBool,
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

struct Items {
    open: MenuItem<tauri::Wry>,
    backup: MenuItem<tauri::Wry>,
    success: MenuItem<tauri::Wry>,
    pause: MenuItem<tauri::Wry>,
    resume: MenuItem<tauri::Wry>,
    settings: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
}

#[derive(PartialEq, Eq, Clone, Debug)]
struct Labels {
    english: bool,
    phase: Phase,
    confirmed: Option<DateTime<Local>>,
    action_owner: Option<settings::UploadOwner>,
    paused: bool,
}

#[derive(Default)]
struct MenuState {
    inputs: Option<MenuInputs>,
    scheduled: Option<Labels>,
    displayed: Option<Labels>,
}

#[derive(PartialEq, Eq)]
struct MenuInputs {
    revision: u64,
    auth_generation: Option<u64>,
    automatic_allowed: bool,
    uploading: Vec<String>,
    network_wait: bool,
}

impl MenuInputs {
    fn read(app: &AppHandle, data: &std::path::Path, value: &settings::AppSettings) -> Self {
        Self {
            revision: value.settings_revision,
            auth_generation: crate::desktop_credentials::generation().ok(),
            automatic_allowed: !value.runtime.sources.is_empty()
                && entitlements::require(data, &value.devify.base_url, capabilities::INGEST_AUTO)
                    .is_ok(),
            uploading: app
                .state::<UploadState>()
                .syncing
                .uploading_accounts()
                .unwrap_or_default(),
            network_wait: app.state::<Desktop>().network_wait.load(Ordering::Relaxed),
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Phase {
    SignIn,
    Setup,
    Paused,
    Manual,
    Preparing,
    Uploading,
    Confirming,
    Authorization,
    Network,
    PendingConfig,
    Attention,
    Waiting,
}

impl Phase {
    fn label(self, english: bool) -> &'static str {
        let (zh, en) = match self {
            Self::SignIn => ("需要登录", "Sign in to back up"),
            Self::Setup => ("尚未配置备份", "Backup not configured"),
            Self::Paused => ("自动备份已暂停", "Automatic backup paused"),
            Self::Manual => ("仅手动备份", "Manual backup only"),
            Self::Preparing => ("正在准备备份", "Preparing backup"),
            Self::Uploading => ("正在上传", "Uploading backup"),
            Self::Confirming => ("等待服务端确认", "Awaiting server confirmation"),
            Self::Authorization => ("需要重新授权", "Backup authorization needed"),
            Self::Network => ("等待可用网络", "Waiting for network"),
            Self::PendingConfig => ("等待设置确认", "Awaiting backup settings"),
            Self::Attention => ("备份需要处理", "Backup needs attention"),
            Self::Waiting => ("等待下次备份", "Waiting for next backup"),
        };
        if english {
            en
        } else {
            zh
        }
    }
}

pub(super) fn setup(app: &tauri::App) -> tauri::Result<()> {
    app.manage(Desktop {
        presented: AtomicBool::new(true),
        close: Mutex::new(CloseFlow::default()),
        hint_seen: AtomicBool::new(false),
        network_wait: AtomicBool::new(false),
        menu: OnceLock::new(),
        menu_state: Mutex::new(MenuState::default()),
        pause_busy: AtomicBool::new(false),
        pause_failed: AtomicBool::new(false),
    });
    observe_presentation(app.handle());
    let items = Items {
        open: MenuItem::with_id(
            app,
            "backup-open",
            build_flavor::APP_NAME,
            true,
            None::<&str>,
        )?,
        backup: MenuItem::with_id(app, "backup-phase", "", false, None::<&str>)?,
        success: MenuItem::with_id(app, "backup-confirmed", "", false, None::<&str>)?,
        pause: MenuItem::with_id(app, "backup-pause", "", false, None::<&str>)?,
        resume: MenuItem::with_id(app, "backup-resume", "", false, None::<&str>)?,
        settings: MenuItem::with_id(app, "backup-settings", "", true, None::<&str>)?,
        quit: MenuItem::with_id(app, "backup-quit", "", true, None::<&str>)?,
    };
    let menu = Menu::with_items(
        app,
        &[
            &items.open,
            &PredefinedMenuItem::separator(app)?,
            &items.backup,
            &items.success,
            &items.pause,
            &items.resume,
            &PredefinedMenuItem::separator(app)?,
            &items.settings,
            &items.quit,
        ],
    )?;
    TrayIconBuilder::with_id(TRAY)
        .icon(Image::new(
            include_bytes!("../icons/tray-template.rgba"),
            36,
            36,
        ))
        .icon_as_template(true)
        .tooltip(build_flavor::APP_NAME)
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "backup-open" => show_main(app),
            "backup-settings" if !app_exiting() => {
                show_main(app);
                let _ = app.emit_to("main", "open-backup-settings", ());
            }
            "backup-pause" => change_pause(app, true),
            "backup-resume" => change_pause(app, false),
            "backup-quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;
    let _ = app.state::<Desktop>().menu.set(items);
    let data = app_data(app.handle());
    let value = settings::load(&data).unwrap_or_default();
    app.state::<Desktop>()
        .hint_seen
        .store(value.background_hint_seen, Ordering::Relaxed);
    update_menu(app.handle(), &data, &value);
    Ok(())
}

// A share extension may open a URL without sending the normal Dock reopen event.
// Only the exact inbox wake URL for this build may bring its main window forward.
fn is_wechat_share_open(urls: &[url::Url], development: bool) -> bool {
    let (link, trailing_slash) = if development {
        ("devify-dev://wechat-share", "devify-dev://wechat-share/")
    } else {
        ("devify://wechat-share", "devify://wechat-share/")
    };
    urls.iter()
        .any(|url| url.as_str() == link || url.as_str() == trailing_slash)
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
        RunEvent::Opened { urls, .. } if is_wechat_share_open(&urls, build_flavor::DEVELOPMENT) => {
            // Preserve the existing fullscreen Space; a cold launch already shows its main window.
            if app.try_state::<Desktop>().is_some() {
                show_main(app);
            }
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
        close_hint::dismiss();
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
    let closed = if let Ok(mut close) = state.close.lock() {
        if close.transitioning() && !visible && !app_hidden && !minimized {
            return; // In-flight fullscreen changes can temporarily order out the window.
        }
        !presented && !minimized && close.finish_hide()
    } else {
        false
    };
    set_presented(app, presented);
    if presented {
        close_hint::dismiss();
    } else if closed && !app_exiting() && !state.hint_seen.load(Ordering::Relaxed) {
        close_hint::offer(app);
    }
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

pub(super) fn set_network_wait(app: &AppHandle, waiting: bool) {
    if let Some(state) = app.try_state::<Desktop>() {
        state.network_wait.store(waiting, Ordering::Relaxed);
    }
}

fn configured_source(value: &settings::AppSettings, owner: &settings::UploadOwner) -> bool {
    let account = &owner.account_id;
    let connected = if crate::whatsapp::is_account(account) {
        value.connectors.whatsapp_enabled
    } else {
        value.connectors.wechat_enabled
    };
    connected
        && value.runtime.sources.get(account).is_some_and(|source| {
            source.completed
                && !source.draft
                && source.backup_enabled != Some(false)
                && source
                    .owner
                    .as_ref()
                    .is_some_and(|saved| config_runtime::same_principal(saved, owner))
                && value
                    .chat
                    .allowed_usernames
                    .get(account)
                    .is_some_and(|chats| !chats.is_empty())
        })
}

fn labels(data: &std::path::Path, value: &settings::AppSettings, inputs: &MenuInputs) -> Labels {
    let signed_in = value
        .devify
        .resolved_base_url()
        .ok()
        .is_some_and(|base| crate::desktop_credentials::load(data, &base).is_ok());
    let principal = config_runtime::local_owner(data, value, "").ok();
    let owners: Vec<_> = value
        .runtime
        .sources
        .iter()
        .filter_map(|(account, source)| {
            let mut owner = principal.as_ref()?.clone();
            owner.account_id.clone_from(account);
            configured_source(value, &owner).then_some((owner, source))
        })
        .collect();
    let active = &inputs.uploading;
    let capability = !owners.is_empty() && inputs.automatic_allowed;
    let jobs: Vec<_> = value
        .upload_queue
        .iter()
        .filter(|job| {
            job.owner.as_ref().is_some_and(|owner| {
                owners
                    .iter()
                    .any(|(live, _)| config_runtime::same_principal(owner, live))
            })
        })
        .collect();
    let paused = !config_runtime::backup_enabled(value);
    let manual = value.backup.mode == "manual";
    let phase = if !signed_in {
        Phase::SignIn
    } else if owners.is_empty() {
        Phase::Setup
    } else if jobs.iter().any(|job| {
        active.contains(&job.account_id)
            && job.create_started == Some(true)
            && matches!(job.status.as_str(), "running" | "uploading")
    }) {
        Phase::Uploading
    } else if owners
        .iter()
        .any(|(owner, _)| active.contains(&owner.account_id))
    {
        Phase::Preparing
    } else if paused {
        Phase::Paused
    } else if manual {
        Phase::Manual
    } else if !capability
        || owners
            .iter()
            .any(|(owner, s)| crate::task_runtime::wechat_backup_needs_keys(&owner.account_id, s))
    {
        Phase::Authorization
    } else if inputs.network_wait
        || owners.iter().any(|(_, source)| {
            source
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("网络") || e.contains("连接服务超时"))
        })
    {
        Phase::Network
    } else if jobs.iter().any(|job| job.status == "processing") {
        Phase::Confirming
    } else if owners.iter().any(|(owner, _)| {
        value
            .runtime
            .pending
            .iter()
            .any(|m| config_runtime::same_principal(owner, &m.owner))
    }) {
        Phase::PendingConfig
    } else if value.runtime.last_error.is_some()
        || owners.iter().any(|(_, s)| s.last_error.is_some())
        || jobs
            .iter()
            .any(|j| j.status == "failed" && !j.legacy_failure_confirmed)
    {
        Phase::Attention
    } else {
        Phase::Waiting
    };
    Labels {
        english: value.language.ui_language() == "English",
        phase,
        confirmed: last_confirmation(&owners, &jobs),
        // Stopping automatic backup must remain available even after authorization expires.
        // Resuming still requires the automatic-backup capability.
        action_owner: if !manual && (!paused || capability) {
            owners
                .iter()
                .map(|(owner, _)| owner)
                .min_by_key(|owner| &owner.account_id)
                .cloned()
        } else {
            None
        },
        paused,
    }
}

fn last_confirmation(
    owners: &[(settings::UploadOwner, &config_runtime::Source)],
    jobs: &[&settings::UploadJob],
) -> Option<DateTime<Local>> {
    let saved = owners
        .iter()
        .filter_map(|(_, source)| source.last_backup_confirmed_at.as_deref())
        .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
        .max();
    // Old installations can show verified retained history until a new confirmation
    // is recorded. Comparison first avoids re-verifying every historical archive.
    jobs.iter()
        .rev()
        .fold(saved, |latest, job| {
            if job.status != "completed" || crate::upload_job_has_pending_sync(job) {
                return latest;
            }
            let Ok(at) = DateTime::parse_from_rfc3339(&job.updated_at) else {
                return latest;
            };
            if latest.is_none_or(|last| at > last) && crate::upload_completion_is_verified(job) {
                Some(at)
            } else {
                latest
            }
        })
        .map(|at| at.with_timezone(&Local))
}

pub(super) fn update_menu(app: &AppHandle, data: &std::path::Path, value: &settings::AppSettings) {
    let Some(state) = app.try_state::<Desktop>() else {
        return;
    };
    if state.menu.get().is_none() || app_exiting() {
        return;
    }
    let inputs = MenuInputs::read(app, data, value);
    let next = {
        let Ok(mut menu) = state.menu_state.lock() else {
            return;
        };
        if menu
            .inputs
            .as_ref()
            .is_some_and(|previous| previous.revision > inputs.revision || *previous == inputs)
        {
            return;
        }
        let next = labels(data, value, &inputs);
        menu.inputs = Some(inputs);
        if menu.scheduled.as_ref() == Some(&next) {
            return;
        }
        menu.scheduled = Some(next.clone());
        next
    };
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state = handle.state::<Desktop>();
        if app_exiting()
            || !state.menu_state.lock().is_ok_and(|menu| {
                menu.scheduled.as_ref() == Some(&next) && menu.displayed.as_ref() != Some(&next)
            })
        {
            return;
        }
        let Some(items) = state.menu.get() else {
            return;
        };
        let english = next.english;
        let text = |zh, en| if english { en } else { zh };
        let _ = items.open.set_text(format!(
            "{} {}",
            text("打开", "Open"),
            build_flavor::APP_NAME
        ));
        let time = next
            .confirmed
            .map(|time| time.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "—".into());
        let _ = items.success.set_text(format!(
            "{} {time}",
            text("最近成功备份：", "Last confirmed backup:")
        ));
        let _ = items
            .pause
            .set_text(text("暂停自动备份", "Pause automatic backup"));
        let _ = items
            .resume
            .set_text(text("恢复自动备份", "Resume automatic backup"));
        let _ = items.settings.set_text(text("备份设置", "Backup settings"));
        let _ = items.quit.set_text(format!(
            "{} {}",
            text("退出", "Quit"),
            build_flavor::APP_NAME
        ));
        if let Ok(mut menu) = state.menu_state.lock() {
            menu.displayed = Some(next);
        }
        update_pause_items(&state);
    });
}

fn update_pause_items(state: &Desktop) {
    let (Some(items), Ok(menu)) = (state.menu.get(), state.menu_state.lock()) else {
        return;
    };
    let Some(labels) = &menu.displayed else {
        return;
    };
    let phase = labels.phase.label(labels.english);
    let failed = state.pause_failed.load(Ordering::Relaxed);
    let status = if failed && labels.english {
        format!("Could not change backup settings · {phase}")
    } else if failed {
        format!("未能更改备份设置 · {phase}")
    } else {
        phase.to_string()
    };
    let enabled = labels.action_owner.is_some() && !state.pause_busy.load(Ordering::Relaxed);
    let _ = items.backup.set_text(status);
    let _ = items.pause.set_enabled(enabled && !labels.paused);
    let _ = items.resume.set_enabled(enabled && labels.paused);
}

fn change_pause(app: &AppHandle, paused: bool) {
    if app_exiting() {
        return;
    }
    let state = app.state::<Desktop>();
    let owner = state.menu_state.lock().ok().and_then(|menu| {
        let displayed = menu.displayed.as_ref()?;
        if displayed.paused == paused {
            return None;
        }
        displayed.action_owner.clone()
    });
    let Some(owner) = owner else {
        return;
    };
    if state.pause_busy.swap(true, Ordering::AcqRel) {
        return;
    }
    state.pause_failed.store(false, Ordering::Relaxed);
    update_pause_items(&state);
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let data = app_data(&app);
        let result = crate::runtime_commands::apply_backup_pause(app.clone(), paused, |value| {
            let live = config_runtime::local_owner(&data, value, &owner.account_id)?;
            if !config_runtime::same_principal(&live, &owner)
                || !configured_source(value, &live)
                || value.backup.mode == "manual"
                || app_exiting()
            {
                return Err("当前备份配置已改变，请重新打开菜单。".into());
            }
            if !paused {
                entitlements::require(&data, &live.base_url, capabilities::INGEST_AUTO)?;
            }
            Ok(())
        });
        if result.is_err() {
            crate::runtime_commands::emit_task_runtime(&app);
        }
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let state = handle.state::<Desktop>();
            state.pause_failed.store(result.is_err(), Ordering::Relaxed);
            state.pause_busy.store(false, Ordering::Release);
            update_pause_items(&state);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_variants_exact_wechat_share_link_restores_the_window() {
        let url = |value: &str| url::Url::parse(value).unwrap();
        for development in [false, true] {
            let expected = if development { "devify-dev" } else { "devify" };
            let other = if development { "devify" } else { "devify-dev" };
            for suffix in ["", "/"] {
                assert!(is_wechat_share_open(
                    &[url(&format!("{expected}://wechat-share{suffix}"))],
                    development
                ));
            }
            for value in [
                format!("{other}://wechat-share"),
                format!("{expected}://auth/callback?code=fixture"),
                format!("{expected}://wechat-share?extra=1"),
                format!("{expected}://wechat-share#extra"),
                format!("{expected}://wechat-share/other"),
                format!("{expected}://user@wechat-share"),
                "https://wechat-share".into(),
            ] {
                assert!(
                    !is_wechat_share_open(&[url(&value)], development),
                    "{value}"
                );
            }
            assert!(!is_wechat_share_open(&[], development));
        }
    }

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
    fn cancelled_fullscreen_close_cannot_hide_a_reopened_window() {
        let mut state = CloseFlow::default();
        state.fullscreen_transition = Some(Instant::now());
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

    fn configured_fixture() -> (
        tempfile::TempDir,
        settings::AppSettings,
        settings::UploadOwner,
    ) {
        let data = tempfile::tempdir().unwrap();
        let owner = settings::UploadOwner {
            base_url: "http://127.0.0.1:10209".into(),
            account_id: "fixture".into(),
            user_id: 1,
            device_id: "fixture-device".into(),
            space_id: "fixture-space".into(),
        };
        let mut value = settings::AppSettings::default();
        value.devify.base_url = owner.base_url.clone();
        value.devify.active_space_id = Some(owner.space_id.clone());
        value.devify.device_id = owner.device_id.clone();
        config_runtime::set_backup_enabled(&mut value, true);
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        let access = format!(
            "x.{}.x",
            URL_SAFE_NO_PAD
                .encode(br#"{"user_id":1,"device_id":"fixture-device","exp":4102444800}"#)
        );
        crate::desktop_credentials::save(
            data.path(),
            &crate::desktop_credentials::Credentials {
                base_url: owner.base_url.clone(),
                access,
                refresh: "fixture".into(),
                device_session: None,
                session_device_id: None,
            },
        )
        .unwrap();
        for account in [owner.account_id.as_str(), "15555550123@s.whatsapp.net"] {
            value.runtime.sources.insert(
                account.into(),
                config_runtime::Source {
                    completed: true,
                    owner: Some(settings::UploadOwner {
                        account_id: account.into(),
                        ..owner.clone()
                    }),
                    ..Default::default()
                },
            );
            value
                .chat
                .allowed_usernames
                .insert(account.into(), vec!["chat".into()]);
        }
        (data, value, owner)
    }

    #[test]
    fn disconnected_connectors_do_not_offer_automatic_backup() {
        let (data, mut value, owner) = configured_fixture();
        let inputs = MenuInputs {
            revision: 0,
            auth_generation: None,
            automatic_allowed: true,
            uploading: vec![],
            network_wait: false,
        };
        let whatsapp = settings::UploadOwner {
            account_id: "15555550123@s.whatsapp.net".into(),
            ..owner.clone()
        };
        assert!(configured_source(&value, &owner));
        assert!(configured_source(&value, &whatsapp));
        value.connectors.wechat_enabled = false;
        assert!(!configured_source(&value, &owner));
        assert!(configured_source(&value, &whatsapp));
        value.connectors.whatsapp_enabled = false;
        assert!(!configured_source(&value, &whatsapp));
        let menu = labels(data.path(), &value, &inputs);
        assert_eq!(menu.phase, Phase::Setup);
        assert!(menu.action_owner.is_none());
    }

    #[test]
    fn expired_automatic_permission_allows_pause_but_not_resume() {
        let (data, mut value, _) = configured_fixture();
        let mut inputs = MenuInputs {
            revision: 0,
            auth_generation: None,
            automatic_allowed: false,
            uploading: vec![],
            network_wait: false,
        };
        let menu = labels(data.path(), &value, &inputs);
        assert_eq!(menu.phase, Phase::Authorization);
        assert!(
            menu.action_owner.is_some(),
            "user can always pause configured automatic backup"
        );
        config_runtime::set_backup_enabled(&mut value, false);
        assert!(labels(data.path(), &value, &inputs).action_owner.is_none());
        inputs.automatic_allowed = true;
        assert!(labels(data.path(), &value, &inputs).action_owner.is_some());
    }

    #[test]
    fn recent_backup_ignores_later_scans_and_unverified_completions() {
        let owner = settings::UploadOwner {
            base_url: "http://127.0.0.1:10209".into(),
            account_id: "fixture".into(),
            user_id: 1,
            device_id: "fixture-device".into(),
            space_id: "fixture-space".into(),
        };
        let mut job = settings::UploadJob {
            id: "confirmed".into(),
            owner: Some(owner.clone()),
            account_id: owner.account_id.clone(),
            space_id: owner.space_id.clone(),
            scope: Some(settings::UploadScope {
                base_url: owner.base_url.clone(),
                usernames: vec![],
                since: None,
                until: None,
                message_selection: Default::default(),
            }),
            batch_id: Some(1),
            status: "completed".into(),
            updated_at: "2026-11-29T01:00:00Z".into(),
            ..Default::default()
        };
        job.verified_completion_digest = crate::upload_completion_digest(&job);
        assert!(job.verified_completion_digest.is_some());
        let mut unverified = job.clone();
        unverified.updated_at = "2026-11-30T01:00:00Z".into();
        let mut source = config_runtime::Source {
            last_run_at: Some("2026-12-01T01:00:00Z".into()),
            ..Default::default()
        };
        let owners = [(owner.clone(), &source)];
        let confirmed = last_confirmation(&owners, &[&job, &unverified]).unwrap();
        assert_eq!(
            confirmed.timestamp(),
            DateTime::parse_from_rfc3339(&job.updated_at)
                .unwrap()
                .timestamp()
        );
        source.last_backup_confirmed_at = Some("2026-12-02T01:00:00Z".into());
        assert!(last_confirmation(&[(owner, &source)], &[]).unwrap() > confirmed);
    }
}
