//! Win32 clipboard helpers: UTF-16 text read/write (CF_UNICODETEXT) and copied files (CF_HDROP).

use std::path::PathBuf;
use std::time::Duration;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

struct ClipboardGuard;
impl ClipboardGuard {
    fn open() -> Option<Self> {
        for _ in 0..8 {
            unsafe {
                if OpenClipboard(HWND::default()).is_ok() {
                    return Some(Self);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

pub fn get_text() -> Option<String> {
    let _guard = ClipboardGuard::open()?;
    unsafe {
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        if handle.is_invalid() {
            return None;
        }
        let hglobal = HGLOBAL(handle.0);
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 && len < 1_000_000 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let s = String::from_utf16_lossy(slice);
        let _ = GlobalUnlock(hglobal);
        if s.is_empty() { None } else { Some(s) }
    }
}

pub fn set_text(text: &str) -> bool {
    let Some(_guard) = ClipboardGuard::open() else {
        return false;
    };
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    let bytes = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        if EmptyClipboard().is_err() {
            return false;
        }
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) else {
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);
        if SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)).is_ok() {
            true
        } else {
            let _ = GlobalFree(hmem);
            false
        }
    }
}

/// Read files copied in Windows Explorer (Ctrl+C -> CF_HDROP).
pub fn get_copied_files() -> Vec<PathBuf> {
    let Some(_guard) = ClipboardGuard::open() else {
        return Vec::new();
    };
    unsafe {
        let Ok(handle) = GetClipboardData(CF_HDROP) else {
            return Vec::new();
        };
        if handle.is_invalid() {
            return Vec::new();
        }
        let hdrop = HDROP(handle.0);
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let needed = DragQueryFileW(hdrop, i, None);
            if needed == 0 {
                continue;
            }
            let mut buf = vec![0u16; needed as usize + 1];
            let got = DragQueryFileW(hdrop, i, Some(&mut buf));
            if got > 0 {
                let s = String::from_utf16_lossy(&buf[..got as usize]);
                out.push(PathBuf::from(s));
            }
        }
        out
    }
}
