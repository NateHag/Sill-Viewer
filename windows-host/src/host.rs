//! Host coordinator: sessions, active display/source, video pipeline, input, clipboard, files, settings.

use crate::audio::AudioCapture;
use crate::clipboard;
use crate::cursor::CursorWatcher;
use crate::display::{apply_mode, current_mode, enumerate_monitors, fit_mode, MonitorInfo};
use crate::files;
use crate::identity::{Devices, Identity};
use crate::input::{CommandKey, InputController};
use crate::mdns::{local_addresses, primary_mac, Advertiser};
use crate::net::{Door, DoorHandler, Session};
use crate::pairing::{PairEvent, Pairing};
use crate::settings::Settings;
use crate::video::{PipelineHandle, StreamSpec};
use crate::wire;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct HostStatus {
    pub host_name: String,
    pub port: u16,
    pub paused: bool,
    pub connected_names: Vec<String>,
    pub paired_devices: Vec<(String, String)>, // (key, name)
    pub encoder: String,
}

pub struct HostConfig {
    pub name: String,
    pub port: u16,
    pub open: bool,
    pub command_key: CommandKey,
    pub test_source: bool,
}

struct Inner {
    settings: Settings,
    monitors: Vec<MonitorInfo>,
    sessions: Vec<Arc<Session>>,
    active: Value,
    running: Option<StreamSpec>,
    pipeline_gen: u64,
    pipeline: Option<PipelineHandle>,
    retired_pipelines: Vec<PipelineHandle>,
    cursor_watcher: Option<CursorWatcher>,
    retired_cursors: Vec<CursorWatcher>,
    last_cursor_shape: Option<Vec<u8>>,
    audio_capture: Option<AudioCapture>,
    idle_since: Option<Instant>,
    fail_count: u32,
    retry_after: Option<Instant>,
    last_frames: (u64, Instant),
    rate_mark: (u64, Instant),
    clip_last: Option<String>,
    advertiser: Option<Advertiser>,
    fit_saved: Option<(String, windows::Win32::Graphics::Gdi::DEVMODEW)>,
    fit_target: Option<(String, u32, u32)>,
}

fn retry_backoff(fail_count: u32) -> Duration {
    if fail_count == 0 {
        Duration::from_millis(250)
    } else {
        let exp = fail_count.saturating_sub(1).min(6) as i32;
        Duration::from_secs_f64((0.5 * 2.0f64.powi(exp)).min(30.0))
    }
}

pub struct Host {
    pub name: String,
    pub port: u16,
    pub open: bool,
    pub test_source: bool,
    launch_id: String,
    wol_mac: Option<String>,
    pub identity: Arc<Identity>,
    pub devices: Arc<Devices>,
    pub pairing: Arc<Pairing>,
    inner: Mutex<Inner>,
    input: Mutex<InputController>,
    file_id: AtomicU32,
    active_file_sends: Arc<AtomicU32>,
    apply_needed: AtomicBool,
    quit_flag: AtomicBool,
    watchdog_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    on_status_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Host {
    pub fn start(
        cfg: HostConfig,
        on_pair_event: impl Fn(PairEvent) + Send + Sync + 'static,
    ) -> Result<Arc<Self>, String> {
        let identity = Arc::new(Identity::load_or_create()?);
        let devices = Arc::new(Devices::load());
        let settings = Settings::load();
        let monitors = enumerate_monitors();
        log::info!("monitors ({}): {:?}", monitors.len(), monitors);

        let door = Door::bind(&identity, cfg.port, devices.clone(), !cfg.open)?;
        let actual_port = door.port;

        let pairing = Arc::new(Pairing::new(
            identity.clone(),
            devices.clone(),
            cfg.name.clone(),
            actual_port,
            local_addresses,
            on_pair_event,
        ));

        let mut txt = HashMap::new();
        txt.insert("p".into(), if cfg.open { "0".into() } else { "1".into() });
        txt.insert("r".into(), identity.recognition_tag());
        let advertiser = Advertiser::start(&cfg.name, actual_port, txt);

        let wol_mac = primary_mac();
        if let Some(ref m) = wol_mac {
            log::info!("Wake-on-LAN MAC: {m}");
        }
        let now = Instant::now();
        let host = Arc::new(Self {
            name: cfg.name.clone(),
            port: actual_port,
            open: cfg.open,
            test_source: cfg.test_source,
            launch_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
            wol_mac,
            identity,
            devices,
            pairing,
            inner: Mutex::new(Inner {
                settings,
                monitors,
                sessions: Vec::new(),
                active: json!({"none": {}}),
                running: None,
                pipeline_gen: 0,
                pipeline: None,
                retired_pipelines: Vec::new(),
                cursor_watcher: None,
                retired_cursors: Vec::new(),
                last_cursor_shape: None,
                audio_capture: None,
                idle_since: None,
                fail_count: 0,
                retry_after: None,
                last_frames: (0, now),
                rate_mark: (0, now),
                clip_last: None,
                advertiser: Some(advertiser),
                fit_saved: None,
                fit_target: None,
            }),
            input: Mutex::new(InputController::new(cfg.command_key)),
            file_id: AtomicU32::new(1),
            active_file_sends: Arc::new(AtomicU32::new(0)),
            apply_needed: AtomicBool::new(false),
            quit_flag: AtomicBool::new(false),
            watchdog_thread: Mutex::new(None),
            on_status_change: Mutex::new(None),
        });

        door.serve(host.clone());

        // Coordinator / watchdog loop
        {
            let h = host.clone();
            let handle = std::thread::Builder::new()
                .name("host-watchdog".into())
                .spawn(move || h.watchdog_loop())
                .ok();
            *host.watchdog_thread.lock().unwrap() = handle;
        }

        log::info!(
            "ready: \"{}\" (ID {}), port {}, {}",
            host.name,
            &host.identity.mac_id[..6],
            host.port,
            if host.open { "OPEN (no pairing required)" } else { "pairing required" }
        );
        Ok(host)
    }

    pub fn set_status_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.on_status_change.lock().unwrap() = Some(cb);
    }

    fn notify_status(&self) {
        if let Some(cb) = self.on_status_change.lock().unwrap().as_ref().cloned() {
            cb();
        }
    }

    pub fn status(&self) -> HostStatus {
        let inner = self.inner.lock().unwrap();
        let connected_names = inner.sessions.iter().map(|s| s.name.clone()).collect();
        let encoder = inner
            .pipeline
            .as_ref()
            .map(|p| p.encoder_name.lock().unwrap().clone())
            .unwrap_or_default();
        let paired_devices = self
            .devices
            .listing()
            .into_iter()
            .map(|(k, d)| (k, d.name))
            .collect();
        HostStatus {
            host_name: self.name.clone(),
            port: self.port,
            paused: inner.settings.paused,
            connected_names,
            paired_devices,
            encoder,
        }
    }

    pub fn open_pairing(&self) {
        self.pairing.open_window(false);
    }

    pub fn toggle_pause(&self) {
        let paused = {
            let mut inner = self.inner.lock().unwrap();
            inner.settings.paused = !inner.settings.paused;
            inner.settings.save();
            inner.settings.paused
        };
        if paused {
            self.release_everything();
            let sessions = self.inner.lock().unwrap().sessions.clone();
            let msg = self.paused_goodbye();
            for s in &sessions {
                s.close(Some(msg.clone()));
            }
            log::info!("sharing paused ({} device(s) disconnected)", sessions.len());
        } else {
            log::info!("sharing resumed");
        }
        self.apply_needed.store(true, Ordering::SeqCst);
        self.notify_status();
    }

    pub fn release_everything(&self) {
        self.input.lock().unwrap().release_everything();
    }

    pub fn forget_device(&self, key: &str) {
        if let Some(fp) = self.devices.remove_by_key(key) {
            let sessions: Vec<Arc<Session>> = self
                .inner
                .lock()
                .unwrap()
                .sessions
                .iter()
                .filter(|s| s.fp == fp)
                .cloned()
                .collect();
            for s in sessions {
                s.close(Some(json!({"reason": "removed"})));
            }
            self.notify_status();
        }
    }

    pub fn monitors_changed(&self) {
        let mons = enumerate_monitors();
        log::info!("monitors changed ({}): {:?}", mons.len(), mons);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.monitors = mons;
            inner.fail_count = 0;
            inner.retry_after = None;
        }
        self.broadcast_window_list();
        self.apply_needed.store(true, Ordering::SeqCst);
    }

    pub fn on_local_clipboard_changed(&self) {
        let Some(text) = clipboard::get_text() else { return };
        if text.is_empty() || text.len() > wire::MAX_CLIPBOARD_TEXT {
            return;
        }
        let sessions = {
            let mut inner = self.inner.lock().unwrap();
            if inner.clip_last.as_deref() == Some(text.as_str()) {
                return;
            }
            inner.clip_last = Some(text.clone());
            inner.sessions.clone()
        };
        for s in sessions {
            send_clipboard(&s, &text);
        }
    }

    pub fn quit(&self) {
        log::info!("quitting Sill Host");
        self.quit_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.watchdog_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        self.release_everything();
        let sessions = self.inner.lock().unwrap().sessions.clone();
        for s in sessions {
            s.close(Some(json!({"reason": "quit"})));
        }
        std::thread::sleep(Duration::from_millis(120));
        self.stop_stream();
        self.release_fit_mode();
        if let Some(mut adv) = self.inner.lock().unwrap().advertiser.take() {
            adv.stop();
        }
    }

    fn release_fit_mode(&self) {
        let saved = {
            let mut inner = self.inner.lock().unwrap();
            inner.fit_target = None;
            inner.fit_saved.take()
        };
        if let Some((dev, orig)) = saved {
            match apply_mode(&dev, &orig, false) {
                Ok(()) => {
                    log::info!(
                        "fit screen off: restored {dev} to {}x{} @ {} Hz",
                        orig.dmPelsWidth,
                        orig.dmPelsHeight,
                        orig.dmDisplayFrequency
                    );
                    let mons = enumerate_monitors();
                    self.inner.lock().unwrap().monitors = mons;
                    self.broadcast_window_list();
                }
                Err(e) => log::warn!("could not restore display mode for {dev}: {e}"),
            }
        }
    }

    fn apply_fit_mode_if_needed(&self) {
        let req = {
            let inner = self.inner.lock().unwrap();
            let active_desktop = inner.active.get("desktop").is_some();
            if self.test_source
                || inner.settings.paused
                || !inner.settings.virtual_display
                || !active_desktop
                || inner.sessions.is_empty()
            {
                None
            } else {
                let mon = inner
                    .monitors
                    .iter()
                    .find(|m| m.primary)
                    .or_else(|| inner.monitors.first())
                    .map(|m| m.device_name.clone());
                let vp = inner
                    .sessions
                    .iter()
                    .rev()
                    .find_map(|s| s.viewport.lock().unwrap().clone());
                match (mon, vp) {
                    (Some(dev), Some(vp)) => {
                        let pw = vp["pixelWidth"].as_f64();
                        let ph = vp["pixelHeight"].as_f64();
                        let lw = vp["width"].as_f64();
                        let lh = vp["height"].as_f64();
                        let ppp = vp["pixelsPerPoint"].as_f64().unwrap_or(1.0).clamp(1.0, 4.0);
                        let (tw, th, alt) = match (pw, ph) {
                            (Some(w), Some(h)) if (320.0..=8192.0).contains(&w) && (240.0..=8192.0).contains(&h) => {
                                let a = match (lw, lh) {
                                    (Some(a_w), Some(a_h)) if a_w >= 640.0 && a_h >= 480.0 => {
                                        Some((a_w.round() as u32, a_h.round() as u32))
                                    }
                                    _ => None,
                                };
                                (w.round() as u32, h.round() as u32, a)
                            }
                            _ => match (lw, lh) {
                                (Some(w), Some(h)) if w >= 320.0 && h >= 240.0 => {
                                    let scaled = ((w * ppp).round() as u32, (h * ppp).round() as u32);
                                    let logical = (w.round() as u32, h.round() as u32);
                                    (scaled.0, scaled.1, Some(logical))
                                }
                                _ => return,
                            },
                        };
                        let target = (dev.clone(), tw, th);
                        if inner.fit_target.as_ref() == Some(&target) {
                            return;
                        }
                        Some((dev, tw, th, alt, inner.fit_saved.is_none()))
                    }
                    _ => return,
                }
            }
        };

        let Some((dev, tw, th, alt, need_save)) = req else {
            let idle_done = {
                let inner = self.inner.lock().unwrap();
                inner.sessions.is_empty()
                    && inner.idle_since.map(|t| t.elapsed() > Duration::from_secs(10)).unwrap_or(true)
            };
            let want_off = {
                let inner = self.inner.lock().unwrap();
                !inner.settings.virtual_display || inner.settings.paused || inner.active.get("none").is_some()
            };
            if want_off || idle_done {
                self.release_fit_mode();
            }
            return;
        };

        if need_save {
            if let Some(orig) = current_mode(&dev) {
                self.inner.lock().unwrap().fit_saved = Some((dev.clone(), orig));
            }
        }
        self.inner.lock().unwrap().fit_target = Some((dev.clone(), tw, th));

        match fit_mode(&dev, tw, th, alt) {
            Ok(Some((gw, gh, ghz))) => {
                log::info!("resolution match: switched {dev} for {tw}x{th} -> {gw}x{gh} @ {ghz} Hz");
                let mons = enumerate_monitors();
                self.inner.lock().unwrap().monitors = mons;
                self.broadcast_window_list();
            }
            Ok(None) => {
                log::info!("resolution match: {dev} is already at closest mode for {tw}x{th}");
            }
            Err(e) => log::warn!("resolution match failed on {dev}: {e}"),
        }
    }

    fn paused_goodbye(&self) -> Value {
        json!({
            "reason": "paused",
            "reconnect": false,
            "message": format!("Sharing is paused on {}. Resume it from the Sill tray icon.", self.name)
        })
    }

    fn window_list_locked(&self, inner: &Inner) -> Value {
        let windows: Vec<Value> = inner
            .monitors
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "title": m.title(),
                    "appName": "Display",
                    "bundleID": "windows.display",
                    "width": m.logical_width(),
                    "height": m.logical_height(),
                })
            })
            .collect();
        let cursor_in_video = inner.running.as_ref().map(|r| r.cursor_in_video).unwrap_or(false);
        let mut wl = json!({
            "macName": self.name,
            "windows": windows,
            "active": inner.active,
            "launchID": self.launch_id,
            "hostVersion": env!("CARGO_PKG_VERSION"),
            "protocol": wire::PROTOCOL,
            "cursorInVideo": cursor_in_video,
            "clipboard": 1,
            "files": 1,
            "audio": 1,
        });
        if let Some(ref mac) = self.wol_mac {
            wl["wolMac"] = json!(mac);
        }
        wl
    }

    fn settings_state_locked(&self, inner: &Inner, answering: Option<Value>) -> Value {
        let s = &inner.settings;
        let sw = inner
            .pipeline
            .as_ref()
            .map(|p| p.software.load(Ordering::Relaxed))
            .unwrap_or(false);
        let mut obj = json!({
            "settings": {
                "maxFPS": s.max_fps,
                "bitrate": s.bitrate,
                "captureScale": s.capture_scale,
                "prioritizeSpeed": s.prioritize_speed,
                "virtualDisplay": s.virtual_display,
            },
            "persistent": true,
            "virtualDisplayAvailable": !self.test_source,
            "pixelMatch": !self.test_source,
            "softwareEncoder": sw,
        });
        if let (Some(r), Some(_)) = (&inner.running, &inner.pipeline) {
            let (w, h) = r.encode_size();
            let mbps = ((r.bitrate as f64 * r.fps as f64 / 60.0) / 1_000_000.0) as u64;
            obj["stream"] = json!({
                "width": w,
                "height": h,
                "fps": r.fps,
                "mbps": mbps,
                "onVirtualDisplay": inner.fit_saved.is_some(),
            });
        }
        if let Some(tok) = answering {
            obj["answering"] = tok;
        }
        obj
    }

    fn broadcast_window_list(&self) {
        let (msg, sessions) = {
            let inner = self.inner.lock().unwrap();
            (
                wire::jmsg(wire::WINDOW_LIST, &self.window_list_locked(&inner)),
                inner.sessions.clone(),
            )
        };
        for s in sessions {
            s.send(msg.clone());
        }
    }

    fn broadcast_settings(&self, except_sid: Option<u64>) {
        let (msg, sessions) = {
            let inner = self.inner.lock().unwrap();
            (
                wire::jmsg(wire::HOST_SETTINGS, &self.settings_state_locked(&inner, None)),
                inner.sessions.clone(),
            )
        };
        for s in sessions {
            if Some(s.id) != except_sid {
                s.send(msg.clone());
            }
        }
    }

    fn desired_spec(&self, inner: &Inner) -> Option<StreamSpec> {
        if inner.active.get("none").is_some() || inner.settings.paused {
            return None;
        }
        if inner.sessions.is_empty() {
            if let Some(since) = inner.idle_since {
                if since.elapsed() <= Duration::from_secs(10) {
                    return inner.running.clone();
                }
            }
            return None;
        }

        let want_id = inner.active["window"]["_0"].as_u64().map(|v| v as u32);
        let mut mon = want_id
            .and_then(|id| inner.monitors.iter().find(|m| m.id == id))
            .or_else(|| inner.monitors.iter().find(|m| m.primary))
            .or_else(|| inner.monitors.first())?
            .clone();
        if self.test_source {
            mon.width = 1280;
            mon.height = 720;
        }

        let client_fps = inner
            .sessions
            .iter()
            .map(|s| s.fps.load(Ordering::Relaxed) as u32)
            .max()
            .unwrap_or(60);
        let fps = client_fps
            .min(inner.settings.max_fps)
            .min(mon.refresh_hz.max(24))
            .clamp(24, 120);

        let cursor_in_video = inner.sessions.iter().any(|s| {
            let dev = s
                .hello
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|h| h["device"].as_str().map(String::from))
                .unwrap_or_default();
            !dev.starts_with("Sill Viewer")
        });

        Some(StreamSpec {
            monitor: mon,
            fps,
            bitrate: inner.settings.bitrate,
            scale_half: inner.settings.capture_scale < 1.5,
            prioritize_speed: inner.settings.prioritize_speed,
            cursor_in_video,
            test_source: self.test_source,
        })
    }

    /// Join any previously failed/retired pipeline or cursor threads so thread count stays bounded
    /// and GPU teardown completes before a replacement pipeline initializes.
    fn reap_retired(&self) {
        let (pipes, cursors) = {
            let mut inner = self.inner.lock().unwrap();
            (
                std::mem::take(&mut inner.retired_pipelines),
                std::mem::take(&mut inner.retired_cursors),
            )
        };
        for p in pipes {
            p.stop();
        }
        for c in cursors {
            c.stop();
        }
    }

    fn stop_stream(&self) {
        let (pipe, cw, ac, retired_pipes, retired_cursors) = {
            let mut inner = self.inner.lock().unwrap();
            inner.pipeline_gen = inner.pipeline_gen.wrapping_add(1);
            inner.running = None;
            (
                inner.pipeline.take(),
                inner.cursor_watcher.take(),
                inner.audio_capture.take(),
                std::mem::take(&mut inner.retired_pipelines),
                std::mem::take(&mut inner.retired_cursors),
            )
        };
        if let Some(p) = pipe {
            p.stop();
        }
        for p in retired_pipes {
            p.stop();
        }
        if let Some(c) = cw {
            c.stop();
        }
        for c in retired_cursors {
            c.stop();
        }
        if let Some(a) = ac {
            a.stop();
        }
    }

    fn sync_audio_capture(self: &Arc<Self>) {
        let (want, has_cap) = {
            let inner = self.inner.lock().unwrap();
            let want = !self.test_source
                && !inner.settings.paused
                && inner
                    .sessions
                    .iter()
                    .any(|s| s.audio_enabled.load(Ordering::Relaxed));
            (want, inner.audio_capture.is_some())
        };
        if want && !has_cap {
            let h = self.clone();
            let cap = AudioCapture::start(Arc::new(move |payload| {
                let msg = wire::pack(wire::AUDIO_DATA, &payload, false, None);
                let sessions = h.inner.lock().unwrap().sessions.clone();
                for s in &sessions {
                    s.send_audio(msg.clone());
                }
            }));
            self.inner.lock().unwrap().audio_capture = Some(cap);
        } else if !want && has_cap {
            if let Some(a) = self.inner.lock().unwrap().audio_capture.take() {
                a.stop();
            }
        }
    }

    fn apply_stream(self: &Arc<Self>) {
        self.reap_retired();
        self.apply_fit_mode_if_needed();
        let need_refresh_monitors = {
            let inner = self.inner.lock().unwrap();
            if inner.retry_after.is_some_and(|t| Instant::now() < t) {
                return;
            }
            !self.test_source && inner.fail_count > 0 && inner.pipeline.is_none()
        };
        if need_refresh_monitors {
            let mons = enumerate_monitors();
            if !mons.is_empty() {
                self.inner.lock().unwrap().monitors = mons;
            }
        }
        let (spec, already_ok) = {
            let inner = self.inner.lock().unwrap();
            if inner.retry_after.is_some_and(|t| Instant::now() < t) {
                return;
            }
            let spec = self.desired_spec(&inner);
            let ok = spec == inner.running && (spec.is_none() || inner.pipeline.is_some());
            (spec, ok)
        };
        if already_ok {
            return;
        }

        self.stop_stream();
        let Some(spec) = spec else {
            log::info!("nothing to stream");
            self.broadcast_settings(None);
            self.notify_status();
            return;
        };

        log::info!(
            "starting stream: {} ({}x{} -> {:?} @ {} fps, {} Mbps, cursor={})",
            spec.monitor.title(),
            spec.monitor.width,
            spec.monitor.height,
            spec.encode_size(),
            spec.fps,
            spec.bitrate / 1_000_000,
            spec.cursor_in_video
        );

        let gen = {
            let mut inner = self.inner.lock().unwrap();
            inner.pipeline_gen = inner.pipeline_gen.wrapping_add(1);
            inner.pipeline_gen
        };

        let host_au = self.clone();
        let on_au = Arc::new(move |params: Option<Vec<Vec<u8>>>, au: Vec<u8>, key: bool| {
            host_au.on_au(params, au, key);
        });

        let host_fail = self.clone();
        let on_fail = Arc::new(move |reason: String| {
            host_fail.on_pipeline_failed(gen, reason);
        });

        let pipe = PipelineHandle::start(spec.clone(), on_au, on_fail);
        let cw = if !spec.test_source {
            let h = self.clone();
            Some(CursorWatcher::start(Arc::new(move |blob| {
                let msg = wire::pack(wire::CURSOR_SHAPE, &blob, false, None);
                let sessions = {
                    let mut inner = h.inner.lock().unwrap();
                    inner.last_cursor_shape = Some(blob);
                    inner.sessions.clone()
                };
                for s in &sessions {
                    s.send(msg.clone());
                }
            })))
        } else {
            None
        };
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.pipeline_gen == gen {
                inner.running = Some(spec);
                inner.pipeline = Some(pipe);
                inner.cursor_watcher = cw;
                inner.last_frames = (0, Instant::now());
                inner.rate_mark = (0, Instant::now());
                inner.retry_after = None;
            } else {
                // Pipeline already failed before we finished storing it; retire handles for joining.
                inner.retired_pipelines.push(pipe);
                if let Some(c) = cw {
                    inner.retired_cursors.push(c);
                }
            }
        }
        self.sync_audio_capture();
        self.broadcast_settings(None);
        self.broadcast_window_list();
        self.notify_status();
    }

    fn on_au(&self, params: Option<Vec<Vec<u8>>>, au: Vec<u8>, key: bool) {
        let params_msg = if key {
            params.map(|ps| {
                wire::pack(
                    wire::PARAMETER_SETS,
                    &wire::parameter_sets_payload(&ps, 4),
                    true,
                    None,
                )
            })
        } else {
            None
        };
        let frame_msg = wire::pack(wire::FRAME, &au, key, None);

        let sessions = self.inner.lock().unwrap().sessions.clone();
        let mut need_key = false;
        for s in &sessions {
            if s.offer_au(params_msg.as_ref(), &frame_msg, key) || (s.is_waiting_key() && !key) {
                need_key = true;
            }
        }
        if need_key {
            if let Some(ref p) = self.inner.lock().unwrap().pipeline {
                p.force_keyframe();
            }
        }
    }

    fn on_pipeline_failed(&self, gen: u64, reason: String) {
        if self.quit_flag.load(Ordering::Relaxed) {
            return;
        }
        log::warn!("pipeline failed: {reason}");
        let mut inner = self.inner.lock().unwrap();
        if inner.pipeline_gen != gen {
            return;
        }
        inner.pipeline_gen = inner.pipeline_gen.wrapping_add(1);
        let frames = inner
            .pipeline
            .as_ref()
            .map(|p| p.frames.load(Ordering::Relaxed))
            .unwrap_or(0);
        inner.fail_count = if frames == 0 {
            inner.fail_count.saturating_add(1)
        } else {
            0
        };
        let delay = retry_backoff(inner.fail_count);
        inner.retry_after = Some(Instant::now() + delay);
        inner.running = None;
        if let Some(p) = inner.pipeline.take() {
            inner.retired_pipelines.push(p);
        }
        if let Some(c) = inner.cursor_watcher.take() {
            inner.retired_cursors.push(c);
        }
        log::info!(
            "retrying stream in {:.1} s (consecutive failures: {})",
            delay.as_secs_f64(),
            inner.fail_count
        );
        self.apply_needed.store(true, Ordering::SeqCst);
    }

    fn watchdog_loop(self: Arc<Self>) {
        while !self.quit_flag.load(Ordering::Relaxed) {
            self.reap_retired();

            if self.apply_needed.swap(false, Ordering::SeqCst) {
                self.apply_stream();
                self.sync_audio_capture();
            }

            let mut need_restart = false;
            let mut need_idle_check = false;
            {
                let mut inner = self.inner.lock().unwrap();
                if inner.retry_after.is_some_and(|t| Instant::now() >= t) {
                    inner.retry_after = None;
                    self.apply_needed.store(true, Ordering::SeqCst);
                }
                let active_info = match (inner.pipeline.as_ref(), inner.running.as_ref()) {
                    (Some(pipe), Some(spec)) => Some((pipe.frames.load(Ordering::Relaxed), spec.encode_size())),
                    _ => None,
                };
                if let Some((f, (ew, eh))) = active_info {
                    let now = Instant::now();
                    if f != inner.last_frames.0 {
                        inner.last_frames = (f, now);
                        if f > 30 {
                            inner.fail_count = 0;
                        }
                    } else if now.saturating_duration_since(inner.last_frames.1) > Duration::from_secs(10) {
                        inner.fail_count = inner.fail_count.saturating_add(1);
                        let delay = retry_backoff(inner.fail_count);
                        inner.retry_after = Some(now + delay);
                        log::warn!(
                            "no frames encoded for 10 s; stopping pipeline and retrying in {:.1} s (consecutive failures: {})",
                            delay.as_secs_f64(),
                            inner.fail_count
                        );
                        need_restart = true;
                    }
                    let (rm_f, rm_t) = inner.rate_mark;
                    let dt = now.saturating_duration_since(rm_t).as_secs_f64();
                    if dt >= 10.0 {
                        let fps = (f.saturating_sub(rm_f)) as f64 / dt;
                        log::info!("rate: {:.1} fps encoded ({}x{})", fps, ew, eh);
                        inner.rate_mark = (f, now);
                    }
                }
                if inner.idle_since.is_some_and(|t| t.elapsed() > Duration::from_secs(10))
                    && inner.running.is_some()
                {
                    need_idle_check = true;
                }
            }

            if need_restart {
                self.stop_stream();
            } else if need_idle_check {
                self.apply_stream();
            }

            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn handle_select(&self, src: Value) {
        let Some(obj) = src.as_object() else { return };
        if obj.len() != 1 {
            return;
        }
        let chosen = {
            let inner = self.inner.lock().unwrap();
            if let Some(wid) = obj.get("window").and_then(|w| w.get("_0")).and_then(|v| v.as_u64()) {
                let known = inner.monitors.iter().any(|m| m.id as u64 == wid);
                if known { src } else { json!({"desktop": {}}) }
            } else {
                src
            }
        };
        {
            let mut inner = self.inner.lock().unwrap();
            inner.active = chosen.clone();
            inner.fail_count = 0;
            inner.retry_after = None;
        }
        log::info!("source selected: {chosen}");
        self.broadcast_window_list();
        self.apply_needed.store(true, Ordering::SeqCst);
    }

    fn handle_change_settings(&self, session: &Arc<Session>, ch: &Value) {
        let answering = ch.get("token").cloned();
        let reply = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(fps) = ch["maxFPS"].as_u64() {
                if matches!(fps, 30 | 60 | 120) {
                    inner.settings.max_fps = fps as u32;
                }
            }
            if let Some(br) = ch["bitrate"].as_u64() {
                if (1_000_000..=300_000_000).contains(&br) {
                    inner.settings.bitrate = br;
                }
            }
            if let Some(sc) = ch["captureScale"].as_f64() {
                if (sc - 1.0).abs() < 0.01 || (sc - 2.0).abs() < 0.01 {
                    inner.settings.capture_scale = sc;
                }
            }
            if let Some(ps) = ch["prioritizeSpeed"].as_bool() {
                inner.settings.prioritize_speed = ps;
            }
            if let Some(vd) = ch["virtualDisplay"].as_bool() {
                inner.settings.virtual_display = vd;
            }
            inner.settings.save();
            log::info!("settings updated: {:?}", inner.settings);
            wire::jmsg(wire::HOST_SETTINGS, &self.settings_state_locked(&inner, answering))
        };
        session.send(reply);
        self.broadcast_settings(Some(session.id));
        self.apply_needed.store(true, Ordering::SeqCst);
    }

    fn handle_clipboard_from_device(&self, session: &Arc<Session>, v: &Value) {
        let Some(text) = v["text"].as_str() else { return };
        if text.is_empty() || text.len() > wire::MAX_CLIPBOARD_TEXT {
            return;
        }
        let others = {
            let mut inner = self.inner.lock().unwrap();
            inner.clip_last = Some(text.to_string());
            inner
                .sessions
                .iter()
                .filter(|s| s.id != session.id)
                .cloned()
                .collect::<Vec<_>>()
        };
        let _ = clipboard::set_text(text);
        for other in others {
            send_clipboard(&other, text);
        }
    }
}

fn send_clipboard(session: &Session, text: &str) {
    if session.clip_sub.load(Ordering::Relaxed) {
        if text.len() <= wire::SILL_CLIPBOARD_TEXT {
            session.send(wire::jmsg(wire::SILL_CLIPBOARD, &json!({"text": text})));
        }
    } else {
        session.send(wire::jmsg(wire::CLIPBOARD, &json!({"text": text})));
    }
}

impl DoorHandler for Host {
    fn handle_pairing(&self, req: Option<&Value>, fp: &[u8; 32]) -> Value {
        let res = self.pairing.handle(req, fp);
        if res["ok"] == true {
            self.notify_status();
        }
        res
    }

    fn session_started(&self, session: Arc<Session>) {
        let (paused, wl, hs, has_pipe) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.settings.paused {
                (true, Value::Null, Value::Null, false)
            } else {
                inner.sessions.push(session.clone());
                inner.idle_since = None;
                inner.fail_count = 0;
                inner.retry_after = None;
                let wl = self.window_list_locked(&inner);
                let hs = self.settings_state_locked(&inner, None);
                let has_pipe = inner.pipeline.is_some();
                (false, wl, hs, has_pipe)
            }
        };
        if paused {
            log::info!("{} refused: sharing is paused", session.name);
            session.close(Some(self.paused_goodbye()));
            return;
        }
        crate::input::wake_display();
        self.input.lock().unwrap().add_session(session.id);
        session.send(wire::jmsg(wire::WINDOW_LIST, &wl));
        session.send(wire::jmsg(wire::HOST_SETTINGS, &hs));
        session.send(wire::jmsg(wire::APP_LIST, &json!([])));
        if let Some(blob) = self.inner.lock().unwrap().last_cursor_shape.clone() {
            session.send(wire::pack(wire::CURSOR_SHAPE, &blob, false, None));
        }
        self.apply_needed.store(true, Ordering::SeqCst);
        if has_pipe {
            if let Some(ref p) = self.inner.lock().unwrap().pipeline {
                p.force_keyframe();
            }
        }
        self.notify_status();
    }

    fn session_ended(&self, session: &Arc<Session>) {
        self.input.lock().unwrap().remove_session(session.id);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.sessions.retain(|s| s.id != session.id);
            if inner.sessions.is_empty() {
                inner.idle_since = Some(Instant::now());
            }
        }
        self.apply_needed.store(true, Ordering::SeqCst);
        self.notify_status();
    }

    fn on_message(&self, session: &Arc<Session>, kind: u8, _ts: f64, payload: &[u8]) {
        match kind {
            wire::HELLO => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    let mut h = session.hello.lock().unwrap();
                    if h.is_none() {
                        log::info!(
                            "{}: Sill {} on {}",
                            session.name,
                            v["appVersion"].as_str().unwrap_or("?"),
                            v["device"].as_str().unwrap_or("?")
                        );
                        *h = Some(v);
                        drop(h);
                        self.apply_needed.store(true, Ordering::SeqCst);
                    }
                }
            }
            wire::SELECT_SOURCE => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    self.handle_select(v);
                }
            }
            wire::VIEWPORT => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    if let Some(fps) = v["fps"].as_u64() {
                        session.fps.store(fps.clamp(24, 120), Ordering::Relaxed);
                    }
                    *session.viewport.lock().unwrap() = Some(v);
                    self.apply_needed.store(true, Ordering::SeqCst);
                }
            }
            wire::INPUT => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    let mon = self
                        .inner
                        .lock()
                        .unwrap()
                        .running
                        .as_ref()
                        .map(|r| r.monitor.clone());
                    self.input.lock().unwrap().handle(session.id, &v, mon.as_ref());
                }
            }
            wire::CHANGE_SETTINGS => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    self.handle_change_settings(session, &v);
                }
            }
            wire::CLIENT_STATS => {
                if let Ok(st) = serde_json::from_slice::<Value>(payload) {
                    let mut last = session.stats_logged.lock().unwrap();
                    let due = last
                        .map(|t| t.elapsed() >= Duration::from_secs(10))
                        .unwrap_or(true);
                    if due {
                        *last = Some(Instant::now());
                        log::info!(
                            "{} sees {} fps, frame age {} ms, rtt {} ms",
                            session.name,
                            st["fps"],
                            st["frameAgeMs"],
                            st["rttMs"]
                        );
                    }
                }
            }
            wire::PAIRING_WANTED => {
                self.pairing.open_window(false);
            }
            wire::CLIPBOARD => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    self.handle_clipboard_from_device(session, &v);
                }
            }
            wire::SILL_CLIPBOARD => {
                let v = serde_json::from_slice::<Value>(payload).unwrap_or_else(|_| json!({}));
                if v["stop"] == true {
                    session.clip_sub.store(false, Ordering::Relaxed);
                    return;
                }
                session.clip_sub.store(true, Ordering::Relaxed);
                if v.get("text").is_some() {
                    self.handle_clipboard_from_device(session, &v);
                }
            }
            wire::FILE_START | wire::FILE_DATA | wire::FILE_END | wire::FILE_CANCEL => {
                let (note, cancel_id) = session.incoming_files.lock().unwrap().on_message(kind, payload);
                if let Some(text) = note {
                    session.send(files::status_msg(text));
                }
                if let Some(cid) = cancel_id {
                    session.send(wire::jmsg(wire::FILE_CANCEL, &json!({"id": cid})));
                }
            }
            wire::FILE_REQUEST => {
                let s = session.clone();
                let paths = clipboard::get_copied_files();
                if paths.is_empty() {
                    s.send(files::status_msg(format!(
                        "No files are copied on {}. Select files in Explorer, press Ctrl+C, then try again.",
                        self.name
                    )));
                } else {
                    if self.active_file_sends.load(Ordering::Relaxed) >= 2 {
                        s.send(files::status_msg("A file transfer is already in progress."));
                        return;
                    }
                    self.active_file_sends.fetch_add(1, Ordering::SeqCst);
                    let active_sends = self.active_file_sends.clone();
                    let fid = self.file_id.fetch_add(100_000, Ordering::SeqCst);
                    if std::thread::Builder::new()
                        .name("send-files".into())
                        .spawn(move || {
                            struct SendGuard(Arc<AtomicU32>);
                            impl Drop for SendGuard {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::SeqCst);
                                }
                            }
                            let _guard = SendGuard(active_sends);
                            let counter = AtomicU32::new(fid);
                            let next_id = || counter.fetch_add(1, Ordering::SeqCst);
                            let send_ctrl = |b: Vec<u8>| s.send(b);
                            let send_bulk = |b: Vec<u8>| s.send_bulk(b);
                            files::send_paths(&paths, &next_id, &send_ctrl, &send_bulk);
                        })
                        .is_err()
                    {
                        self.active_file_sends.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            wire::AUDIO_CONTROL => {
                if let Ok(v) = serde_json::from_slice::<Value>(payload) {
                    if let Some(en) = v["enabled"].as_bool() {
                        session.audio_enabled.store(en, Ordering::Relaxed);
                        log::info!("{}: audio {}", session.name, if en { "on" } else { "off" });
                        self.apply_needed.store(true, Ordering::SeqCst);
                    }
                }
            }
            _ => {}
        }
    }

    fn ticking(&self) -> bool {
        self.inner.lock().unwrap().pipeline.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{b64u, b64u_decode, cert_fingerprint, mac_id};
    use crate::wire::Reader;
    use hmac::{Hmac, Mac};
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
    use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme};
    use sha2::Sha256;
    use std::io::{Read, Write};
    use std::net::TcpStream;

    #[derive(Debug)]
    struct TestPinVerifier {
        pin: Option<[u8; 32]>,
        seen: Arc<Mutex<Option<[u8; 32]>>>,
        provider: Arc<CryptoProvider>,
    }

    impl ServerCertVerifier for TestPinVerifier {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            let fp = cert_fingerprint(end_entity.as_ref())
                .ok_or_else(|| rustls::Error::General("not p256".into()))?;
            if let Some(p) = self.pin {
                if p != fp {
                    return Err(rustls::Error::General("pin mismatch".into()));
                }
            }
            *self.seen.lock().unwrap() = Some(fp);
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("no tls12".into()))
        }
        fn verify_tls13_signature(
            &self,
            msg: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                msg,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider.signature_verification_algorithms.supported_schemes()
        }
    }

    fn test_connect(
        port: u16,
        alpn: &[u8],
        pin: Option<[u8; 32]>,
        client_id: &Identity,
    ) -> (ClientConnection, TcpStream, [u8; 32]) {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let seen = Arc::new(Mutex::new(None));
        let verifier = TestPinVerifier { pin, seen: seen.clone(), provider: provider.clone() };
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(
                vec![CertificateDer::from(client_id.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(client_id.key_der.clone())),
            )
            .unwrap();
        cfg.alpn_protocols = vec![alpn.to_vec()];
        cfg.resumption = rustls::client::Resumption::disabled();

        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut conn = ClientConnection::new(Arc::new(cfg), ServerName::try_from("sill").unwrap()).unwrap();
        while conn.is_handshaking() {
            conn.complete_io(&mut sock).unwrap();
        }
        assert_eq!(conn.alpn_protocol(), Some(alpn));
        let fp = seen.lock().unwrap().unwrap();
        (conn, sock, fp)
    }

    fn client_send(conn: &mut ClientConnection, sock: &mut TcpStream, data: &[u8]) {
        conn.writer().write_all(data).unwrap();
        while conn.wants_write() {
            conn.write_tls(sock).unwrap();
        }
    }

    fn client_read_msg(
        conn: &mut ClientConnection,
        sock: &mut TcpStream,
        reader: &mut Reader,
    ) -> wire::Message {
        let mut raw = [0u8; 65536];
        let mut plain = [0u8; 65536];
        loop {
            if let Some(m) = reader.next().unwrap() {
                return m;
            }
            let n = sock.read(&mut raw).unwrap();
            assert!(n > 0, "EOF before message");
            let mut slice = &raw[..n];
            while !slice.is_empty() {
                conn.read_tls(&mut slice).unwrap();
                conn.process_new_packets().unwrap();
                loop {
                    match conn.reader().read(&mut plain) {
                        Ok(0) => break,
                        Ok(k) => reader.feed(&plain[..k]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("tls read: {e}"),
                    }
                }
            }
        }
    }

    #[test]
    fn retry_backoff_is_exponential_and_capped() {
        assert_eq!(retry_backoff(0), Duration::from_millis(250));
        assert_eq!(retry_backoff(1), Duration::from_millis(500));
        assert_eq!(retry_backoff(2), Duration::from_secs(1));
        assert_eq!(retry_backoff(3), Duration::from_secs(2));
        assert_eq!(retry_backoff(4), Duration::from_secs(4));
        assert_eq!(retry_backoff(5), Duration::from_secs(8));
        assert_eq!(retry_backoff(6), Duration::from_secs(16));
        assert_eq!(retry_backoff(7), Duration::from_secs(30));
        assert_eq!(retry_backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn live_pairing_and_hevc_stream() {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
        let tmp_client_dir = std::env::temp_dir().join(format!("sill-test-client-{}", uuid::Uuid::new_v4()));
        let client_id = Identity::load_or_create_in(&tmp_client_dir).unwrap();

        let shown_code: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let shown_cb = shown_code.clone();

        let host = Host::start(
            HostConfig {
                name: "TestWinHost".into(),
                port: 0,
                open: false,
                command_key: CommandKey::Ctrl,
                test_source: true,
            },
            move |ev| {
                if let PairEvent::Show(info) = ev {
                    let digits: String = info.grouped_code.chars().filter(|c| c.is_ascii_digit()).collect();
                    *shown_cb.lock().unwrap() = Some(digits);
                }
            },
        )
        .expect("Host::start failed");

        // 1. Ask to pair
        let host_fp = {
            let (mut c, mut s, fp) = test_connect(host.port, wire::PAIRING_ALPN, None, &client_id);
            let mut r = Reader::new(wire::MAX_PAIRING_PAYLOAD);
            client_send(
                &mut c,
                &mut s,
                &wire::jmsg(
                    wire::PAIR_REQUEST,
                    &json!({"v": 1, "method": "ask", "proof": "", "name": "TestClient", "model": "Test"}),
                ),
            );
            let m = client_read_msg(&mut c, &mut s, &mut r);
            assert_eq!(m.kind, wire::PAIR_RESULT);
            let v: Value = serde_json::from_slice(&m.payload).unwrap();
            assert_eq!(v["reason"], "shown");
            fp
        };

        // 2. Complete pairing with the 12-digit code
        let code = shown_code.lock().unwrap().clone().expect("pairing code not shown");
        assert_eq!(code.len(), 12);
        {
            let (mut c, mut s, fp) = test_connect(host.port, wire::PAIRING_ALPN, Some(host_fp), &client_id);
            let mut r = Reader::new(wire::MAX_PAIRING_PAYLOAD);
            let mut key = [0u8; 32];
            let mut salt = b"sill-pair-v1".to_vec();
            salt.extend_from_slice(&fp);
            pbkdf2::pbkdf2_hmac::<Sha256>(code.as_bytes(), &salt, 600_000, &mut key);
            let mut m_dev = <Hmac<Sha256> as Mac>::new_from_slice(&key).unwrap();
            m_dev.update(b"sill-pair-v1 device\0");
            m_dev.update(&client_id.fingerprint);
            m_dev.update(&fp);
            let dev_proof = m_dev.finalize().into_bytes();

            client_send(
                &mut c,
                &mut s,
                &wire::jmsg(
                    wire::PAIR_REQUEST,
                    &json!({"v": 1, "method": "code", "proof": b64u(&dev_proof), "name": "TestClient", "model": "Test"}),
                ),
            );
            let msg = client_read_msg(&mut c, &mut s, &mut r);
            assert_eq!(msg.kind, wire::PAIR_RESULT);
            let v: Value = serde_json::from_slice(&msg.payload).unwrap();
            assert_eq!(v["ok"], true, "pairing failed: {v}");
            assert_eq!(v["macID"].as_str(), Some(mac_id(&fp).as_str()));

            let mut m_mac = <Hmac<Sha256> as Mac>::new_from_slice(&key).unwrap();
            m_mac.update(b"sill-pair-v1 mac\0");
            m_mac.update(&fp);
            m_mac.update(&client_id.fingerprint);
            let expected_mac_proof = m_mac.finalize().into_bytes();
            assert_eq!(b64u_decode(v["proof"].as_str().unwrap()).unwrap(), expected_mac_proof.as_slice());
        }

        // 3. Connect live session, select desktop, verify PING/PONG + PARAMETER_SETS + live HEVC keyframe!
        {
            let (mut c, mut s, _) = test_connect(host.port, wire::SESSION_ALPN, Some(host_fp), &client_id);
            let mut r = Reader::new(32 << 20);
            client_send(
                &mut c,
                &mut s,
                &wire::jmsg(
                    wire::HELLO,
                    &json!({"appVersion": "0.1.0", "build": "1", "protocol": 1, "device": "Sill Viewer (Windows)"}),
                ),
            );
            client_send(&mut c, &mut s, &wire::jmsg(wire::SELECT_SOURCE, &json!({"desktop": {}})));
            client_send(&mut c, &mut s, &wire::jmsg(wire::VIEWPORT, &json!({"width": 1920, "height": 1080, "fps": 60})));
            client_send(&mut c, &mut s, &wire::pack(wire::PING, &42.0f64.to_bits().to_be_bytes(), false, Some(1.0)));

            let mut got_wl = false;
            let mut got_settings = false;
            let mut got_pong = false;
            let mut got_params = false;
            let mut got_keyframe = false;
            let mut frame_count = 0usize;
            let deadline = Instant::now() + Duration::from_secs(12);

            while Instant::now() < deadline && !(got_wl && got_settings && got_pong && got_params && got_keyframe && frame_count >= 2) {
                let m = client_read_msg(&mut c, &mut s, &mut r);
                match m.kind {
                    wire::WINDOW_LIST => {
                        let v: Value = serde_json::from_slice(&m.payload).unwrap();
                        assert_eq!(v["clipboard"], 1);
                        assert_eq!(v["files"], 1);
                        assert!(!v["windows"].as_array().unwrap().is_empty());
                        got_wl = true;
                    }
                    wire::HOST_SETTINGS => got_settings = true,
                    wire::PONG => got_pong = true,
                    wire::PARAMETER_SETS => {
                        assert!(m.payload.len() >= 2);
                        assert_eq!(m.payload[0], 4); // 4-byte NAL length prefix
                        assert!(m.payload[1] >= 3, "expected VPS+SPS+PPS, got {}", m.payload[1]);
                        got_params = true;
                    }
                    wire::FRAME => {
                        assert!(m.payload.len() > 8);
                        if m.key {
                            got_keyframe = true;
                        }
                        frame_count += 1;
                    }
                    _ => {}
                }
            }
            assert!(got_wl, "did not receive WINDOW_LIST");
            assert!(got_settings, "did not receive HOST_SETTINGS");
            assert!(got_pong, "did not receive PONG");
            assert!(got_params, "did not receive HEVC PARAMETER_SETS (VPS/SPS/PPS)");
            assert!(got_keyframe, "did not receive HEVC IDR keyframe");
            println!(
                "LIVE TEST PASSED! encoder={:?}, received {} HEVC frames (with VPS/SPS/PPS + IDR keyframe)",
                host.status().encoder,
                frame_count
            );
        }

        // Clean up paired test device so we don't pollute real devices.json
        host.forget_device(&b64u(&client_id.fingerprint));
        host.quit();
        let _ = std::fs::remove_dir_all(&tmp_client_dir);
    }

    #[test]
    #[ignore]
    fn soak_live_stream_and_restarts() {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
        let soak_secs: u64 = std::env::var("SILL_SOAK_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        let tmp_dir = std::env::temp_dir().join(format!("sill-soak-{}", uuid::Uuid::new_v4()));
        let client_id = Identity::load_or_create_in(&tmp_dir).unwrap();
        let host = Host::start(
            HostConfig {
                name: "SoakWinHost".into(),
                port: 0,
                open: true,
                command_key: CommandKey::Ctrl,
                test_source: true,
            },
            |_| {},
        )
        .expect("Host::start failed");

        println!("SOAK_PID={} DURATION={}s", std::process::id(), soak_secs);

        let (mut c, mut s, _) = test_connect(host.port, wire::SESSION_ALPN, None, &client_id);
        let mut r = Reader::new(32 << 20);
        client_send(
            &mut c,
            &mut s,
            &wire::jmsg(
                wire::HELLO,
                &json!({"appVersion": "0.1.0", "build": "1", "protocol": 1, "device": "Sill Viewer (Windows)"}),
            ),
        );
        client_send(&mut c, &mut s, &wire::jmsg(wire::SELECT_SOURCE, &json!({"desktop": {}})));
        client_send(&mut c, &mut s, &wire::jmsg(wire::VIEWPORT, &json!({"width": 1280, "height": 720, "fps": 30})));

        let start = Instant::now();
        let mut last_ping = Instant::now();
        let mut last_toggle = Instant::now();
        let mut toggle_count = 0u32;
        let mut total_frames = 0u64;
        let mut raw = [0u8; 65536];
        let mut plain = [0u8; 65536];
        s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();

        while start.elapsed() < Duration::from_secs(soak_secs) {
            if last_ping.elapsed() >= Duration::from_secs(2) {
                client_send(&mut c, &mut s, &wire::pack(wire::PING, &1.0f64.to_bits().to_be_bytes(), false, Some(1.0)));
                last_ping = Instant::now();
            }
            // Trigger a full pipeline stop + start every 25 seconds during the soak
            if last_toggle.elapsed() >= Duration::from_secs(25) {
                toggle_count += 1;
                client_send(&mut c, &mut s, &wire::jmsg(wire::SELECT_SOURCE, &json!({"none": {}})));
                std::thread::sleep(Duration::from_millis(600));
                client_send(&mut c, &mut s, &wire::jmsg(wire::SELECT_SOURCE, &json!({"desktop": {}})));
                last_toggle = Instant::now();
                println!(
                    "SOAK t={}s: triggered pipeline restart #{toggle_count}, total_frames={total_frames}",
                    start.elapsed().as_secs()
                );
            }
            match s.read(&mut raw) {
                Ok(0) => break,
                Ok(n) => {
                    let mut slice = &raw[..n];
                    while !slice.is_empty() {
                        c.read_tls(&mut slice).unwrap();
                        c.process_new_packets().unwrap();
                        loop {
                            match c.reader().read(&mut plain) {
                                Ok(0) => break,
                                Ok(k) => r.feed(&plain[..k]),
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                Err(e) => panic!("tls read: {e}"),
                            }
                        }
                    }
                    while let Ok(Some(m)) = r.next() {
                        if m.kind == wire::FRAME {
                            total_frames += 1;
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(e) => panic!("socket read: {e}"),
            }
        }

        println!("SOAK_DONE total_frames={total_frames} restarts={toggle_count}");
        assert!(total_frames >= 60, "expected >= 60 encoded frames during soak, got {total_frames}");
        drop(s);
        drop(c);
        host.quit();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
