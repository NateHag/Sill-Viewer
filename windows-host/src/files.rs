//! Bidirectional file transfer between viewers and this Windows host.
//!
//! Incoming files are saved to the user's Downloads folder (`.part` until complete).
//! Outgoing `FILE_REQUEST` sends files copied on the Windows clipboard (`CF_HDROP`).

use crate::wire;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

static DOWNLOADS_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

pub fn set_downloads_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DOWNLOADS_DIR_OVERRIDE.set(dir);
}

pub fn downloads_dir() -> PathBuf {
    if let Some(d) = DOWNLOADS_DIR_OVERRIDE.get() {
        let _ = std::fs::create_dir_all(d);
        return d.clone();
    }
    let d = dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = std::fs::create_dir_all(&d);
    d
}

fn safe_relative(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in name.replace('\\', "/").split('/') {
        if part.is_empty() || part == "." || part == ".." || part.starts_with('~') || part.contains(':') {
            continue;
        }
        out.push(part.replace('\0', ""));
    }
    if out.components().all(|c| matches!(c, Component::Normal(_))) && out.components().next().is_some() {
        Some(out)
    } else {
        None
    }
}

fn part(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".part");
    s.into()
}

fn unique(p: PathBuf) -> PathBuf {
    if !p.exists() && !part(&p).exists() {
        return p;
    }
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
    (1..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|c| !c.exists() && !part(c).exists())
        .unwrap()
}

pub fn status_msg(text: impl Into<String>) -> Vec<u8> {
    wire::jmsg(wire::FILE_STATUS, &json!({"text": text.into()}))
}

#[derive(Default)]
pub struct Incoming {
    open: HashMap<u32, (File, PathBuf, u64, u64)>,
    folders: HashMap<i64, PathBuf>,
    saved: Vec<PathBuf>,
}

impl Incoming {
    pub fn on_message(&mut self, kind: u8, payload: &[u8]) -> (Option<String>, Option<u32>) {
        match kind {
            wire::FILE_DATA if payload.len() >= 4 => {
                let id = u32::from_be_bytes(payload[..4].try_into().unwrap());
                if let Some(t) = self.open.get_mut(&id) {
                    if let Err(e) = t.0.write_all(&payload[4..]) {
                        let name = t.1.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        self.drop_one(id);
                        return (Some(format!("Could not save {name}: {e}")), Some(id));
                    }
                    t.3 += (payload.len() - 4) as u64;
                }
                (None, None)
            }
            wire::FILE_START => {
                let Ok(v) = serde_json::from_slice::<Value>(payload) else { return (None, None) };
                let (Some(id), Some(size), Some(name)) = (
                    v["id"].as_u64().map(|x| x as u32),
                    v["size"].as_u64(),
                    v["name"].as_str(),
                ) else {
                    return (None, None);
                };
                let Some(rel) = safe_relative(name) else { return (None, None) };
                let top = downloads_dir();
                let mut parts = rel.components();
                let Some(first) = parts.next() else { return (None, None) };
                let first = PathBuf::from(first.as_os_str());
                let rest: PathBuf = parts.collect();
                let dest = if rest.as_os_str().is_empty() {
                    unique(top.join(&first))
                } else {
                    let root = v["root"].as_i64().unwrap_or(0);
                    let folder = self.folders.entry(root).or_insert_with(|| unique(top.join(&first))).clone();
                    folder.join(rest)
                };
                if let Some(d) = dest.parent() {
                    let _ = std::fs::create_dir_all(d);
                }
                match File::create(part(&dest)) {
                    Ok(f) => {
                        self.open.insert(id, (f, dest, size, 0));
                        (None, None)
                    }
                    Err(e) => (Some(format!("Could not save {}: {e}", rel.display())), Some(id)),
                }
            }
            wire::FILE_END => {
                let Ok(v) = serde_json::from_slice::<Value>(payload) else { return (None, None) };
                let Some(id) = v["id"].as_u64().map(|x| x as u32) else { return (None, None) };
                let Some((f, dest, size, got)) = self.open.remove(&id) else { return (None, None) };
                drop(f);
                let base_name = dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if got != size {
                    let _ = std::fs::remove_file(part(&dest));
                    return (Some(format!("{base_name} did not arrive whole")), None);
                }
                if let Err(e) = std::fs::rename(part(&dest), &dest) {
                    let _ = std::fs::remove_file(part(&dest));
                    if v["last"] == true {
                        self.saved.clear();
                        self.folders.clear();
                    }
                    return (Some(format!("Could not save {base_name}: {e}")), None);
                }
                log::info!("received {} ({} bytes)", dest.display(), size);
                self.saved.push(dest);
                if v["last"] == true {
                    let n = self.saved.len();
                    let where_dir = if n == 1 {
                        self.saved[0].parent().map(|p| p.display().to_string()).unwrap_or_else(|| downloads_dir().display().to_string())
                    } else {
                        downloads_dir().display().to_string()
                    };
                    self.saved.clear();
                    self.folders.clear();
                    return (
                        Some(format!("Saved {n} file{} to {where_dir}", if n == 1 { "" } else { "s" })),
                        None,
                    );
                }
                (None, None)
            }
            wire::FILE_CANCEL => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    if let Some(id) = v["id"].as_u64() {
                        self.drop_one(id as u32);
                    }
                }
                (None, None)
            }
            _ => (None, None),
        }
    }

    fn drop_one(&mut self, id: u32) {
        if let Some((f, dest, _, _)) = self.open.remove(&id) {
            drop(f);
            let _ = std::fs::remove_file(part(&dest));
        }
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        for id in self.open.keys().copied().collect::<Vec<_>>() {
            self.drop_one(id);
        }
    }
}

pub fn walk(paths: &[PathBuf]) -> Vec<(PathBuf, String, usize)> {
    fn add(dir: &Path, base: &Path, root: usize, out: &mut Vec<(PathBuf, String, usize)>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
            if meta.is_dir() {
                add(&p, base, root, out);
            } else if meta.is_file() {
                let rel = p
                    .strip_prefix(base)
                    .unwrap_or(&p)
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((p.clone(), rel, root));
            }
        }
    }
    let mut out = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if p.is_dir() {
            add(p, p.parent().unwrap_or(Path::new("")), i, &mut out);
        } else if p.is_file() {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((p.clone(), name, i));
        }
    }
    out
}

pub fn send_paths(
    paths: &[PathBuf],
    next_id: &impl Fn() -> u32,
    send_ctrl: &impl Fn(Vec<u8>),
    send_bulk: &impl Fn(Vec<u8>) -> bool,
) -> usize {
    let items = walk(paths);
    if items.is_empty() {
        send_ctrl(status_msg("Nothing to send: copy files in Explorer first (Ctrl+C), then try again"));
        return 0;
    }
    let total: u64 = items
        .iter()
        .filter_map(|(p, _, _)| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    send_ctrl(status_msg(format!(
        "Sending {} file{} ({:.1} MB)…",
        items.len(),
        if items.len() == 1 { "" } else { "s" },
        total as f64 / 1e6
    )));

    let mut buf = vec![0u8; wire::FILE_CHUNK];
    let mut sent = 0;
    for (i, (path, name, root)) in items.iter().enumerate() {
        let tid = next_id();
        let mut f = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                send_ctrl(wire::jmsg(wire::FILE_CANCEL, &json!({"id": tid})));
                send_ctrl(status_msg(format!("Could not read {name}: {e}")));
                continue;
            }
        };
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        send_ctrl(wire::jmsg(
            wire::FILE_START,
            &json!({"id": tid, "name": name, "size": size, "root": root}),
        ));
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut payload = Vec::with_capacity(4 + n);
                    payload.extend_from_slice(&tid.to_be_bytes());
                    payload.extend_from_slice(&buf[..n]);
                    if !send_bulk(wire::pack(wire::FILE_DATA, &payload, false, None)) {
                        return sent;
                    }
                }
                Err(e) => {
                    send_ctrl(wire::jmsg(wire::FILE_CANCEL, &json!({"id": tid})));
                    send_ctrl(status_msg(format!("Could not read {name}: {e}")));
                    return sent;
                }
            }
        }
        send_ctrl(wire::jmsg(
            wire::FILE_END,
            &json!({"id": tid, "last": i + 1 == items.len()}),
        ));
        sent += 1;
    }
    sent
}
