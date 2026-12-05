//! This computer's identity and paired devices.
//!
//! Trust is the P-256 key itself (Sources/StreamProtocol/RemoteIdentity.swift), pinned by the
//! SHA-256 of its SubjectPublicKeyInfo. A fresh self-signed certificate is generated each launch.

use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static DATA_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

pub fn set_data_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DATA_DIR_OVERRIDE.set(dir);
}

const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// DER prefix of a P-256 SubjectPublicKeyInfo before the 65-byte uncompressed point.
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

pub fn data_dir() -> PathBuf {
    if let Some(d) = DATA_DIR_OVERRIDE.get() {
        let _ = std::fs::create_dir_all(d);
        return d.clone();
    }
    let base = dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    let d = base.join("sill-host");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn b64u(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

pub fn b64u_decode(t: &str) -> Option<Vec<u8>> {
    if t.is_empty()
        || !t
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return None;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(t).ok()
}

pub fn mac_id(fp: &[u8; 32]) -> String {
    let mut n: u128 = 0;
    for b in &fp[..10] {
        n = (n << 8) | *b as u128;
    }
    (0..16)
        .map(|i| CROCKFORD[((n >> (75 - 5 * i)) & 31) as usize] as char)
        .collect()
}

pub fn short_name(fp: &[u8; 32]) -> String {
    mac_id(fp)[..6].to_string()
}

/// SHA-256 of a certificate's SubjectPublicKeyInfo if its public key is P-256, else None.
pub fn cert_fingerprint(der: &[u8]) -> Option<[u8; 32]> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let spki = cert.tbs_certificate.subject_pki.raw;
    if spki.len() != 91 || spki[..26] != P256_SPKI_PREFIX {
        return None;
    }
    Some(Sha256::digest(spki).into())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    // On Windows, rename fails if target exists in some older APIs; std::fs::rename uses
    // MoveFileExW(MOVEFILE_REPLACE_EXISTING) in Rust std, which is atomic on NTFS.
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: [u8; 32],
    pub mac_id: String,
    pub recognition_key: [u8; 32],
}

impl Identity {
    pub fn load_or_create_in(dir: &Path) -> Result<Self, String> {
        let _ = std::fs::create_dir_all(dir);
        let key_path = dir.join("identity.pem");
        let key = match std::fs::read_to_string(&key_path) {
            Ok(pem) => rcgen::KeyPair::from_pem(&pem).map_err(|e| e.to_string())?,
            Err(_) => {
                let k = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
                    .map_err(|e| e.to_string())?;
                write_atomic(&key_path, k.serialize_pem().as_bytes())
                    .map_err(|e| e.to_string())?;
                k
            }
        };

        let rk_path = dir.join("recognition.key");
        let recognition_key: [u8; 32] = match std::fs::read(&rk_path) {
            Ok(bytes) if bytes.len() == 32 => bytes.try_into().unwrap(),
            _ => {
                let mut rk = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut rk);
                write_atomic(&rk_path, &rk).map_err(|e| e.to_string())?;
                rk
            }
        };

        let mut params =
            rcgen::CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        let mut cn = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut cn);
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, hex(&cn));
        params.not_before = rcgen::date_time_ymd(2026, 1, 1);
        params.not_after = rcgen::date_time_ymd(9999, 12, 31);
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        let cert_der = cert.der().to_vec();
        let fingerprint = cert_fingerprint(&cert_der).ok_or("own certificate is not P-256")?;
        let id_str = mac_id(&fingerprint);

        Ok(Self {
            cert_der,
            key_der: key.serialize_der(),
            fingerprint,
            mac_id: id_str,
            recognition_key,
        })
    }

    pub fn load_or_create() -> Result<Self, String> {
        Self::load_or_create_in(&data_dir())
    }

    /// Bonjour TXT `r` tag: nonce(6) + HMAC-SHA256(recognition_key, "sill-tag-v1" || nonce)[:6], base64url.
    pub fn recognition_tag(&self) -> String {
        let mut nonce = [0u8; 6];
        rand::thread_rng().fill_bytes(&mut nonce);
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&self.recognition_key).unwrap();
        m.update(b"sill-tag-v1");
        m.update(&nonce);
        let digest = m.finalize().into_bytes();
        let mut out = [0u8; 12];
        out[..6].copy_from_slice(&nonce);
        out[6..].copy_from_slice(&digest[..6]);
        b64u(&out)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PairedDevice {
    pub name: String,
    pub model: Option<String>,
    pub paired: f64,
    #[serde(rename = "lastSeen")]
    pub last_seen: Option<f64>,
}

pub struct Devices {
    path: PathBuf,
    inner: Mutex<HashMap<String, PairedDevice>>,
}

impl Devices {
    pub fn load_in(dir: &Path) -> Self {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join("devices.json");
        let map = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { path, inner: Mutex::new(map) }
    }

    pub fn load() -> Self {
        Self::load_in(&data_dir())
    }

    fn save_locked(&self, map: &HashMap<String, PairedDevice>) {
        if let Ok(bytes) = serde_json::to_vec_pretty(map) {
            let _ = write_atomic(&self.path, &bytes);
        }
    }

    pub fn is_paired(&self, fp: &[u8; 32]) -> bool {
        self.inner.lock().unwrap().contains_key(&b64u(fp))
    }

    pub fn add(&self, fp: &[u8; 32], name: String, model: Option<String>) {
        let mut map = self.inner.lock().unwrap();
        map.insert(
            b64u(fp),
            PairedDevice {
                name,
                model,
                paired: crate::wire::now(),
                last_seen: None,
            },
        );
        self.save_locked(&map);
    }

    pub fn seen(&self, fp: &[u8; 32]) {
        let mut map = self.inner.lock().unwrap();
        if let Some(d) = map.get_mut(&b64u(fp)) {
            d.last_seen = Some(crate::wire::now());
            self.save_locked(&map);
        }
    }

    pub fn name(&self, fp: &[u8; 32]) -> Option<String> {
        self.inner.lock().unwrap().get(&b64u(fp)).map(|d| d.name.clone())
    }

    pub fn listing(&self) -> Vec<(String, PairedDevice)> {
        let map = self.inner.lock().unwrap();
        let mut items: Vec<_> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        items.sort_by(|a, b| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase()));
        items
    }

    pub fn remove_by_key(&self, key: &str) -> Option<[u8; 32]> {
        let mut map = self.inner.lock().unwrap();
        if map.remove(key).is_some() {
            self.save_locked(&map);
            b64u_decode(key).and_then(|v| v.try_into().ok())
        } else {
            None
        }
    }
}
