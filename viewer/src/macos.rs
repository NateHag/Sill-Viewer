//! Mac only: bring the window back with AppKit directly, hide the macOS menu bar and sliding
//! title bar while streaming in full screen so they never block the top of the remote desktop,
//! and measure any visible full-screen title bar if one is present.

use objc2_app_kit::{NSApplication, NSApplicationPresentationOptions, NSWindowStyleMask};
use objc2_foundation::MainThreadMarker;

/// Restores and fronts the app's window, and makes the app active. Main thread only (the tray's
/// events arrive there); elsewhere it does nothing.
pub fn show_window() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    for w in app.windows().iter() {
        // The menu bar icon has a window too; it cannot become the main window.
        if !unsafe { w.canBecomeMainWindow() } {
            continue;
        }
        if w.isMiniaturized() {
            unsafe { w.deminiaturize(None) };
        }
        w.makeKeyAndOrderFront(None);
    }
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
}

/// In native macOS full screen, AppKit can keep (or slide down) the system menu bar and
/// `NSToolbarFullScreenWindow` title bar right over the top ~62 pt of the remote desktop,
/// blocking tabs and buttons. Switching presentation options to `HideDock | HideMenuBar` while
/// active in full screen keeps both hidden so the entire remote screen is clickable; leaving full
/// screen restores default presentation options.
pub fn sync_fullscreen_chrome(want_hidden: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    let current = app.presentationOptions();

    if want_hidden {
        if !unsafe { app.isActive() } {
            return;
        }
        let main_in_fs = app.windows().iter().any(|w| {
            (unsafe { w.canBecomeMainWindow() })
                && w.styleMask().contains(NSWindowStyleMask::FullScreen)
        });
        if !main_in_fs
            || !current.contains(NSApplicationPresentationOptions::NSApplicationPresentationFullScreen)
        {
            return;
        }
        let target = NSApplicationPresentationOptions::NSApplicationPresentationFullScreen
            | NSApplicationPresentationOptions::NSApplicationPresentationHideDock
            | NSApplicationPresentationOptions::NSApplicationPresentationHideMenuBar;
        if current != target {
            log::info!("macOS full-screen presentation options: {current:?} -> {target:?}");
            app.setPresentationOptions(target);
        }
    } else if !current.contains(NSApplicationPresentationOptions::NSApplicationPresentationFullScreen)
        && current.contains(NSApplicationPresentationOptions::NSApplicationPresentationHideMenuBar)
    {
        app.setPresentationOptions(NSApplicationPresentationOptions::NSApplicationPresentationDefault);
    }
}

/// Exact top offset (in points from the top of our full-screen content view) where the control
/// bar should sit: `0.0` when macOS's sliding title bar is hidden, or flush beneath it if visible.
pub fn fullscreen_bar_top() -> f32 {
    let Some(mtm) = MainThreadMarker::new() else { return 0.0 };
    let app = NSApplication::sharedApplication(mtm);
    let windows = app.windows();

    let mut main_frame = None;
    for w in windows.iter() {
        if unsafe { w.canBecomeMainWindow() } {
            main_frame = Some(w.frame());
            break;
        }
    }
    let Some(mf) = main_frame else { return 0.0 };
    let main_top = mf.origin.y + mf.size.height;

    // In macOS native full screen, AppKit slides down a full-width auxiliary title-bar window
    // (`NSToolbarFullScreenWindow`) right below the menu bar. Its bottom edge (`origin.y`) is the
    // exact Y coordinate where our control bar should begin if it is currently visible.
    let mut best_offset: Option<f64> = None;
    for w in windows.iter() {
        if unsafe { w.canBecomeMainWindow() } || !w.isVisible() {
            continue;
        }
        let f = w.frame();
        if f.size.width >= mf.size.width - 8.0 && f.size.height >= 16.0 && f.size.height <= 120.0 {
            let offset = main_top - f.origin.y;
            if (16.0..=120.0).contains(&offset) {
                best_offset = Some(best_offset.map_or(offset, |cur| cur.max(offset)));
            }
        }
    }

    best_offset.map(|o| o as f32).unwrap_or(0.0)
}
