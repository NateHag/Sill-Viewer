//! Windows input injection via Win32 SendInput:
//! - Multi-monitor DPI-aware absolute pointer coordinates
//! - Left/right/middle mouse buttons
//! - Smooth vertical & horizontal wheel scrolling
//! - USB HID usage -> Windows PS/2 Set 1 scancodes (with Cmd -> Ctrl or Win option)
//! - Unicode text injection

use crate::display::MonitorInfo;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::thread::ThreadId;
use std::time::{Duration, Instant};
use windows::Win32::System::Power::{SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommandKey {
    Ctrl,
    Win,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Scancode {
    pub code: u16,
    pub extended: bool,
}

const SC_LCTRL: Scancode = Scancode { code: 0x1D, extended: false };
const SC_LSHIFT: Scancode = Scancode { code: 0x2A, extended: false };
const SC_LALT: Scancode = Scancode { code: 0x38, extended: false };
const SC_LWIN: Scancode = Scancode { code: 0x5B, extended: true };
const SC_RCTRL: Scancode = Scancode { code: 0x1D, extended: true };
const SC_RSHIFT: Scancode = Scancode { code: 0x36, extended: false };
const SC_RALT: Scancode = Scancode { code: 0x38, extended: true };
const SC_RWIN: Scancode = Scancode { code: 0x5C, extended: true };

const SC_ENTER: Scancode = Scancode { code: 0x1C, extended: false };
const SC_BACKSPACE: Scancode = Scancode { code: 0x0E, extended: false };
const SC_TAB: Scancode = Scancode { code: 0x0F, extended: false };

const MODIFIERS: [Scancode; 8] = [
    SC_LCTRL, SC_LSHIFT, SC_LALT, SC_LWIN, SC_RCTRL, SC_RSHIFT, SC_RALT, SC_RWIN,
];

fn is_modifier(sc: Scancode) -> bool {
    MODIFIERS.contains(&sc)
}

/// Convert a USB HID keyboard usage (0x04..0xE7) to a Windows PS/2 Set 1 scancode.
pub fn hid_to_scancode(hid: u32, cmd: CommandKey) -> Option<Scancode> {
    let sc = |code: u16| Some(Scancode { code, extended: false });
    let ext = |code: u16| Some(Scancode { code, extended: true });

    match hid {
        // Letters A-Z (0x04..=0x1D)
        0x04 => sc(0x1E), // A
        0x05 => sc(0x30), // B
        0x06 => sc(0x2E), // C
        0x07 => sc(0x20), // D
        0x08 => sc(0x12), // E
        0x09 => sc(0x21), // F
        0x0A => sc(0x22), // G
        0x0B => sc(0x23), // H
        0x0C => sc(0x17), // I
        0x0D => sc(0x24), // J
        0x0E => sc(0x25), // K
        0x0F => sc(0x26), // L
        0x10 => sc(0x32), // M
        0x11 => sc(0x31), // N
        0x12 => sc(0x18), // O
        0x13 => sc(0x19), // P
        0x14 => sc(0x10), // Q
        0x15 => sc(0x13), // R
        0x16 => sc(0x1F), // S
        0x17 => sc(0x14), // T
        0x18 => sc(0x16), // U
        0x19 => sc(0x2F), // V
        0x1A => sc(0x11), // W
        0x1B => sc(0x2D), // X
        0x1C => sc(0x15), // Y
        0x1D => sc(0x2C), // Z

        // Number row 1..9, 0 (0x1E..=0x27)
        0x1E..=0x27 => sc((0x02 + (hid - 0x1E)) as u16),

        // Controls & punctuation
        0x28 => sc(0x1C), // Enter
        0x29 => sc(0x01), // Escape
        0x2A => sc(0x0E), // Backspace
        0x2B => sc(0x0F), // Tab
        0x2C => sc(0x39), // Space
        0x2D => sc(0x0C), // -
        0x2E => sc(0x0D), // =
        0x2F => sc(0x1A), // [
        0x30 => sc(0x1B), // ]
        0x31 | 0x32 => sc(0x2B), // \
        0x33 => sc(0x27), // ;
        0x34 => sc(0x28), // '
        0x35 => sc(0x29), // `
        0x36 => sc(0x33), // ,
        0x37 => sc(0x34), // .
        0x38 => sc(0x35), // /
        0x39 => sc(0x3A), // Caps Lock

        // Function keys F1..F10
        0x3A..=0x43 => sc((0x3B + (hid - 0x3A)) as u16),
        0x44 => sc(0x57), // F11
        0x45 => sc(0x58), // F12
        0x68..=0x73 => sc((0x64 + (hid - 0x68)) as u16), // F13..F24

        // Navigation & system
        0x46 => ext(0x37), // PrintScreen
        0x47 => sc(0x46),  // ScrollLock
        0x48 => sc(0x45),  // Pause
        0x49 => ext(0x52), // Insert
        0x4A => ext(0x47), // Home
        0x4B => ext(0x49), // PageUp
        0x4C => ext(0x53), // Delete
        0x4D => ext(0x4F), // End
        0x4E => ext(0x51), // PageDown
        0x4F => ext(0x4D), // ArrowRight
        0x50 => ext(0x4B), // ArrowLeft
        0x51 => ext(0x50), // ArrowDown
        0x52 => ext(0x48), // ArrowUp

        // Numpad
        0x53 => ext(0x45), // NumLock
        0x54 => ext(0x35), // KP /
        0x55 => sc(0x37),  // KP *
        0x56 => sc(0x4A),  // KP -
        0x57 => sc(0x4E),  // KP +
        0x58 => ext(0x1C), // KP Enter
        0x59 => sc(0x4F),  // KP 1
        0x5A => sc(0x50),  // KP 2
        0x5B => sc(0x51),  // KP 3
        0x5C => sc(0x4B),  // KP 4
        0x5D => sc(0x4C),  // KP 5
        0x5E => sc(0x4D),  // KP 6
        0x5F => sc(0x47),  // KP 7
        0x60 => sc(0x48),  // KP 8
        0x61 => sc(0x49),  // KP 9
        0x62 => sc(0x52),  // KP 0
        0x63 => sc(0x53),  // KP .
        0x64 => sc(0x56),  // Non-US \
        0x65 => ext(0x5D), // Application / Menu

        // Modifiers
        0xE0 => Some(SC_LCTRL),
        0xE1 => Some(SC_LSHIFT),
        0xE2 => Some(SC_LALT),
        0xE3 => Some(if cmd == CommandKey::Ctrl { SC_LCTRL } else { SC_LWIN }),
        0xE4 => Some(SC_RCTRL),
        0xE5 => Some(SC_RSHIFT),
        0xE6 => Some(SC_RALT),
        0xE7 => Some(if cmd == CommandKey::Ctrl { SC_RCTRL } else { SC_RWIN }),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum MouseBtn {
    Left,
    Right,
    Middle,
}

#[derive(Default)]
struct SessionInput {
    keys: HashSet<Scancode>,
    buttons: HashSet<MouseBtn>,
    scroll_x: f64,
    scroll_y: f64,
}

/// Wake the display and reset Windows' unattended Wake-on-LAN sleep timer.
pub fn wake_display() {
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    }
}

pub struct InputController {
    command_key: CommandKey,
    sessions: HashMap<u64, SessionInput>,
    /// Per-thread timestamp of the last `attach_input_desktop()` call (`SetThreadDesktop` is per-thread).
    last_desktop_sync: HashMap<ThreadId, Instant>,
    last_wake_ping: Option<Instant>,
}

impl InputController {
    pub fn new(command_key: CommandKey) -> Self {
        Self {
            command_key,
            sessions: HashMap::new(),
            last_desktop_sync: HashMap::new(),
            last_wake_ping: None,
        }
    }

    /// Keep the calling (windowless) input thread attached to whichever desktop is currently active
    /// (`Default`, `Winlogon` lock screen, or UAC prompt).
    fn sync_desktop(&mut self, force: bool) {
        let tid = std::thread::current().id();
        let due = force
            || self
                .last_desktop_sync
                .get(&tid)
                .map(|t| t.elapsed() >= Duration::from_millis(150))
                .unwrap_or(true);
        if due {
            let _ = crate::service::attach_input_desktop();
            self.last_desktop_sync.insert(tid, Instant::now());
            if self.last_desktop_sync.len() > 32 {
                self.last_desktop_sync
                    .retain(|_, t| t.elapsed() < Duration::from_secs(60));
            }
        }
    }

    fn keep_awake(&mut self) {
        let due = self
            .last_wake_ping
            .map(|t| t.elapsed() >= Duration::from_secs(5))
            .unwrap_or(true);
        if due {
            wake_display();
            self.last_wake_ping = Some(Instant::now());
        }
    }

    pub fn add_session(&mut self, sid: u64) {
        self.sessions.insert(sid, SessionInput::default());
    }

    pub fn remove_session(&mut self, sid: u64) {
        if let Some(st) = self.sessions.remove(&sid) {
            for k in st.keys {
                send_scancode(k, false);
            }
            for b in st.buttons {
                send_mouse_button(b, false);
            }
        }
    }

    pub fn release_everything(&mut self) {
        for st in self.sessions.values_mut() {
            for k in st.keys.drain() {
                send_scancode(k, false);
            }
            for b in st.buttons.drain() {
                send_mouse_button(b, false);
            }
            st.scroll_x = 0.0;
            st.scroll_y = 0.0;
        }
        for m in MODIFIERS {
            send_scancode(m, false);
        }
        for b in [MouseBtn::Left, MouseBtn::Right, MouseBtn::Middle] {
            send_mouse_button(b, false);
        }
        log::info!("released all held keys and mouse buttons");
    }

    pub fn handle(&mut self, sid: u64, ev: &Value, monitor: Option<&MonitorInfo>) {
        self.sync_desktop(false);
        self.keep_awake();
        let Some(st) = self.sessions.get_mut(&sid) else { return };

        if let Some(p) = ev.get("pointer").and_then(|v| v.as_object()) {
            let action = p.get("_0").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(mon) = monitor {
                let x = p.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0);
                let y = p.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0);
                move_pointer(mon, x, y);
            }
            let btn = match action {
                "leftDown" => Some((MouseBtn::Left, true)),
                "leftUp" => Some((MouseBtn::Left, false)),
                "rightDown" => Some((MouseBtn::Right, true)),
                "rightUp" => Some((MouseBtn::Right, false)),
                "middleDown" => Some((MouseBtn::Middle, true)),
                "middleUp" => Some((MouseBtn::Middle, false)),
                _ => None,
            };
            if let Some((b, down)) = btn {
                send_mouse_button(b, down);
                if down {
                    st.buttons.insert(b);
                } else {
                    st.buttons.remove(&b);
                }
            }
        } else if let Some(sc) = ev.get("scroll").and_then(|v| v.as_object()) {
            if let Some(mon) = monitor {
                let dx = sc.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let dy = sc.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0);
                // Sill sends normalized screen fractions; convert to WHEEL_DELTA (120 per notch).
                // Positive dy in Sill = scroll up (matches Windows WHEEL_DELTA > 0).
                let scale = 4.0 / mon.scale.max(1.0) as f64;
                st.scroll_y += dy * mon.height as f64 * scale;
                st.scroll_x += -dx * mon.width as f64 * scale;

                let wy = st.scroll_y.trunc() as i32;
                if wy != 0 {
                    st.scroll_y -= wy as f64;
                    send_wheel(wy, false);
                }
                let wx = st.scroll_x.trunc() as i32;
                if wx != 0 {
                    st.scroll_x -= wx as f64;
                    send_wheel(wx, true);
                }
            }
        } else if let Some(k) = ev.get("key").and_then(|v| v.as_object()) {
            let hid = k.get("hidUsage").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let down = k.get("down").and_then(|v| v.as_bool()).unwrap_or(false);
            if let Some(sc) = hid_to_scancode(hid, self.command_key) {
                if down || st.keys.contains(&sc) {
                    send_scancode(sc, down);
                    if down {
                        st.keys.insert(sc);
                    } else {
                        st.keys.remove(&sc);
                    }
                }
            }
        } else if let Some(t) = ev.get("text").and_then(|v| v.as_object()) {
            let text = t.get("_0").and_then(|v| v.as_str()).unwrap_or("");
            // Release held modifiers before injecting literal text.
            let held_mods: Vec<Scancode> = st.keys.iter().copied().filter(|&k| is_modifier(k)).collect();
            for m in held_mods {
                send_scancode(m, false);
                st.keys.remove(&m);
            }
            for ch in text.chars().take(1000) {
                match ch {
                    '\n' | '\r' => {
                        send_scancode(SC_ENTER, true);
                        send_scancode(SC_ENTER, false);
                    }
                    '\t' => {
                        send_scancode(SC_TAB, true);
                        send_scancode(SC_TAB, false);
                    }
                    '\x08' => {
                        send_scancode(SC_BACKSPACE, true);
                        send_scancode(SC_BACKSPACE, false);
                    }
                    _ => send_text_char(ch),
                }
            }
        }
    }
}

fn send_inputs_with_retry(inputs: &[INPUT]) {
    if inputs.is_empty() {
        return;
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent == 0 {
        // Desktop may have just transitioned (Default <-> Winlogon): re-attach and retry once.
        let _ = crate::service::attach_input_desktop();
        unsafe {
            SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

fn move_pointer(mon: &MonitorInfo, x: f64, y: f64) {
    unsafe {
        let vleft = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vtop = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vwidth = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2);
        let vheight = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2);

        let px = mon.left as f64 + x * mon.width.saturating_sub(1) as f64;
        let py = mon.top as f64 + y * mon.height.saturating_sub(1) as f64;

        let dx = ((px - vleft as f64) * 65535.0 / (vwidth - 1) as f64).round() as i32;
        let dy = ((py - vtop as f64) * 65535.0 / (vheight - 1) as f64).round() as i32;

        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        send_inputs_with_retry(&[inp]);
    }
}

fn send_mouse_button(btn: MouseBtn, down: bool) {
    let flags: MOUSE_EVENT_FLAGS = match (btn, down) {
        (MouseBtn::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseBtn::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseBtn::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseBtn::Right, false) => MOUSEEVENTF_RIGHTUP,
        (MouseBtn::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseBtn::Middle, false) => MOUSEEVENTF_MIDDLEUP,
    };
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_with_retry(&[inp]);
}

fn send_wheel(delta: i32, horizontal: bool) {
    let inp = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as u32,
                dwFlags: if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_with_retry(&[inp]);
}

fn send_scancode(sc: Scancode, down: bool) {
    let mut flags: KEYBD_EVENT_FLAGS = KEYEVENTF_SCANCODE;
    if sc.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    let inp = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: sc.code,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send_inputs_with_retry(&[inp]);
}

/// Inject a single character from Sill's `"text"` event.
/// Uses real scancodes (via `VkKeyScanW` + `MapVirtualKeyW`) for characters on the current keyboard
/// layout so Windows Lock Screen PIN/password fields and games accept mobile onscreen keyboard input,
/// falling back to `KEYEVENTF_UNICODE` for arbitrary Unicode symbols/emoji.
fn send_text_char(ch: char) {
    if (ch as u32) <= 0xFFFF {
        let vk_res = unsafe { VkKeyScanW(ch as u16) };
        if vk_res != -1 {
            let vk = (vk_res & 0xFF) as u32;
            let shift_state = ((vk_res >> 8) & 0xFF) as u8;
            let vsc = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) };
            let code = (vsc & 0xFF) as u16;
            if code != 0 {
                let extended = matches!(vsc & 0xFF00, 0xE000 | 0xE100);
                let sc = Scancode { code, extended };
                let need_shift = (shift_state & 1) != 0;
                let need_ctrl = (shift_state & 2) != 0;
                let need_alt = (shift_state & 4) != 0;
                if need_shift {
                    send_scancode(SC_LSHIFT, true);
                }
                if need_ctrl {
                    send_scancode(SC_LCTRL, true);
                }
                if need_alt {
                    send_scancode(SC_LALT, true);
                }
                send_scancode(sc, true);
                send_scancode(sc, false);
                if need_alt {
                    send_scancode(SC_LALT, false);
                }
                if need_ctrl {
                    send_scancode(SC_LCTRL, false);
                }
                if need_shift {
                    send_scancode(SC_LSHIFT, false);
                }
                return;
            }
        }
    }
    send_unicode_char(ch);
}

fn send_unicode_char(ch: char) {
    let mut buf = [0u16; 2];
    let units = ch.encode_utf16(&mut buf);
    let mut inputs = Vec::with_capacity(units.len() * 2);
    for &u in units.iter() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: u,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    send_inputs_with_retry(&inputs);
}
