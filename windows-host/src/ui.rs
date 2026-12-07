//! Native Win32 system tray icon, context menu, clipboard/display listeners,
//! "Start at Login" registry helper, and GDI QR pairing window.

use crate::files;
use crate::host::Host;
use crate::identity;
use crate::pairing::{PairEvent, PairUiInfo};
use crate::service;
use qrcode::{Color, QrCode};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateBitmap, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, InvalidateRect, SelectObject, SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateDIBSection, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_WORDBREAK, FF_DONTCARE,
    FW_BOLD, FW_NORMAL, HBRUSH, HGDIOBJ, OUT_DEFAULT_PRECIS, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::DataExchange::{AddClipboardFormatListener, RemoveClipboardFormatListener};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, ShowWindow, TrackPopupMenu, TranslateMessage,
    CW_USEDEFAULT, HICON, ICONINFO, IDC_ARROW, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, MSG, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_COMMAND, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_LBUTTONUP, WM_PAINT, WM_RBUTTONUP, WNDCLASSW, WS_CAPTION,
    WS_EX_TOPMOST, WS_OVERLAPPED, WS_SYSMENU,
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW_QR: u32 = WM_APP + 2;
const WM_HIDE_QR: u32 = WM_APP + 3;
const WM_UPDATE_TRAY: u32 = WM_APP + 4;
const WM_BALLOON: u32 = WM_APP + 5;
const WM_QUIT_UI: u32 = WM_APP + 6;

const CMD_PAIR: usize = 1001;
const CMD_PAUSE: usize = 1002;
const CMD_RELEASE: usize = 1003;
const CMD_AUTOSTART: usize = 1004;
const CMD_QUIT: usize = 1005;
const CMD_INSTALL_SERVICE: usize = 1006;
const CMD_UNINSTALL_SERVICE: usize = 1007;
const CMD_FORGET_BASE: usize = 2000;

struct UiState {
    host: Mutex<Option<Arc<Host>>>,
    tray_hwnd: AtomicIsize,
    qr_hwnd: AtomicIsize,
    qr_info: Mutex<Option<PairUiInfo>>,
    balloon: Mutex<Option<(String, String)>>,
    forget_keys: Mutex<Vec<String>>,
    icon_handle: AtomicIsize,
    service_worker: AtomicBool,
    wm_taskbar_created: AtomicU32,
}

static UI: OnceLock<UiState> = OnceLock::new();

fn ui_state() -> &'static UiState {
    UI.get_or_init(|| UiState {
        host: Mutex::new(None),
        tray_hwnd: AtomicIsize::new(0),
        qr_hwnd: AtomicIsize::new(0),
        qr_info: Mutex::new(None),
        balloon: Mutex::new(None),
        forget_keys: Mutex::new(Vec::new()),
        icon_handle: AtomicIsize::new(0),
        service_worker: AtomicBool::new(false),
        wm_taskbar_created: AtomicU32::new(0),
    })
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide(dst: &mut [u16], s: &str) {
    dst.fill(0);
    let max_len = dst.len().saturating_sub(1);
    for (d, c) in dst.iter_mut().take(max_len).zip(s.encode_utf16()) {
        *d = c;
    }
}

pub fn handle_pair_event(ev: PairEvent) {
    let st = ui_state();
    let hwnd = HWND(st.tray_hwnd.load(Ordering::SeqCst) as *mut _);
    match ev {
        PairEvent::Show(info) => {
            *st.qr_info.lock().unwrap() = Some(info.clone());
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_SHOW_QR, WPARAM(0), LPARAM(0));
                }
            }
        }
        PairEvent::Hide => {
            *st.qr_info.lock().unwrap() = None;
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_HIDE_QR, WPARAM(0), LPARAM(0));
                }
            }
        }
        PairEvent::Paired { device_name } => {
            *st.balloon.lock().unwrap() = Some((
                "Device paired".into(),
                format!("{device_name} can now connect to this PC."),
            ));
            if !hwnd.0.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_BALLOON, WPARAM(0), LPARAM(0));
                    let _ = PostMessageW(hwnd, WM_UPDATE_TRAY, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

pub fn request_tray_refresh() {
    let hwnd = HWND(ui_state().tray_hwnd.load(Ordering::SeqCst) as *mut _);
    if !hwnd.0.is_null() {
        unsafe {
            let _ = PostMessageW(hwnd, WM_UPDATE_TRAY, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn request_quit() {
    let hwnd = HWND(ui_state().tray_hwnd.load(Ordering::SeqCst) as *mut _);
    if !hwnd.0.is_null() {
        unsafe {
            let _ = PostMessageW(hwnd, WM_QUIT_UI, WPARAM(0), LPARAM(0));
        }
    }
}

/// Run the Win32 message loop for the tray icon, clipboard listener, and QR pairing window.
pub fn run_ui_loop(host: Arc<Host>, service_worker: bool) -> Result<(), String> {
    let st = ui_state();
    st.service_worker.store(service_worker, Ordering::SeqCst);
    *st.host.lock().unwrap() = Some(host.clone());
    host.set_status_callback(Arc::new(request_tray_refresh));

    unsafe {
        let tb_msg = to_wide("TaskbarCreated");
        st.wm_taskbar_created
            .store(RegisterWindowMessageW(PCWSTR(tb_msg.as_ptr())), Ordering::SeqCst);

        let hinst: HINSTANCE = GetModuleHandleW(None)
            .map_err(|e| format!("GetModuleHandleW: {e}"))?
            .into();

        let tray_cls = to_wide("SillHostTrayWnd");
        let wc_tray = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(tray_cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_tray);

        let qr_cls = to_wide("SillHostQrWnd");
        let wc_qr = WNDCLASSW {
            lpfnWndProc: Some(qr_wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(qr_cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc_qr);

        let title = to_wide("Sill Host");
        let tray_hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(tray_cls.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            None,
            None,
            hinst,
            None,
        )
        .map_err(|e| format!("CreateWindowExW(tray): {e}"))?;
        st.tray_hwnd.store(tray_hwnd.0 as isize, Ordering::SeqCst);

        let _ = AddClipboardFormatListener(tray_hwnd);

        let icon = create_sill_icon();
        st.icon_handle.store(icon.0 as isize, Ordering::SeqCst);
        add_tray_icon(tray_hwnd, icon, &tooltip_text(&host));

        // If a pairing event was queued before window creation, show it now.
        if st.qr_info.lock().unwrap().is_some() {
            let _ = PostMessageW(tray_hwnd, WM_SHOW_QR, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = RemoveClipboardFormatListener(tray_hwnd);
        remove_tray_icon(tray_hwnd);
        if !icon.0.is_null() {
            let _ = DestroyIcon(icon);
        }
    }

    host.quit();
    Ok(())
}

fn tooltip_text(host: &Host) -> String {
    let s = host.status();
    if s.paused {
        format!("Sill Host — {} (Paused)", s.host_name)
    } else if s.connected_names.is_empty() {
        format!("Sill Host — {} (Ready)", s.host_name)
    } else {
        format!("Sill Host — Connected: {}", s.connected_names.join(", "))
    }
}

unsafe fn add_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    copy_wide(&mut nid.szTip, tip);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn update_tray_tip(hwnd: HWND, tip: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_TIP,
        ..Default::default()
    };
    copy_wide(&mut nid.szTip, tip);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn show_balloon(hwnd: HWND, title: &str, body: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_INFO,
        ..Default::default()
    };
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, body);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// Programmatically create a crisp 32x32 Sill tray icon (blue rounded tile with white display glyph).
unsafe fn create_sill_icon() -> HICON {
    const W: i32 = 32;
    const H: i32 = 32;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: W,
            biHeight: -H, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let Ok(color_bmp) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
        return HICON::default();
    };
    if !bits.is_null() {
        let px = std::slice::from_raw_parts_mut(bits as *mut u8, (W * H * 4) as usize);
        for y in 0..H {
            for x in 0..W {
                let i = ((y * W + x) * 4) as usize;
                // Rounded rectangle mask (radius 6)
                let rx = (x as f32 - 15.5).abs();
                let ry = (y as f32 - 15.5).abs();
                let dx = (rx - 9.5).max(0.0);
                let dy = (ry - 9.5).max(0.0);
                let dist = (dx * dx + dy * dy).sqrt();
                if dist > 6.0 {
                    px[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
                    continue;
                }
                // Screen glyph: outer white bezel (x: 6..26, y: 7..21), inner blue, stand (x: 13..19, y: 22..25), base (x: 10..22, y: 24..26)
                let on_bezel = (6..26).contains(&x) && (7..21).contains(&y)
                    && !((9..23).contains(&x) && (10..18).contains(&y));
                let on_stand = ((14..18).contains(&x) && (21..24).contains(&y))
                    || ((10..22).contains(&x) && (24..26).contains(&y));
                if on_bezel || on_stand {
                    px[i..i + 4].copy_from_slice(&[255, 255, 255, 255]); // white BGRA
                } else {
                    // Rich blue gradient (#2563EB -> #1D4ED8)
                    let t = y as f32 / H as f32;
                    let r = (37.0 * (1.0 - t) + 29.0 * t) as u8;
                    let g = (99.0 * (1.0 - t) + 78.0 * t) as u8;
                    let b = (235.0 * (1.0 - t) + 216.0 * t) as u8;
                    px[i..i + 4].copy_from_slice(&[b, g, r, 255]);
                }
            }
        }
    }
    let mask_bmp = CreateBitmap(W, H, 1, 1, None);
    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let hicon = CreateIconIndirect(&ii).unwrap_or_default();
    let _ = DeleteObject(color_bmp);
    let _ = DeleteObject(mask_bmp);
    hicon
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Some(host) = ui_state().host.lock().unwrap().clone() else { return };
    let status = host.status();
    let Ok(menu) = CreatePopupMenu() else { return };

    let is_svc_worker = ui_state().service_worker.load(Ordering::Relaxed);
    let svc_installed = is_svc_worker || service::is_service_installed();
    let header = if status.paused {
        format!("Sill Host — {} (Paused)", status.host_name)
    } else if status.connected_names.is_empty() {
        format!(
            "Sill Host — {} (Port {}){}",
            status.host_name,
            status.port,
            if is_svc_worker { " • Service" } else { "" }
        )
    } else {
        format!("Connected: {}", status.connected_names.join(", "))
    };
    let w_header = to_wide(&header);
    let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(w_header.as_ptr()));
    if !status.encoder.is_empty() {
        let w_enc = to_wide(&format!("Encoder: {}", status.encoder));
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(w_enc.as_ptr()));
    }
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let w_pair = to_wide("Pair New Device…");
    let _ = AppendMenuW(menu, MF_STRING, CMD_PAIR, PCWSTR(w_pair.as_ptr()));

    let w_pause = to_wide(if status.paused { "Resume Sharing" } else { "Pause Sharing" });
    let _ = AppendMenuW(menu, MF_STRING, CMD_PAUSE, PCWSTR(w_pause.as_ptr()));

    // Paired devices submenu
    if let Ok(sub) = CreatePopupMenu() {
        let mut keys = Vec::new();
        if status.paired_devices.is_empty() {
            let w_none = to_wide("(No paired devices)");
            let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, PCWSTR(w_none.as_ptr()));
        } else {
            for (idx, (key, name)) in status.paired_devices.iter().enumerate() {
                keys.push(key.clone());
                let w_item = to_wide(&format!("Forget {name}"));
                let _ = AppendMenuW(sub, MF_STRING, CMD_FORGET_BASE + idx, PCWSTR(w_item.as_ptr()));
            }
        }
        *ui_state().forget_keys.lock().unwrap() = keys;
        let w_sub = to_wide("Paired Devices");
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(w_sub.as_ptr()));
    }

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let w_rel = to_wide("Release Stuck Keys");
    let _ = AppendMenuW(menu, MF_STRING, CMD_RELEASE, PCWSTR(w_rel.as_ptr()));

    if svc_installed {
        let w_un = to_wide("Uninstall System Service…");
        let _ = AppendMenuW(menu, MF_STRING, CMD_UNINSTALL_SERVICE, PCWSTR(w_un.as_ptr()));
    } else {
        let w_inst = to_wide("Enable Lock Screen Unlock (Install Service)…");
        let _ = AppendMenuW(menu, MF_STRING, CMD_INSTALL_SERVICE, PCWSTR(w_inst.as_ptr()));

        let auto_flags = MF_STRING | if is_autostart_enabled() { MF_CHECKED } else { MF_UNCHECKED };
        let w_auto = to_wide("Start at Login");
        let _ = AppendMenuW(menu, auto_flags, CMD_AUTOSTART, PCWSTR(w_auto.as_ptr()));
    }

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let w_quit = to_wide(if is_svc_worker { "Stop Sill Host Service" } else { "Quit Sill Host" });
    let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(w_quit.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
    let _ = DestroyMenu(menu);
}

unsafe fn show_or_update_qr_window() {
    let st = ui_state();
    let existing = HWND(st.qr_hwnd.load(Ordering::SeqCst) as *mut _);
    if !existing.0.is_null() {
        let _ = ShowWindow(existing, SW_SHOW);
        let _ = SetForegroundWindow(existing);
        let _ = InvalidateRect(existing, None, true);
        return;
    }

    let Ok(hinst) = GetModuleHandleW(None) else { return };
    let cls = to_wide("SillHostQrWnd");
    let title = to_wide("Pair with Sill");
    let w = 380;
    let h = 480;
    let sx = GetSystemMetrics(SM_CXSCREEN);
    let sy = GetSystemMetrics(SM_CYSCREEN);
    let x = (sx - w) / 2;
    let y = (sy - h) / 2;

    if let Ok(hwnd) = CreateWindowExW(
        WS_EX_TOPMOST,
        PCWSTR(cls.as_ptr()),
        PCWSTR(title.as_ptr()),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        x,
        y,
        w,
        h,
        None,
        None,
        HINSTANCE::from(hinst),
        None,
    ) {
        st.qr_hwnd.store(hwnd.0 as isize, Ordering::SeqCst);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(hwnd, None, true);
    }
}

unsafe fn hide_qr_window() {
    let st = ui_state();
    let hwnd = HWND(st.qr_hwnd.swap(0, Ordering::SeqCst) as *mut _);
    if !hwnd.0.is_null() {
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn tray_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let tb_msg = ui_state().wm_taskbar_created.load(Ordering::Relaxed);
    if tb_msg != 0 && msg == tb_msg {
        if let Some(host) = ui_state().host.lock().unwrap().clone() {
            let icon = HICON(ui_state().icon_handle.load(Ordering::Relaxed) as *mut _);
            add_tray_icon(hwnd, icon, &tooltip_text(&host));
        }
        return LRESULT(0);
    }
    match msg {
        WM_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            if let Some(host) = ui_state().host.lock().unwrap().clone() {
                match cmd {
                    CMD_PAIR => host.open_pairing(),
                    CMD_PAUSE => host.toggle_pause(),
                    CMD_RELEASE => host.release_everything(),
                    CMD_AUTOSTART => toggle_autostart(),
                    CMD_INSTALL_SERVICE => {
                        let args = format!(
                            "--install-service --data-dir \"{}\" --downloads-dir \"{}\"",
                            identity::data_dir().display(),
                            files::downloads_dir().display()
                        );
                        match service::elevate_self(&args) {
                            Ok(()) => {
                                disable_autostart();
                                hide_qr_window();
                                PostQuitMessage(0);
                            }
                            Err(e) => {
                                log::warn!("service install cancelled or failed: {e}");
                            }
                        }
                    }
                    CMD_UNINSTALL_SERVICE => {
                        if ui_state().service_worker.load(Ordering::Relaxed) {
                            std::thread::spawn(|| {
                                if let Err(e) = service::uninstall_service() {
                                    log::error!("uninstall service: {e}");
                                }
                            });
                        } else if let Err(e) = service::elevate_self("--uninstall-service") {
                            log::warn!("service uninstall cancelled or failed: {e}");
                        }
                    }
                    CMD_QUIT => {
                        hide_qr_window();
                        if ui_state().service_worker.load(Ordering::Relaxed) {
                            std::thread::spawn(|| {
                                let _ = service::stop_service();
                            });
                        } else {
                            PostQuitMessage(0);
                        }
                    }
                    c if c >= CMD_FORGET_BASE => {
                        let idx = c - CMD_FORGET_BASE;
                        let key = ui_state().forget_keys.lock().unwrap().get(idx).cloned();
                        if let Some(k) = key {
                            host.forget_device(&k);
                        }
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_SHOW_QR => {
            show_or_update_qr_window();
            LRESULT(0)
        }
        WM_HIDE_QR => {
            hide_qr_window();
            LRESULT(0)
        }
        WM_UPDATE_TRAY => {
            if let Some(host) = ui_state().host.lock().unwrap().clone() {
                update_tray_tip(hwnd, &tooltip_text(&host));
            }
            LRESULT(0)
        }
        WM_BALLOON => {
            if let Some((title, body)) = ui_state().balloon.lock().unwrap().take() {
                show_balloon(hwnd, &title, &body);
            }
            LRESULT(0)
        }
        WM_CLIPBOARDUPDATE => {
            if let Some(host) = ui_state().host.lock().unwrap().clone() {
                host.on_local_clipboard_changed();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            if let Some(host) = ui_state().host.lock().unwrap().clone() {
                host.monitors_changed();
            }
            LRESULT(0)
        }
        WM_QUIT_UI => {
            hide_qr_window();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn qr_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let white: HBRUSH = CreateSolidBrush(COLORREF(0x00FFFFFF));
            let black: HBRUSH = CreateSolidBrush(COLORREF(0x00181818));
            let mut rc = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
            FillRect(hdc, &rc, white);
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(0x00181818));

            let info = ui_state().qr_info.lock().unwrap().clone();
            if let Some(info) = info {
                let w = rc.right - rc.left;
                let font_face = to_wide("Segoe UI");
                let mono_face = to_wide("Consolas");

                let title_font = CreateFontW(
                    22, 0, 0, 0, FW_BOLD.0 as i32, 0, 0, 0,
                    DEFAULT_CHARSET.0 as u32, OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32, CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, PCWSTR(font_face.as_ptr()),
                );
                let old_font = SelectObject(hdc, HGDIOBJ(title_font.0));
                let mut title_txt: Vec<u16> = format!("Pair with {}", info.host_name).encode_utf16().collect();
                let mut tr = RECT { left: 16, top: 18, right: w - 16, bottom: 52 };
                DrawTextW(hdc, &mut title_txt, &mut tr, DT_CENTER | DT_SINGLELINE);

                // Draw QR code centered
                if let Ok(qr) = QrCode::new(info.link.as_bytes()) {
                    let modules = qr.width() as i32;
                    let qr_area = 240;
                    let cell = (qr_area / (modules + 4)).max(3);
                    let total = cell * modules;
                    let ox = (w - total) / 2;
                    let oy = 62;
                    for y in 0..modules {
                        for x in 0..modules {
                            if qr[(x as usize, y as usize)] == Color::Dark {
                                let mr = RECT {
                                    left: ox + x * cell,
                                    top: oy + y * cell,
                                    right: ox + (x + 1) * cell,
                                    bottom: oy + (y + 1) * cell,
                                };
                                FillRect(hdc, &mr, black);
                            }
                        }
                    }
                }

                // 12-digit code
                let code_font = CreateFontW(
                    32, 0, 0, 0, FW_BOLD.0 as i32, 0, 0, 0,
                    DEFAULT_CHARSET.0 as u32, OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32, CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, PCWSTR(mono_face.as_ptr()),
                );
                SelectObject(hdc, HGDIOBJ(code_font.0));
                let mut code_txt: Vec<u16> = info.grouped_code.encode_utf16().collect();
                let mut cr = RECT { left: 16, top: 326, right: w - 16, bottom: 372 };
                DrawTextW(hdc, &mut code_txt, &mut cr, DT_CENTER | DT_SINGLELINE);

                // Hint text
                let hint_font = CreateFontW(
                    16, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0,
                    DEFAULT_CHARSET.0 as u32, OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32, CLEARTYPE_QUALITY.0 as u32,
                    (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32, PCWSTR(font_face.as_ptr()),
                );
                SelectObject(hdc, HGDIOBJ(hint_font.0));
                let _ = SetTextColor(hdc, COLORREF(0x00555555));
                let mut hint_txt: Vec<u16> = "Scan with Sill on iPhone/iPad,\nor enter this code in Sill Viewer."
                    .encode_utf16()
                    .collect();
                let mut hr = RECT { left: 24, top: 380, right: w - 24, bottom: 430 };
                DrawTextW(hdc, &mut hint_txt, &mut hr, DT_CENTER | DT_WORDBREAK);

                SelectObject(hdc, old_font);
                let _ = DeleteObject(title_font);
                let _ = DeleteObject(code_font);
                let _ = DeleteObject(hint_font);
            }

            let _ = DeleteObject(white);
            let _ = DeleteObject(black);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            ui_state().qr_hwnd.store(0, Ordering::SeqCst);
            let _ = DestroyWindow(hwnd);
            if let Some(host) = ui_state().host.lock().unwrap().clone() {
                host.pairing.close_window();
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "SillHost";

fn is_autostart_enabled() -> bool {
    unsafe {
        let sub = to_wide(RUN_KEY);
        let val = to_wide(RUN_VALUE);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), 0, KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let exists = RegQueryValueExW(hkey, PCWSTR(val.as_ptr()), None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        exists
    }
}

fn disable_autostart() {
    unsafe {
        let sub = to_wide(RUN_KEY);
        let val = to_wide(RUN_VALUE);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), 0, KEY_WRITE, &mut hkey).is_ok() {
            let _ = RegDeleteValueW(hkey, PCWSTR(val.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn toggle_autostart() {
    unsafe {
        let sub = to_wide(RUN_KEY);
        let val = to_wide(RUN_VALUE);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), 0, KEY_READ | KEY_WRITE, &mut hkey).is_err() {
            return;
        }
        if is_autostart_enabled() {
            let _ = RegDeleteValueW(hkey, PCWSTR(val.as_ptr()));
            log::info!("disabled Start at Login");
        } else if let Ok(exe) = std::env::current_exe() {
            let cmd = format!("\"{}\"", exe.display());
            let wide = to_wide(&cmd);
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let _ = RegSetValueExW(hkey, PCWSTR(val.as_ptr()), 0, REG_SZ, Some(bytes));
            log::info!("enabled Start at Login: {cmd}");
        }
        let _ = RegCloseKey(hkey);
    }
}

#[allow(dead_code)]
fn _unused(_: PWSTR) {}
