//! Windows display enumeration via DXGI + Win32 Monitor/DisplayConfig APIs.

use std::collections::HashMap;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LUID, RECT};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplayDevicesW, EnumDisplaySettingsW, CDS_FULLSCREEN, CDS_TYPE,
    DEVMODEW, DISPLAY_DEVICEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;

#[derive(Clone, Debug, PartialEq)]
pub struct MonitorInfo {
    /// Stable deterministic ID for Sill's WINDOW_LIST.
    pub id: u32,
    /// Win32 device name, e.g. `\\.\DISPLAY1`.
    pub device_name: String,
    /// Friendly display name, e.g. `Display 1` or monitor description.
    pub friendly_name: String,
    /// Adapter LUID so capture & Media Foundation MFT pick the exact same GPU.
    pub adapter_luid: (i32, u32),
    pub adapter_index: u32,
    pub output_index: u32,
    /// Desktop coordinates in physical pixels.
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// Effective DPI scale (e.g. 1.0, 1.5, 2.0).
    pub scale: f32,
    pub refresh_hz: u32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn logical_width(&self) -> u32 {
        ((self.width as f32) / self.scale.max(0.5)).round() as u32
    }

    pub fn logical_height(&self) -> u32 {
        ((self.height as f32) / self.scale.max(0.5)).round() as u32
    }

    pub fn title(&self) -> String {
        let short = self
            .device_name
            .strip_prefix(r"\\.\")
            .unwrap_or(&self.device_name);
        if self.friendly_name.is_empty() || self.friendly_name == short {
            short.to_string()
        } else {
            format!("{} ({})", self.friendly_name, short)
        }
    }
}

pub fn window_id(device_name: &str) -> u32 {
    (crc32fast::hash(device_name.as_bytes()) & 0x7FFF_FFFF) | 0x100
}

fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn friendly_monitor_name(device_name: &[u16]) -> String {
    unsafe {
        let mut dd = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if EnumDisplayDevicesW(PCWSTR(device_name.as_ptr()), 0, &mut dd, 0).as_bool() {
            let s = wide_to_string(&dd.DeviceString);
            if !s.is_empty() && s != "Generic PnP Monitor" && s != "Generic Non-PnP Monitor" {
                return s;
            }
        }
        // Fallback: try interface name or adapter string
        let mut dd2 = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        if EnumDisplayDevicesW(
            PCWSTR(device_name.as_ptr()),
            0,
            &mut dd2,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
        .as_bool()
        {
            let s = wide_to_string(&dd2.DeviceString);
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}

fn refresh_rate_hz(device_name: &[u16]) -> u32 {
    unsafe {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(PCWSTR(device_name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            if dm.dmDisplayFrequency >= 24 {
                return dm.dmDisplayFrequency;
            }
        }
    }
    60
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    let mut seen: HashMap<String, bool> = HashMap::new();

    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            log::error!("CreateDXGIFactory1 failed");
            return out;
        };

        let mut adapter_index = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            let desc = match adapter.GetDesc1() {
                Ok(d) => d,
                Err(_) => {
                    adapter_index += 1;
                    continue;
                }
            };
            let luid: LUID = desc.AdapterLuid;
            let mut output_index = 0u32;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                if let Ok(od) = output.GetDesc() {
                    if od.AttachedToDesktop.as_bool() {
                        let dev_name = wide_to_string(&od.DeviceName);
                        if !seen.contains_key(&dev_name) {
                            seen.insert(dev_name.clone(), true);
                            let r: RECT = od.DesktopCoordinates;
                            let w = (r.right - r.left).max(0) as u32;
                            let h = (r.bottom - r.top).max(0) as u32;
                            if w >= 64 && h >= 64 {
                                let mut dpi_x = 96u32;
                                let mut dpi_y = 96u32;
                                let _ = GetDpiForMonitor(
                                    od.Monitor,
                                    MDT_EFFECTIVE_DPI,
                                    &mut dpi_x,
                                    &mut dpi_y,
                                );
                                let scale = (dpi_x as f32 / 96.0).clamp(1.0, 4.0);
                                let friendly = friendly_monitor_name(&od.DeviceName);
                                let refresh_hz = refresh_rate_hz(&od.DeviceName);
                                let primary = r.left == 0 && r.top == 0;
                                out.push(MonitorInfo {
                                    id: window_id(&dev_name),
                                    device_name: dev_name,
                                    friendly_name: friendly,
                                    adapter_luid: (luid.HighPart, luid.LowPart),
                                    adapter_index,
                                    output_index,
                                    left: r.left,
                                    top: r.top,
                                    width: w,
                                    height: h,
                                    scale,
                                    refresh_hz,
                                    primary,
                                });
                            }
                        }
                    }
                }
                output_index += 1;
            }
            adapter_index += 1;
        }
    }

    // Primary first, then left-to-right.
    out.sort_by(|a, b| {
        b.primary
            .cmp(&a.primary)
            .then_with(|| a.left.cmp(&b.left))
            .then_with(|| a.top.cmp(&b.top))
    });
    out
}

/// Find the DXGI adapter + output matching a MonitorInfo's `device_name`.
pub fn find_dxgi_output(device_name: &str) -> Result<(IDXGIAdapter1, IDXGIOutput, LUID), String> {
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>()
            .map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
        let mut ai = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let luid = adapter.GetDesc1().map(|d| d.AdapterLuid).unwrap_or_default();
            let mut oi = 0u32;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                if let Ok(od) = output.GetDesc() {
                    if od.AttachedToDesktop.as_bool() && wide_to_string(&od.DeviceName) == device_name {
                        return Ok((adapter, output, luid));
                    }
                }
                oi += 1;
            }
            ai += 1;
        }
    }
    Err(format!("monitor {device_name} not found"))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read the current `DEVMODEW` of `device_name` (e.g. `\\.\DISPLAY2`) so it can be restored later.
pub fn current_mode(device_name: &str) -> Option<DEVMODEW> {
    let w_dev = to_wide(device_name);
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    unsafe {
        if EnumDisplaySettingsW(PCWSTR(w_dev.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm).as_bool() {
            Some(dm)
        } else {
            None
        }
    }
}

/// Apply a display mode to `device_name`. `temporary = true` uses `CDS_FULLSCREEN` so Windows
/// automatically reverts the mode if the host exits unexpectedly without modifying the registry.
pub fn apply_mode(device_name: &str, mode: &DEVMODEW, temporary: bool) -> Result<(), String> {
    let w_dev = to_wide(device_name);
    let mut dm = *mode;
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
    let flags = if temporary { CDS_FULLSCREEN } else { CDS_TYPE(0) };
    let res = unsafe {
        ChangeDisplaySettingsExW(PCWSTR(w_dev.as_ptr()), Some(&dm), None, flags, None)
    };
    if res == DISP_CHANGE_SUCCESSFUL {
        Ok(())
    } else {
        Err(format!("ChangeDisplaySettingsExW({device_name}) failed: {:?}", res))
    }
}

/// Switch `device_name` to the supported 32-bit mode that best matches `(target_w, target_h)`
/// (with an optional secondary preference `(alt_w, alt_h)`, e.g. logical Retina points).
/// Returns `Ok(Some((w, h, hz)))` if changed, or `Ok(None)` if already at the best mode.
pub fn fit_mode(
    device_name: &str,
    target_w: u32,
    target_h: u32,
    alt: Option<(u32, u32)>,
) -> Result<Option<(u32, u32, u32)>, String> {
    let w_dev = to_wide(device_name);
    let cur = current_mode(device_name);
    let target_aspect = target_w as f64 / target_h.max(1) as f64;
    let target_area = (target_w as f64 * target_h as f64).max(1.0);

    let mut best: Option<(f64, u32, DEVMODEW)> = None;
    let mut idx = 0u32;
    loop {
        let mut dm = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok = unsafe {
            EnumDisplaySettingsW(
                PCWSTR(w_dev.as_ptr()),
                windows::Win32::Graphics::Gdi::ENUM_DISPLAY_SETTINGS_MODE(idx),
                &mut dm,
            )
            .as_bool()
        };
        if !ok {
            break;
        }
        idx += 1;
        if dm.dmBitsPerPel != 32 || dm.dmPelsWidth < 640 || dm.dmPelsHeight < 480 {
            continue;
        }
        let w = dm.dmPelsWidth;
        let h = dm.dmPelsHeight;
        let hz = dm.dmDisplayFrequency;

        let score = if w == target_w && h == target_h {
            0.0
        } else if alt == Some((w, h)) {
            0.05
        } else {
            let aspect = w as f64 / h as f64;
            let aspect_diff = (aspect - target_aspect).abs();
            let area = (w as f64 * h as f64).max(1.0);
            let area_diff = (area / target_area).ln().abs();
            // Strongly prefer matching aspect ratio (e.g. 16:10 MacBook -> 2560x1600 over 21:9 3840x1600)
            // and crisp high resolution over tiny modes.
            0.1 + aspect_diff * 5.0 + area_diff * 0.65
        };

        let better = match &best {
            None => true,
            Some((bs, bhz, _)) => {
                score + 1e-6 < *bs || ((score - *bs).abs() <= 1e-6 && hz > *bhz)
            }
        };
        if better {
            best = Some((score, hz, dm));
        }
    }

    let Some((_, _, chosen)) = best else {
        return Ok(None);
    };
    if let Some(c) = cur {
        if c.dmPelsWidth == chosen.dmPelsWidth && c.dmPelsHeight == chosen.dmPelsHeight {
            return Ok(None);
        }
    }
    apply_mode(device_name, &chosen, true)?;
    Ok(Some((chosen.dmPelsWidth, chosen.dmPelsHeight, chosen.dmDisplayFrequency)))
}
