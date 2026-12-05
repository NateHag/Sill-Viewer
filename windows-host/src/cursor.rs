//! Windows cursor shape watcher -> Sill's CURSOR_SHAPE (kind 14) binary blob:
//!   hotX(f32 BE) hotY(f32 BE) width(f32 BE) height(f32 BE) + RGBA PNG bytes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use windows::Win32::Graphics::Gdi::{
    DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CreateCompatibleDC, DIB_RGB_COLORS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, HCURSOR, ICONINFO,
};

pub struct CursorWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CursorWatcher {
    pub fn start(
        on_shape: Arc<dyn Fn(Vec<u8>) + Send + Sync>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        let thread = std::thread::Builder::new()
            .name("cursor-watcher".into())
            .spawn(move || {
                let mut last_handle: isize = 0;
                while !stop_t.load(Ordering::Relaxed) {
                    if let Some((handle, blob)) = poll_cursor(last_handle) {
                        last_handle = handle;
                        on_shape(blob);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
            .ok();
        Self { stop, thread }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for CursorWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn poll_cursor(last_handle: isize) -> Option<(isize, Vec<u8>)> {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return None;
        }
        if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.0.is_null() {
            return None;
        }
        let h = ci.hCursor.0 as isize;
        if h == last_handle {
            return None;
        }
        let blob = encode_cursor(ci.hCursor)?;
        Some((h, blob))
    }
}

unsafe fn encode_cursor(hcursor: HCURSOR) -> Option<Vec<u8>> {
    let mut ii = ICONINFO::default();
    if GetIconInfo(hcursor, &mut ii).is_err() {
        return None;
    }
    struct IconGuard(ICONINFO);
    impl Drop for IconGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.0.hbmColor.0.is_null() {
                    let _ = DeleteObject(self.0.hbmColor);
                }
                if !self.0.hbmMask.0.is_null() {
                    let _ = DeleteObject(self.0.hbmMask);
                }
            }
        }
    }
    let _guard = IconGuard(ii);

    let screen_dc = GetDC(None);
    let mem_dc = CreateCompatibleDC(screen_dc);
    let rgba_res = if !ii.hbmColor.0.is_null() {
        extract_color_cursor(mem_dc, ii.hbmColor, ii.hbmMask)
    } else if !ii.hbmMask.0.is_null() {
        extract_mono_cursor(mem_dc, ii.hbmMask)
    } else {
        None
    };
    let _ = DeleteDC(mem_dc);
    ReleaseDC(None, screen_dc);

    let (w, h, rgba) = rgba_res?;
    if w == 0 || h == 0 || w > 128 || h > 128 {
        return None;
    }

    let mut png_bytes = Vec::with_capacity(2048);
    {
        let mut enc = png::Encoder::new(&mut png_bytes, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(&rgba).ok()?;
    }

    // Scale points to standard 96 DPI (32x32 cursor -> 32x32 pt, or 16-24pt if HiDPI).
    let scale = if w >= 48 { 2.0f32 } else { 1.0f32 };
    let hot_x = (ii.xHotspot as f32 / scale).clamp(0.0, w as f32);
    let hot_y = (ii.yHotspot as f32 / scale).clamp(0.0, h as f32);
    let pt_w = w as f32 / scale;
    let pt_h = h as f32 / scale;

    let mut blob = Vec::with_capacity(16 + png_bytes.len());
    for v in [hot_x, hot_y, pt_w, pt_h] {
        blob.extend_from_slice(&v.to_bits().to_be_bytes());
    }
    blob.extend_from_slice(&png_bytes);
    Some(blob)
}

unsafe fn read_dib_bgra(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    hbm: windows::Win32::Graphics::Gdi::HBITMAP,
) -> Option<(u32, u32, Vec<u8>)> {
    let mut bmp = BITMAP::default();
    if GetObjectW(hbm, std::mem::size_of::<BITMAP>() as i32, Some(&mut bmp as *mut _ as *mut _)) == 0 {
        return None;
    }
    let w = bmp.bmWidth.max(0) as u32;
    let h = bmp.bmHeight.abs() as u32;
    if w == 0 || h == 0 || w > 256 || h > 512 {
        return None;
    }
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32), // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    let rows = GetDIBits(hdc, hbm, 0, h, Some(buf.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
    if rows == 0 {
        return None;
    }
    Some((w, h, buf))
}

unsafe fn extract_color_cursor(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    hbm_color: windows::Win32::Graphics::Gdi::HBITMAP,
    hbm_mask: windows::Win32::Graphics::Gdi::HBITMAP,
) -> Option<(u32, u32, Vec<u8>)> {
    let (w, h, color) = read_dib_bgra(hdc, hbm_color)?;
    let has_alpha = color.chunks_exact(4).any(|px| px[3] != 0);
    let mask = if !has_alpha && !hbm_mask.0.is_null() {
        read_dib_bgra(hdc, hbm_mask).map(|(_, _, m)| m)
    } else {
        None
    };

    let mut rgba = vec![0u8; color.len()];
    for i in (0..color.len()).step_by(4) {
        let b = color[i];
        let g = color[i + 1];
        let r = color[i + 2];
        let a = if has_alpha {
            color[i + 3]
        } else if let Some(ref m) = mask {
            if i < m.len() && m[i] == 0 { 255 } else { 0 }
        } else {
            255
        };
        rgba[i] = r;
        rgba[i + 1] = g;
        rgba[i + 2] = b;
        rgba[i + 3] = a;
    }
    Some((w, h, rgba))
}

unsafe fn extract_mono_cursor(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    hbm_mask: windows::Win32::Graphics::Gdi::HBITMAP,
) -> Option<(u32, u32, Vec<u8>)> {
    let (w, full_h, mask) = read_dib_bgra(hdc, hbm_mask)?;
    let h = full_h / 2;
    if h == 0 {
        return None;
    }
    let half_bytes = (w * h * 4) as usize;
    let mut rgba = vec![0u8; half_bytes];
    for i in (0..half_bytes).step_by(4) {
        let and_v = mask[i] != 0;
        let xor_v = mask[half_bytes + i] != 0;
        match (and_v, xor_v) {
            (false, false) => {
                // Solid black
                rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
            (false, true) => {
                // Solid white
                rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
            (true, true) => {
                // Invert (e.g. classic I-beam): draw high-contrast dark stroke so it's readable on light & dark UIs
                rgba[i..i + 4].copy_from_slice(&[24, 24, 24, 255]);
            }
            (true, false) => {
                // Transparent
                rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    Some((w, h, rgba))
}
