//! Transient visibility for headless scheduled scans:
//! * On macOS: an ephemeral menu bar icon (`NSStatusItem`) shown ONLY while a
//!   scheduled scan is running (no Dock icon, no window), with live progress,
//!   "Open DiskDiff", and "Cancel scan". Disappears as soon as the scan ends.
//! * On Linux: desktop notifications via `notify-send` (best-effort) when a
//!   scheduled scan starts and finishes.

use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Shared live state between the headless scan worker thread and the
/// platform status indicator.
pub struct LiveStatus {
    pub title: Mutex<String>,
    pub detail: Mutex<String>,
    pub cancelled: AtomicBool,
    pub cancel_hook: Mutex<Option<Arc<diskdiff_engine::Progress>>>,
}

impl LiveStatus {
    pub fn new(initial_title: impl Into<String>) -> Arc<Self> {
        Arc::new(LiveStatus {
            title: Mutex::new(initial_title.into()),
            detail: Mutex::new("Starting…".into()),
            cancelled: AtomicBool::new(false),
            cancel_hook: Mutex::new(None),
        })
    }

    pub fn set_text(&self, title: impl Into<String>, detail: impl Into<String>) {
        *self.title.lock() = title.into();
        *self.detail.lock() = detail.into();
    }

    pub fn set_progress(&self, progress: Option<Arc<diskdiff_engine::Progress>>) {
        *self.cancel_hook.lock() = progress;
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
        if let Some(p) = self.cancel_hook.lock().as_ref() {
            p.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }
}

/// Sends a best-effort desktop notification on Linux (`notify-send`).
#[cfg(target_os = "linux")]
pub fn notify(title: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args(["-a", "DiskDiff", "-i", "diskdiff", title, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

#[cfg(not(target_os = "linux"))]
pub fn notify(_title: &str, _body: &str) {}

/// Runs `work` on a background thread while presenting the platform's transient
/// scanning indicator on the main thread (macOS ephemeral menu bar icon;
/// Linux/other runs inline).
#[cfg(target_os = "macos")]
pub fn run_with_indicator<T: Send + 'static>(
    status: Arc<LiveStatus>,
    work: impl FnOnce(Arc<LiveStatus>) -> T + Send + 'static,
) -> T {
    mac::run(status, work)
}

#[cfg(not(target_os = "macos"))]
pub fn run_with_indicator<T: Send + 'static>(
    status: Arc<LiveStatus>,
    work: impl FnOnce(Arc<LiveStatus>) -> T + Send + 'static,
) -> T {
    work(status)
}

#[cfg(target_os = "macos")]
mod mac {
    use super::LiveStatus;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy, NSApplicationDelegate, NSEventMask,
        NSImage, NSMenu, NSMenuItem, NSRunningApplication, NSStatusBar, NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSBundle, NSDate, NSDefaultRunLoopMode, NSString};
    use std::path::Path;
    use std::sync::{Arc, OnceLock};
    use std::sync::atomic::Ordering::Relaxed;

    static LIVE: OnceLock<Arc<LiveStatus>> = OnceLock::new();

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "DiskDiffScanStatusActions"]
        struct Actions;

        impl Actions {
            #[unsafe(method(cancelScan:))]
            fn cancel_scan(&self, _sender: Option<&NSObject>) {
                if let Some(live) = LIVE.get() {
                    live.cancel();
                }
            }

            #[unsafe(method(openApp:))]
            fn open_app(&self, _sender: Option<&NSObject>) {
                launch_gui_app();
            }
        }

        unsafe impl NSObjectProtocol for Actions {}

        unsafe impl NSApplicationDelegate for Actions {
            // This process has DiskDiff's bundle id, so macOS takes it for the
            // running app: opening DiskDiff in Finder or the Dock lands here.
            #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
            fn should_handle_reopen(&self, _app: &NSApplication, _visible: bool) -> bool {
                launch_gui_app();
                false
            }
        }
    );

    /// Brings the app's window forward, or starts the app if only this scan runs.
    fn launch_gui_app() {
        let own_pid = std::process::id() as i32;
        let open = NSBundle::mainBundle().bundleIdentifier().and_then(|id| {
            NSRunningApplication::runningApplicationsWithBundleIdentifier(&id).iter().find(|app| {
                app.processIdentifier() != own_pid && app.activationPolicy() == NSApplicationActivationPolicy::Regular
            })
        });
        if let Some(app) = open {
            app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
            return;
        }
        let exe = std::env::current_exe().ok();
        let bundle = exe
            .as_deref()
            .and_then(Path::parent)
            .filter(|d| d.ends_with("Contents/MacOS"))
            .and_then(|d| {
                let app = d.parent()?.parent()?;
                (app.extension().is_some_and(|e| e == "app")).then(|| app.to_owned())
            });
        let mut cmd = std::process::Command::new("open");
        // A new instance: without -n, `open` would only reopen this process.
        cmd.arg("-n");
        match bundle {
            Some(app) => {
                cmd.arg("-a").arg(app);
            }
            None => {
                cmd.args(["-b", "app.diskdiff.native"]);
            }
        }
        let _ = cmd.spawn();
    }

    pub fn run<T: Send + 'static>(
        status: Arc<LiveStatus>,
        work: impl FnOnce(Arc<LiveStatus>) -> T + Send + 'static,
    ) -> T {
        let Some(mtm) = MainThreadMarker::new() else {
            return work(status);
        };
        let _ = LIVE.set(status.clone());

        let app = NSApplication::sharedApplication(mtm);
        // Accessory policy: menu bar item only, never shows a Dock icon or steals focus.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let bar = NSStatusBar::systemStatusBar();
        let item = bar.statusItemWithLength(NSVariableStatusItemLength);
        if let Some(btn) = item.button(mtm) {
            let sym = NSString::from_str("arrow.triangle.2.circlepath");
            let desc = NSString::from_str("DiskDiff scheduled scan");
            if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&sym, Some(&desc)) {
                img.setTemplate(true);
                btn.setImage(Some(&img));
            } else {
                btn.setTitle(&NSString::from_str("DiskDiff"));
            }
            btn.setToolTip(Some(&NSString::from_str("DiskDiff is running a scheduled scan")));
        }

        let actions: Retained<Actions> = unsafe { msg_send![Actions::alloc(mtm), init] };

        let menu = NSMenu::new(mtm);
        menu.setAutoenablesItems(false);
        app.setDelegate(Some(ProtocolObject::from_ref(&*actions)));
        // Without `run()`, this is what makes AppKit deliver reopen requests.
        app.finishLaunching();

        let title_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(&status.title.lock()),
                None,
                &NSString::from_str(""),
            )
        };
        title_item.setEnabled(false);

        let detail_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(&status.detail.lock()),
                None,
                &NSString::from_str(""),
            )
        };
        detail_item.setEnabled(false);

        let open_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Open DiskDiff"),
                Some(sel!(openApp:)),
                &NSString::from_str(""),
            )
        };
        unsafe { open_item.setTarget(Some(&actions)) };

        let cancel_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("Cancel scan"),
                Some(sel!(cancelScan:)),
                &NSString::from_str(""),
            )
        };
        unsafe { cancel_item.setTarget(Some(&actions)) };

        menu.addItem(&title_item);
        menu.addItem(&detail_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&open_item);
        menu.addItem(&cancel_item);
        item.setMenu(Some(&menu));

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_worker = done.clone();
        let status_worker = status.clone();
        let handle = std::thread::Builder::new()
            .name("scheduled-scan-worker".into())
            .spawn(move || {
                let result = work(status_worker);
                done_worker.store(true, Relaxed);
                result
            })
            .expect("spawn scheduled worker");

        // Pump AppKit events until the worker finishes so the status menu stays responsive.
        while !done.load(Relaxed) {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.25);
            let mode = unsafe { NSDefaultRunLoopMode };
            if let Some(ev) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
                app.sendEvent(&ev);
                app.updateWindows();
            }
            let title = status.title.lock().clone();
            let detail = status.detail.lock().clone();
            title_item.setTitle(&NSString::from_str(&title));
            detail_item.setTitle(&NSString::from_str(&detail));
            if status.is_cancelled() {
                cancel_item.setEnabled(false);
                cancel_item.setTitle(&NSString::from_str("Cancelling…"));
            }
        }

        bar.removeStatusItem(&item);
        handle.join().expect("scheduled scan worker panicked")
    }
}
