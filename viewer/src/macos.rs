//! Mac only: bring the window back with AppKit directly, and measure the live full-screen
//! title bar position so the viewer's control bar sits flush beneath it with no gap.

use objc2_app_kit::NSApplication;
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

/// Exact top offset (in points from the top of our full-screen content view) where the control
/// bar should sit so it rests flush against the bottom of macOS's sliding title bar.
pub fn fullscreen_bar_top() -> f32 {
    let Some(mtm) = MainThreadMarker::new() else { return 52.0 };
    let app = NSApplication::sharedApplication(mtm);
    let windows = app.windows();

    let mut main_frame = None;
    for w in windows.iter() {
        if unsafe { w.canBecomeMainWindow() } {
            main_frame = Some(w.frame());
            break;
        }
    }
    let Some(mf) = main_frame else { return 52.0 };
    let main_top = mf.origin.y + mf.size.height;

    // In macOS native full screen, AppKit slides down a full-width auxiliary title-bar window
    // (`NSToolbarFullScreenWindow`) right below the menu bar. Its bottom edge (`origin.y`) is the
    // exact Y coordinate where our control bar should begin.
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

    best_offset.map(|o| o as f32).unwrap_or(52.0)
}
