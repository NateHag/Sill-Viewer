//! Pairing (Sources/StreamProtocol/Pairing.swift).
//!
//! An unpaired device asks ("ask"); this host opens a 5-minute pairing window with a 12-digit
//! Damm-checked code and a 16-byte QR secret; the device sends a proof bound to both TLS keys;
//! both sides verify each other's proofs.

use crate::identity::{b64u, b64u_decode, mac_id, Devices, Identity};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha256;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DAMM: [[u8; 10]; 10] = [
    [0, 3, 1, 7, 5, 9, 8, 6, 4, 2],
    [7, 0, 9, 2, 1, 5, 4, 8, 6, 3],
    [4, 2, 0, 6, 8, 7, 1, 3, 5, 9],
    [1, 7, 5, 0, 9, 8, 3, 4, 2, 6],
    [6, 1, 2, 3, 0, 4, 5, 9, 7, 8],
    [3, 6, 7, 4, 2, 0, 9, 5, 8, 1],
    [5, 8, 6, 9, 7, 2, 0, 1, 3, 4],
    [8, 9, 4, 5, 3, 6, 2, 0, 1, 7],
    [9, 4, 3, 8, 6, 1, 7, 2, 0, 5],
    [2, 5, 8, 1, 4, 3, 6, 7, 9, 0],
];

const WINDOW_SECONDS: Duration = Duration::from_secs(300);
const TRIES: i32 = 5;
const QUIET_AFTER_FAILS: Duration = Duration::from_secs(600);
const ASK_WINDOWS_PER_10_MIN: usize = 3;
const PBKDF2_ROUNDS: u32 = 600_000;

fn damm(digits: &[u8]) -> u8 {
    digits.iter().fold(0u8, |acc, &d| DAMM[acc as usize][d as usize])
}

pub fn new_code() -> String {
    let mut digits = Vec::with_capacity(12);
    let mut rng = rand::thread_rng();
    let mut buf = [0u8; 1];
    while digits.len() < 11 {
        rng.fill_bytes(&mut buf);
        if buf[0] < 250 {
            digits.push(buf[0] % 10);
        }
    }
    digits.push(damm(&digits));
    digits.into_iter().map(|d| (b'0' + d) as char).collect()
}

pub fn grouped(code: &str) -> String {
    code.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join(" ")
}

fn code_key(code: &str, fp_mac: &[u8; 32]) -> [u8; 32] {
    let mut key = [0u8; 32];
    let mut salt = b"sill-pair-v1".to_vec();
    salt.extend_from_slice(fp_mac);
    pbkdf2::pbkdf2_hmac::<Sha256>(code.as_bytes(), &salt, PBKDF2_ROUNDS, &mut key);
    key
}

fn hmac_parts(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

fn device_proof(key: &[u8], fp_dev: &[u8; 32], fp_mac: &[u8; 32]) -> [u8; 32] {
    hmac_parts(key, &[b"sill-pair-v1 device\0", fp_dev, fp_mac])
}

fn mac_proof(key: &[u8], fp_mac: &[u8; 32], fp_dev: &[u8; 32]) -> [u8; 32] {
    hmac_parts(key, &[b"sill-pair-v1 mac\0", fp_mac, fp_dev])
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Clone)]
pub struct PairWindow {
    pub id: u64,
    pub code: String,
    pub secret: [u8; 16],
    pub opened: Instant,
    pub tries: i32,
    pub by_ask: bool,
}

impl PairWindow {
    fn new(id: u64, by_ask: bool) -> Self {
        let mut secret = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut secret);
        Self {
            id,
            code: new_code(),
            secret,
            opened: Instant::now(),
            tries: TRIES,
            by_ask,
        }
    }

    pub fn expired(&self) -> bool {
        self.opened.elapsed() > WINDOW_SECONDS
    }
}

#[derive(Clone, Debug)]
pub struct PairUiInfo {
    pub link: String,
    pub grouped_code: String,
    pub host_name: String,
}

#[derive(Clone, Debug)]
pub enum PairEvent {
    Show(PairUiInfo),
    Hide,
    Paired { device_name: String },
}

struct State {
    next_id: u64,
    window: Option<PairWindow>,
    ask_windows: Vec<Instant>,
    quiet_until: Option<Instant>,
}

pub struct Pairing {
    identity: Arc<Identity>,
    devices: Arc<Devices>,
    name: String,
    port: u16,
    addresses_fn: Box<dyn Fn() -> Vec<String> + Send + Sync>,
    on_event: Box<dyn Fn(PairEvent) + Send + Sync>,
    state: Mutex<State>,
}

impl Pairing {
    pub fn new(
        identity: Arc<Identity>,
        devices: Arc<Devices>,
        name: String,
        port: u16,
        addresses_fn: impl Fn() -> Vec<String> + Send + Sync + 'static,
        on_event: impl Fn(PairEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            identity,
            devices,
            name,
            port,
            addresses_fn: Box::new(addresses_fn),
            on_event: Box::new(on_event),
            state: Mutex::new(State {
                next_id: 1,
                window: None,
                ask_windows: Vec::new(),
                quiet_until: None,
            }),
        }
    }

    pub fn open_window(&self, by_ask: bool) -> PairWindow {
        let w = {
            let mut st = self.state.lock().unwrap();
            let need_new = st.window.as_ref().map(|w| w.expired()).unwrap_or(true);
            if need_new {
                let id = st.next_id;
                st.next_id += 1;
                let w = PairWindow::new(id, by_ask);
                log::info!("pairing window open for 5 minutes: code {}", grouped(&w.code));
                st.window = Some(w.clone());
                w
            } else {
                st.window.clone().unwrap()
            }
        };
        let info = PairUiInfo {
            link: self.link(&w),
            grouped_code: grouped(&w.code),
            host_name: self.name.clone(),
        };
        (self.on_event)(PairEvent::Show(info));
        w
    }

    pub fn close_window(&self) {
        self.state.lock().unwrap().window = None;
        (self.on_event)(PairEvent::Hide);
    }

    pub fn link(&self, w: &PairWindow) -> String {
        let mut items: Vec<(&str, String)> = vec![
            ("v", "1".into()),
            ("m", self.identity.mac_id.clone()),
            ("k", b64u(&self.identity.fingerprint)),
            ("s", b64u(&w.secret)),
            ("n", self.name.clone()),
            ("p", self.port.to_string()),
        ];
        for a in (self.addresses_fn)().into_iter().take(5) {
            items.push(("a", a));
        }
        let q: Vec<String> = items
            .into_iter()
            .map(|(k, v)| format!("{k}={}", pct_encode(&v)))
            .collect();
        format!("sill://pair?{}", q.join("&"))
    }

    pub fn handle(&self, req: Option<&Value>, fp_dev: &[u8; 32]) -> Value {
        let Some(req) = req.and_then(|v| v.as_object()) else {
            return json!({"ok": false, "reason": "closed"});
        };
        if req.get("v").and_then(|v| v.as_i64()) != Some(1) {
            return json!({"ok": false, "reason": "closed"});
        }
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let name: String = req
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Device")
            .chars()
            .take(64)
            .collect();
        let model = req.get("model").and_then(|v| v.as_str()).map(String::from);

        if method == "cancel" {
            let mut hide = false;
            {
                let mut st = self.state.lock().unwrap();
                if st.window.as_ref().is_some_and(|w| w.by_ask) {
                    st.window = None;
                    hide = true;
                }
            }
            if hide {
                (self.on_event)(PairEvent::Hide);
            }
            return json!({"ok": false, "reason": "closed"});
        }

        if method == "ask" {
            let now = Instant::now();
            {
                let mut st = self.state.lock().unwrap();
                if st.quiet_until.is_some_and(|q| now < q) {
                    return json!({"ok": false, "reason": "openOnMac"});
                }
                let open_now = st.window.as_ref().is_some_and(|w| !w.expired());
                st.ask_windows
                    .retain(|&t| now.saturating_duration_since(t) < Duration::from_secs(600));
                if !open_now && st.ask_windows.len() >= ASK_WINDOWS_PER_10_MIN {
                    return json!({"ok": false, "reason": "openOnMac"});
                }
                if !open_now {
                    st.ask_windows.push(now);
                }
            }
            log::info!("{name} asks to pair");
            self.open_window(true);
            return json!({"ok": false, "reason": "shown"});
        }

        if method != "code" && method != "qr" {
            return json!({"ok": false, "reason": "closed"});
        }

        let w = {
            let mut st = self.state.lock().unwrap();
            let Some(w) = st.window.clone() else {
                return json!({"ok": false, "reason": "closed"});
            };
            if w.expired() {
                st.window = None;
                return json!({"ok": false, "reason": "expired"});
            }
            w
        };

        let proof = req
            .get("proof")
            .and_then(|v| v.as_str())
            .and_then(b64u_decode)
            .unwrap_or_default();
        let fp_mac = &self.identity.fingerprint;
        let derived_code;
        let key: &[u8] = if method == "code" {
            derived_code = code_key(&w.code, fp_mac);
            &derived_code
        } else {
            &w.secret
        };

        let expected = device_proof(key, fp_dev, fp_mac);
        if !ct_eq(&expected, &proof) {
            let mut hide = false;
            let left = {
                let mut st = self.state.lock().unwrap();
                let Some(cur) = st.window.as_mut() else {
                    return json!({"ok": false, "reason": "closed"});
                };
                if cur.id != w.id {
                    return json!({"ok": false, "reason": "closed"});
                }
                cur.tries -= 1;
                let left = cur.tries.max(0);
                if cur.tries <= 0 {
                    st.window = None;
                    st.quiet_until = Some(Instant::now() + QUIET_AFTER_FAILS);
                    hide = true;
                }
                left
            };
            if hide {
                (self.on_event)(PairEvent::Hide);
            }
            log::warn!("wrong pairing proof from {name} ({left} tries left)");
            return json!({"ok": false, "reason": "code", "triesLeft": left});
        }

        {
            let mut st = self.state.lock().unwrap();
            if st.window.as_ref().is_some_and(|cur| cur.id == w.id) {
                st.window = None;
            }
        }
        (self.on_event)(PairEvent::Hide);
        self.devices.add(fp_dev, name.clone(), model);
        log::info!("paired with {name} ({})", &mac_id(fp_dev)[..6]);
        (self.on_event)(PairEvent::Paired { device_name: name });

        let host_proof = mac_proof(key, fp_mac, fp_dev);
        json!({
            "ok": true,
            "proof": b64u(&host_proof),
            "macID": self.identity.mac_id,
            "name": self.name,
            "recognitionKey": b64u(&self.identity.recognition_key),
        })
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_passes_damm() {
        for _ in 0..50 {
            let c = new_code();
            assert_eq!(c.len(), 12);
            let digits: Vec<u8> = c.bytes().map(|b| b - b'0').collect();
            assert_eq!(damm(&digits), 0);
        }
    }
}
