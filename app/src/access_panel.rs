//! Opens the Full Disk Access settings with a small window beside them that
//! holds DiskDiff's icon, to drag into the list. macOS can't be told to show a
//! particular app in that list, and it's long; dragging DiskDiff in adds it if
//! it's missing and turns it on.

use crate::state::AppState;
use gpui_kit::*;

const SETTINGS_URL: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles";

/// Opens Full Disk Access in System Settings, with the drag window while
/// DiskDiff doesn't have access yet.
pub fn open_settings(state: &Entity<AppState>, cx: &mut App) {
    cx.open_url(SETTINGS_URL);
    #[cfg(target_os = "macos")]
    {
        state.update(cx, |s, cx| s.check_access(cx));
        if state.read(cx).full_access != Some(true) {
            show(state.clone(), cx);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = state;
}

/// Whether there's an app to drag: a bare binary (`cargo run`) borrows the
/// terminal's permissions, so adding it to the list wouldn't help.
pub fn can_drag() -> bool {
    #[cfg(target_os = "macos")]
    return mac::is_bundled();
    #[cfg(not(target_os = "macos"))]
    false
}

#[cfg(target_os = "macos")]
fn show(state: Entity<AppState>, cx: &mut App) {
    use std::time::Duration;

    let Some(id) = mac::show() else { return };
    cx.spawn(async move |cx| {
        // System Settings takes a moment to open its window. After that the
        // panel stays where it is, so the user can move it.
        for _ in 0..20 {
            if mac::place_beside_settings(id) {
                break;
            }
            cx.background_executor().timer(Duration::from_millis(150)).await;
        }
        // Goes away with System Settings, or once DiskDiff has access.
        let mut settings_seen = false;
        while mac::is_open(id) {
            let running = mac::settings_running();
            let granted = cx.update(|cx| {
                state.update(cx, |s, cx| s.check_access(cx));
                state.read(cx).full_access == Some(true)
            });
            if granted || (settings_seen && !running) {
                break;
            }
            settings_seen |= running;
            cx.background_executor().timer(Duration::from_secs(1)).await;
        }
        mac::close(id);
    })
    .detach();
}

#[cfg(target_os = "macos")]
mod mac {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSBackingStoreType, NSCursor, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
        NSDraggingSource, NSEvent, NSFloatingWindowLevel, NSFont, NSImageScaling, NSImageView, NSLayoutAttribute, NSPanel,
        NSRunningApplication, NSScreen, NSStackView, NSTextField, NSUserInterfaceLayoutOrientation, NSView,
        NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
    };
    use objc2_core_graphics::{
        CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowBounds,
        kCGWindowLayer, kCGWindowOwnerPID,
    };
    use objc2_foundation::{
        NSArray, NSBundle, NSDictionary, NSEdgeInsets, NSNumber, NSPoint, NSRect, NSSize, NSString, ns_string,
    };
    use std::cell::RefCell;

    /// Space between the panel and System Settings' window.
    const GAP: f64 = 12.;
    const ICON: f64 = 64.;

    /// The open panel and its id; a newer panel replaces an older one.
    struct Open {
        id: u64,
        panel: Retained<NSPanel>,
    }

    thread_local! {
        static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
    }

    define_class!(
        /// DiskDiff's icon, dragged as DiskDiff.app's file URL: what Finder
        /// hands System Settings too.
        #[unsafe(super(NSImageView))]
        #[thread_kind = MainThreadOnly]
        #[name = "DiskDiffAppIconDragSource"]
        struct AppIcon;

        unsafe impl NSObjectProtocol for AppIcon {}

        impl AppIcon {
            // The panel never makes DiskDiff active, so the first click has to
            // start the drag.
            #[unsafe(method(acceptsFirstMouse:))]
            fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
                true
            }

            #[unsafe(method(resetCursorRects))]
            fn reset_cursor_rects(&self) {
                self.addCursorRect_cursor(self.bounds(), &NSCursor::openHandCursor());
            }

            // Swallowed, or the drag events would go to the window instead.
            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, _event: &NSEvent) {}

            #[unsafe(method(mouseDragged:))]
            fn mouse_dragged(&self, event: &NSEvent) {
                let url = NSBundle::mainBundle().bundleURL();
                let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), ProtocolObject::from_ref(&*url));
                let image = self.image();
                let contents: Option<&AnyObject> = image.as_deref().map(|i| i.as_ref());
                // SAFETY: an NSImage is one of the documented content types.
                unsafe { item.setDraggingFrame_contents(self.bounds(), contents) };
                self.beginDraggingSessionWithItems_event_source(
                    &NSArray::from_retained_slice(&[item]),
                    event,
                    ProtocolObject::from_ref(self),
                );
            }
        }

        unsafe impl NSDraggingSource for AppIcon {
            #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
            fn operation_mask(&self, _session: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
                if context == NSDraggingContext::OutsideApplication {
                    NSDragOperation::Copy | NSDragOperation::Link | NSDragOperation::Generic
                } else {
                    NSDragOperation::None
                }
            }
        }
    );

    pub fn is_bundled() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    /// Opens the panel at the bottom of the screen, where it waits for System
    /// Settings. Returns its id, or `None` without an app to drag.
    pub fn show() -> Option<u64> {
        let mtm = MainThreadMarker::new()?;
        if !is_bundled() {
            return None;
        }
        let panel = build(mtm);
        if let Some(screen) = NSScreen::mainScreen(mtm) {
            let visible = screen.visibleFrame();
            let size = panel.frame().size;
            panel.setFrameOrigin(NSPoint::new(
                visible.origin.x + (visible.size.width - size.width) / 2.,
                visible.origin.y + 40.,
            ));
        }
        panel.orderFrontRegardless();
        let old = OPEN.take();
        let id = old.as_ref().map_or(0, |o| o.id + 1);
        if let Some(old) = old {
            old.panel.close();
        }
        OPEN.set(Some(Open { id, panel }));
        Some(id)
    }

    fn panel(id: u64) -> Option<Retained<NSPanel>> {
        OPEN.with_borrow(|open| open.as_ref().filter(|o| o.id == id).map(|o| o.panel.clone()))
    }

    /// False once the user closed the panel or a newer one replaced it.
    pub fn is_open(id: u64) -> bool {
        panel(id).is_some_and(|p| p.isVisible())
    }

    pub fn close(id: u64) {
        // Kept in OPEN while closed, so ids never repeat.
        if let Some(panel) = panel(id) {
            panel.close();
        }
    }

    fn build(mtm: MainThreadMarker) -> Retained<NSPanel> {
        let app_path = NSBundle::mainBundle().bundlePath();
        let icon: Retained<AppIcon> = unsafe { msg_send![AppIcon::alloc(mtm), init] };
        icon.setImage(Some(&NSWorkspace::sharedWorkspace().iconForFile(&app_path)));
        icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        icon.unregisterDraggedTypes();
        icon.setToolTip(Some(ns_string!("Drag DiskDiff into the list in System Settings")));
        icon.widthAnchor().constraintEqualToConstant(ICON).setActive(true);
        icon.heightAnchor().constraintEqualToConstant(ICON).setActive(true);

        let label = NSTextField::labelWithString(ns_string!("Drag DiskDiff into the list"), mtm);
        label.setFont(Some(&NSFont::boldSystemFontOfSize(13.)));

        let views: [&NSView; 2] = [&icon, &label];
        let content = NSStackView::stackViewWithViews(&NSArray::from_slice(&views), mtm);
        content.setOrientation(NSUserInterfaceLayoutOrientation::Horizontal);
        content.setAlignment(NSLayoutAttribute::CenterY);
        content.setSpacing(14.);
        content.setEdgeInsets(NSEdgeInsets { top: 14., left: 14., bottom: 14., right: 20. });

        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            NSPanel::alloc(mtm),
            NSRect::ZERO,
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::UtilityWindow
                | NSWindowStyleMask::NonactivatingPanel,
            NSBackingStoreType::Buffered,
            false,
        );
        // SAFETY: the panel is kept alive by `Retained`, not by AppKit.
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setTitle(ns_string!("Full Disk Access"));
        panel.setFloatingPanel(true);
        panel.setLevel(NSFloatingWindowLevel);
        // Stays up while System Settings is in front, and if DiskDiff is hidden.
        panel.setHidesOnDeactivate(false);
        panel.setCanHide(false);
        panel.setCollectionBehavior(NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary);
        let size = content.fittingSize();
        panel.setContentView(Some(&content));
        panel.setContentSize(size);
        panel
    }

    fn settings_pids() -> Vec<i32> {
        NSRunningApplication::runningApplicationsWithBundleIdentifier(ns_string!("com.apple.systempreferences"))
            .iter()
            .map(|app| app.processIdentifier())
            .collect()
    }

    pub fn settings_running() -> bool {
        !settings_pids().is_empty()
    }

    /// Puts the panel beside System Settings' window. False while that window
    /// isn't open yet.
    pub fn place_beside_settings(id: u64) -> bool {
        let Some(mtm) = MainThreadMarker::new() else { return true };
        // Closed already: nothing left to place.
        let Some(panel) = panel(id).filter(|p| p.isVisible()) else { return true };
        let Some(settings) = settings_window(mtm) else { return false };
        let screens = NSScreen::screens(mtm);
        let Some(screen) = screens.iter().find(|s| overlaps(s.frame(), settings)).or_else(|| NSScreen::mainScreen(mtm)) else {
            return false;
        };
        panel.setFrameOrigin(beside(settings, screen.visibleFrame(), panel.frame().size));
        panel.orderFrontRegardless();
        true
    }

    /// System Settings' main window, in AppKit's coordinates. Window bounds
    /// can be read without Screen Recording permission; only titles need it.
    fn settings_window(mtm: MainThreadMarker) -> Option<NSRect> {
        let pids = settings_pids();
        if pids.is_empty() {
            return None;
        }
        let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let windows = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
        // SAFETY: documented to hold dictionaries with string keys.
        let windows: &NSArray<NSDictionary<NSString, AnyObject>> = unsafe { &*(&raw const *windows).cast() };
        let (pid_key, layer_key, bounds_key) = unsafe { (kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds) };
        let number = |w: &NSDictionary<NSString, AnyObject>, key: &NSString| {
            w.objectForKey(key).and_then(|v| v.downcast::<NSNumber>().ok()).map(|n| n.intValue())
        };
        let bounds = windows
            .iter()
            .filter(|w| number(w, pid_key.as_ref()).is_some_and(|pid| pids.contains(&pid)) && number(w, layer_key.as_ref()) == Some(0))
            .filter_map(|w| {
                let dict = w.objectForKey(bounds_key.as_ref())?.downcast::<NSDictionary>().ok()?;
                let mut rect = NSRect::ZERO;
                // SAFETY: NSDictionary and CFDictionary are toll-free bridged.
                unsafe { CGRectMakeWithDictionaryRepresentation(Some(&*(&raw const *dict).cast()), &mut rect) }.then_some(rect)
            })
            .max_by(|a, b| (a.size.width * a.size.height).total_cmp(&(b.size.width * b.size.height)))?;
        // Core Graphics measures from the top of the primary screen, AppKit
        // from its bottom.
        let primary = NSScreen::screens(mtm).firstObject()?.frame();
        let y = primary.origin.y + primary.size.height - (bounds.origin.y + bounds.size.height);
        Some(NSRect::new(NSPoint::new(bounds.origin.x, y), bounds.size))
    }

    fn overlaps(a: NSRect, b: NSRect) -> bool {
        a.origin.x < b.origin.x + b.size.width
            && b.origin.x < a.origin.x + a.size.width
            && a.origin.y < b.origin.y + b.size.height
            && b.origin.y < a.origin.y + a.size.height
    }

    /// Where the panel goes: centred under the window; without room there,
    /// beside it on the right, else on the left. Always inside `visible`.
    fn beside(window: NSRect, visible: NSRect, panel: NSSize) -> NSPoint {
        let visible_right = visible.origin.x + visible.size.width;
        let visible_top = visible.origin.y + visible.size.height;
        let mut x = window.origin.x + (window.size.width - panel.width) / 2.;
        let mut y = window.origin.y - panel.height - GAP;
        if y < visible.origin.y {
            let right = window.origin.x + window.size.width + GAP;
            x = if right + panel.width <= visible_right { right } else { window.origin.x - GAP - panel.width };
            y = window.origin.y;
        }
        NSPoint::new(
            x.min(visible_right - panel.width).max(visible.origin.x),
            y.min(visible_top - panel.height).max(visible.origin.y),
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
            NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
        }

        #[test]
        fn panel_goes_under_then_right_then_left_of_settings() {
            let visible = rect(0., 0., 1400., 900.);
            let panel = NSSize::new(340., 120.);
            assert_eq!(beside(rect(300., 200., 700., 600.), visible, panel), NSPoint::new(480., 68.));
            assert_eq!(beside(rect(300., 50., 700., 600.), visible, panel), NSPoint::new(1012., 50.));
            assert_eq!(beside(rect(600., 50., 700., 600.), visible, panel), NSPoint::new(248., 50.));
        }

        #[test]
        fn panel_stays_on_the_screen() {
            // A second screen left of the primary one, filled by the window.
            let visible = rect(-1400., 0., 1400., 900.);
            let panel = NSSize::new(340., 120.);
            assert_eq!(beside(rect(-1400., 0., 1400., 900.), visible, panel), NSPoint::new(-1400., 0.));
        }
    }
}
