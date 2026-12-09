//! The window: computers on the network, pairing, and the stream with mouse and keyboard.

use crate::decode::{self, Shared};
use crate::discovery::{Browser, Found};
use crate::identity::{self, Identity, SavedHost};
use crate::input;
use crate::pairing;
use crate::render::{self, VideoCallback};
use crate::tray::{self, Tray};
use crate::session::{Event, Session};
use crate::wol;
use crate::wire;
use eframe::egui::{self, Color32, Modifiers, Pos2, Rect, RichText, Vec2};
use eframe::egui_wgpu;
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::tray::PRESETS;

/// Zoom, in percent of one picture pixel per screen pixel; 0 = fit the window. Kept between runs.
static ZOOM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// How long the pointer rests at the top edge in full screen before the bar comes back.
const BAR_REVEAL: Duration = Duration::from_millis(300);
/// The pointer left the window this close to the top (points): it went out through the top edge.
const TOP_EXIT: f32 = 24.0;
/// Fallback top offset on macOS full screen if the sliding title bar window isn't visible yet.
#[cfg(not(target_os = "macos"))]
const MAC_MENU_BAR: f32 = 0.0;
const ZOOMS: [(u32, &str); 6] = [(0, "Fit"), (100, "100%"), (125, "125%"), (150, "150%"), (175, "175%"), (200, "200%")];

fn zoom() -> u32 {
    ZOOM.load(std::sync::atomic::Ordering::Relaxed)
}

fn set_zoom(z: u32) {
    ZOOM.store(z, std::sync::atomic::Ordering::Relaxed);
    let _ = std::fs::write(identity::config_dir().join("zoom.txt"), z.to_string());
}

#[derive(Clone)]
struct Target {
    name: String,
    addr: String,
    saved: Option<SavedHost>,
    pairing_required: bool,
}

enum Task {
    Asked(Result<(String, [u8; 32]), String>),
    Paired(Result<SavedHost, String>),
    Connected(Result<Box<Live>, String>, Target),
    LearnedMac(String, String),
    WakeProbe(String, bool),
}

struct WakeWatch {
    host: SavedHost,
    started: Instant,
    last_probe: Instant,
    probing: bool,
    resent_count: u8,
}

struct Live {
    session: Session,
    events: Receiver<Event>,
    shared: Arc<Mutex<Shared>>,
    windows: Vec<Value>,
    active: Value,
    mac_name: String,
    /// The paired computers, for the switcher: (id, name, on the network now, this one).
    machines: Vec<(String, String, bool, bool)>,
    /// A tray-style command the switcher asked for ("connect:<id>").
    switch_to: Option<String>,
    /// The last file transfer note, and when it came.
    note: Option<(String, Instant)>,
    /// The automatic Desktop picks: when the last went out, and how many in a row found nothing
    /// streaming afterwards. A host that cannot start its desktop answers each pick with "none"
    /// at once, so without a pause the two would loop as fast as the network allows.
    auto_pick: Option<(Instant, u32)>,
    /// A window list has arrived: the host is ready for a pick.
    listed: bool,
    /// Where a zoomed picture is panned to, as fractions (follows the pointer).
    pan: (f32, f32),
    /// The host takes and sends files (sill-linux says so in its window list; Sill on a Mac does not).
    files_ok: bool,
    /// The host supports system audio streaming ("audio": 1 in WINDOW_LIST).
    audio_ok: bool,
    audio_on: bool,
    /// Latest decoded remote cursor geometry (hot_x, hot_y, width_pt, height_pt); texture lives on `App`.
    remote_cursor: Option<(f32, f32, f32, f32)>,
    settings: Option<Value>,
    rtt: f64,
    sent_viewport: (f32, f32, u32, u32, u32, u32),
    match_screen: bool,
    sent_mods: Modifiers,
    keys_down: Vec<u32>,
    buttons_down: Vec<&'static str>,
    scroll_open: Option<Instant>,
    last_pos: (f64, f64),
    token: i64,
    fps: u32,
    cursor_in_video: bool,
    fullscreen: bool,
    /// The window's real full screen state, as last seen: the OS can change it (the Mac's green
    /// button, Ctrl+Cmd+F, F11 on Linux), and then the app follows.
    os_fullscreen: Option<bool>,
    /// The host's advertised hardware MAC address for Wake-on-LAN, if reported in WINDOW_LIST.
    learned_wol_mac: Option<String>,
    /// The full screen bar: when the pointer reached the top edge, whether the bar shows, and
    /// where it ends (to keep it while the pointer is on it).
    bar_hold: Option<Instant>,
    bar_shown: bool,
    bar_bottom: f32,
    bar_last_y: f32,
}

enum Screen {
    Home { status: String },
    Pairing { target: Target, pin: Option<[u8; 32]>, code: String, status: String, busy: bool },
    Connecting(Target),
    Stream(Box<Live>, Target),
}

pub struct App {
    id: Arc<Identity>,
    hosts: Vec<SavedHost>,
    browser: Browser,
    screen: Screen,
    tasks: (Sender<Task>, Receiver<Task>),
    wake: Arc<dyn Fn() + Send + Sync>,
    manual: String,
    tray: Option<Tray>,
    quitting: bool,
    /// The paired computer whose Forget was clicked once (the second click confirms).
    forget_confirm: Option<String>,
    /// Inline MAC address editor for Wake-on-LAN: (mac_id, display_name, text).
    wol_edit: Option<(String, String, String)>,
    /// Short Wake-on-LAN feedback banner on the Home screen: (message, is_error, timestamp).
    wol_notice: Option<(String, bool, Instant)>,
    /// Auto-connect watcher started after clicking Wake on LAN for an offline host.
    waking: Option<WakeWatch>,
    /// Paired host IDs we already proactively checked in the OS ARP cache this launch.
    arp_probed: std::collections::HashSet<String>,
    /// macOS: close was clicked while in full screen; exit full screen first, then minimize.
    pending_minimize: Option<Instant>,
    /// Reusable remote cursor texture kept alive across updates & sessions: egui-wgpu 0.29 calls
    /// `texture.destroy()` on freed textures before `Queue::submit()`, so dropping a newly
    /// uploaded or drawn `TextureHandle` in the same frame panics wgpu validation.
    remote_cursor_tex: Option<egui::TextureHandle>,
    /// Last time the tray menu / machine switcher list was refreshed during streaming.
    last_chrome_sync: Instant,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, id: Identity) -> App {
        let _ = crate::single::CTX.set(cc.egui_ctx.clone());
        #[cfg(windows)]
        crate::win::remember(cc);
        if let Some(rs) = cc.wgpu_render_state.as_ref() {
            render::init(rs);
        }
        if let Some(z) = std::fs::read_to_string(identity::config_dir().join("zoom.txt")).ok().and_then(|t| t.trim().parse().ok()) {
            ZOOM.store(z, std::sync::atomic::Ordering::Relaxed);
        }
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let ctx = cc.egui_ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
        let tray = match Tray::new(&cc.egui_ctx) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!("no tray icon: {e}");
                None
            }
        };
        App {
            id: Arc::new(id),
            hosts: identity::load_hosts(),
            browser: Browser::start(wake.clone()),
            screen: Screen::Home { status: String::new() },
            tasks: channel(),
            wake,
            manual: String::new(),
            tray,
            quitting: false,
            forget_confirm: None,
            wol_edit: None,
            wol_notice: None,
            waking: None,
            arp_probed: std::collections::HashSet::new(),
            pending_minimize: None,
            remote_cursor_tex: None,
            last_chrome_sync: Instant::now() - Duration::from_secs(1),
        }
    }

    /// The tray's state, from what the window shows now.
    fn tray_state(&self, ctx: &egui::Context) -> tray::State {
        let mut hosts: Vec<(String, String)> = self.hosts.iter().map(|h| (h.mac_id.clone(), h.name.clone())).collect();
        for f in self.browser.found.lock().unwrap().iter() {
            if self.saved_for(f).is_none() {
                hosts.push((format!("found:{}", f.fullname), format!("{} (pair)", f.name)));
            }
        }
        let mut st = tray::State { hosts, ..Default::default() };
        match &self.screen {
            Screen::Stream(live, _) => {
                let s = live.settings.as_ref().map(|v| &v["settings"]);
                st.status = format!("Connected to {}", live.mac_name);
                st.connected = true;
                st.bitrate = s.and_then(|s| s["bitrate"].as_i64());
                st.fps120 = live.fps == 120;
                st.fit = live.settings.as_ref().filter(|v| v["virtualDisplayAvailable"] == true)
                    .map(|v| v["settings"]["virtualDisplay"] == true);
                st.fullscreen = live.fullscreen;
                // Only sill-linux makes a virtual screen with exact pixels; Sill on a Mac does not.
                st.match_screen = live.settings.as_ref().filter(|v| v["pixelMatch"] == true)
                    .map(|_| live.match_screen);
            }
            Screen::Connecting(t) => st.status = format!("Connecting to {}…", t.name),
            Screen::Pairing { target, .. } => st.status = format!("Pairing with {}", target.name),
            Screen::Home { .. } => st.status = "Not connected".into(),
        }
        let _ = ctx;
        st
    }

    /// What the tray asked for.
    fn tray_command(&mut self, ctx: &egui::Context, cmd: &str) {
        if cmd == "quit" {
            self.quitting = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if let Some(id) = cmd.strip_prefix("connect:") {
            tray::show_window(ctx);
            let target = if let Some(full) = id.strip_prefix("found:") {
                self.browser.found.lock().unwrap().iter().find(|f| f.fullname == full).and_then(|f| {
                    f.address().map(|addr| Target { name: f.name.clone(), addr, saved: None,
                                                    pairing_required: f.pairing_required() })
                })
            } else {
                let saved = self.hosts.iter().find(|h| h.mac_id == id).cloned();
                saved.and_then(|h| {
                    let found = self.browser.found.lock().unwrap().iter()
                        .find(|f| self.saved_for(f).is_some_and(|s| s.mac_id == h.mac_id)).and_then(|f| f.address());
                    found.or(h.last_address.clone()).map(|addr| Target { name: h.name.clone(), addr, saved: Some(h),
                                                                          pairing_required: true })
                })
            };
            if let Some(t) = target {
                if let Screen::Stream(live, _) = &self.screen {
                    live.session.stop();
                }
                self.connect(t);
            }
            return;
        }
        let Screen::Stream(live, _) = &mut self.screen else { return };
        match cmd {
            "disconnect" => {
                live.session.stop();
                if live.fullscreen {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
                self.screen = Screen::Home { status: String::new() };
            }
            "match" => {
                toggle_match(ctx, live);
                tray::show_window(ctx);
            }
            "fullscreen" => {
                if live.match_screen {
                    toggle_match(ctx, live);
                    return;
                }
                live.fullscreen = !live.fullscreen;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(live.fullscreen));
                tray::show_window(ctx);
            }
            "fps120" => {
                live.fps = if live.fps == 120 { 60 } else { 120 };
                let max = live.settings.as_ref().and_then(|v| v["settings"]["maxFPS"].as_i64()).unwrap_or(60);
                if live.fps == 120 && max < 120 {
                    setting(live, "maxFPS", json!(120));
                }
                live.sent_viewport = (0.0, 0.0, 0, 0, 0, 0);     // sends the new rate with the next frame
            }
            "fit" => {
                let on = live.settings.as_ref().map(|v| v["settings"]["virtualDisplay"] == true).unwrap_or(false);
                setting(live, "virtualDisplay", json!(!on));
            }
            other => {
                if let Some(b) = other.strip_prefix("bitrate:").and_then(|b| b.parse::<i64>().ok()) {
                    setting(live, "bitrate", json!(b));
                }
            }
        }
    }

    /// "Forget" for a paired computer: a second click confirms, then its key and address go.
    fn forget_button(&mut self, ui: &mut egui::Ui, mac_id: &str) {
        if self.forget_confirm.as_deref() == Some(mac_id) {
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Forget it").color(Color32::from_rgb(220, 80, 80))).clicked() {
                    self.hosts.retain(|h| h.mac_id != mac_id);
                    identity::save_hosts(&self.hosts);
                    self.forget_confirm = None;
                }
                if ui.button("Keep").clicked() {
                    self.forget_confirm = None;
                }
            });
        } else if ui.button("Forget…").on_hover_text("Remove this computer from the list. To use it again, pair again.").clicked() {
            self.forget_confirm = Some(mac_id.to_string());
        }
    }

    /// The paired computers: (id, name, on the network now, key).
    fn machines(&self) -> Vec<(String, String, bool, Option<[u8; 32]>)> {
        let found = self.browser.found.lock().unwrap().clone();
        let online: Vec<String> = found.iter().filter_map(|f| self.saved_for(f)).map(|h| h.mac_id).collect();
        let mut v: Vec<_> = self.hosts.iter()
            .map(|h| (h.mac_id.clone(), h.name.clone(), online.contains(&h.mac_id), h.fp())).collect();
        v.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
        v
    }

    fn saved_for(&self, f: &Found) -> Option<SavedHost> {
        self.hosts.iter()
            .find(|h| f.tag.as_deref().is_some_and(|t| h.matches_tag(t)))
            .or_else(|| self.hosts.iter().find(|h| h.name == f.name))
            .cloned()
    }

    fn connect(&mut self, target: Target) {
        if target.saved.is_none() && target.pairing_required {
            self.start_pairing(target);
            return;
        }
        let pin = target.saved.as_ref().and_then(|s| s.fp());
        let (id, tx, wake) = (self.id.clone(), self.tasks.0.clone(), self.wake.clone());
        let t = target.clone();
        std::thread::spawn(move || {
            let (ev_tx, ev_rx) = channel();
            let (v_tx, v_rx) = channel();
            let shared = Arc::new(Mutex::new(Shared::default()));
            let r = Session::start(&t.addr, &id, pin, ev_tx, v_tx, wake.clone()).map(|session| {
                decode::spawn(v_rx, shared.clone(), wake.clone());
                Box::new(Live {
                    session, events: ev_rx, shared, windows: vec![], active: json!({"none": {}}), mac_name: t.name.clone(), machines: vec![], switch_to: None, note: None, auto_pick: None, listed: false, pan: (0.5, 0.5), files_ok: false,
                    audio_ok: false, audio_on: false, remote_cursor: None,
                    settings: None, rtt: 0.0, sent_viewport: (0.0, 0.0, 0, 0, 0, 0), match_screen: false, sent_mods: Modifiers::NONE,
                    keys_down: vec![], buttons_down: vec![], scroll_open: None, last_pos: (0.5, 0.5), token: 0, fps: 60,
                    cursor_in_video: false, fullscreen: false, os_fullscreen: None,
                    learned_wol_mac: None,
                    bar_hold: None, bar_shown: false, bar_bottom: 0.0, bar_last_y: f32::MAX,
                })
            });
            let _ = tx.send(Task::Connected(r, t));
            wake();
        });
        self.screen = Screen::Connecting(target);
    }

    fn start_pairing(&mut self, target: Target) {
        let (id, tx, wake, addr) = (self.id.clone(), self.tasks.0.clone(), self.wake.clone(), target.addr.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Task::Asked(pairing::ask(&addr, &id)));
            wake();
        });
        self.screen = Screen::Pairing { target, pin: None, code: String::new(),
                                        status: "Asking the computer to show its code…".into(), busy: true };
    }

    fn submit_code(&mut self) {
        if let Screen::Pairing { target, pin, code, status, busy } = &mut self.screen {
            if let Err(e) = pairing::check_code(code) {
                *status = e;
                return;
            }
            *busy = true;
            *status = "Checking the code…".into();
            let (id, tx, wake) = (self.id.clone(), self.tasks.0.clone(), self.wake.clone());
            let (addr, code, pin) = (target.addr.clone(), code.clone(), *pin);
            std::thread::spawn(move || {
                let _ = tx.send(Task::Paired(pairing::pair_with_code(&addr, &id, &code, pin)));
                wake();
            });
        }
    }

    fn handle_tasks(&mut self) {
        while let Ok(t) = self.tasks.1.try_recv() {
            match t {
                Task::Asked(r) => if let Screen::Pairing { pin, status, busy, target, .. } = &mut self.screen {
                    *busy = false;
                    *status = match r {
                        Ok((reason, fp)) => {
                            *pin = Some(fp);
                            match reason.as_str() {
                                "shown" => format!("{} shows a code now. Type it here.", target.name),
                                "openOnMac" => format!("On {}, open the pairing code yourself \
                                    (Mac: Sill menu › Pair iPhone or iPad…; Linux: run  sill-linux pair), then type it here.", target.name),
                                "locked" => format!("Unlock {}, then try again.", target.name),
                                other => format!("The computer said \"{other}\". If it shows a code, type it here."),
                            }
                        }
                        Err(e) => format!("Could not reach the computer: {e}"),
                    };
                },
                Task::Paired(r) => match r {
                    Ok(host) => {
                        let target = if let Screen::Pairing { target, .. } = &self.screen { target.clone() } else { continue };
                        self.hosts.retain(|h| h.mac_id != host.mac_id);
                        self.hosts.push(host.clone());
                        identity::save_hosts(&self.hosts);
                        self.connect(Target { saved: Some(host), ..target });
                    }
                    Err(e) => if let Screen::Pairing { status, busy, .. } = &mut self.screen {
                        *busy = false;
                        *status = e;
                    },
                },
                Task::Connected(r, target) => match r {
                    Ok(live) => {
                        if let Some(saved) = &target.saved {
                            let (changed, need_mac) = if let Some(h) = self.hosts.iter_mut().find(|h| h.mac_id == saved.mac_id) {
                                h.last_address = Some(target.addr.clone());
                                (true, h.wol_mac.is_none())
                            } else {
                                (false, false)
                            };
                            if changed {
                                identity::save_hosts(&self.hosts);
                            }
                            if need_mac {
                                let (mac_id, peer, tx, wake) = (
                                    saved.mac_id.clone(),
                                    live.session.peer_addr.clone(),
                                    self.tasks.0.clone(),
                                    self.wake.clone(),
                                );
                                std::thread::spawn(move || {
                                    if let Some(mac) = wol::lookup_arp_mac(&peer) {
                                        let _ = tx.send(Task::LearnedMac(mac_id, mac));
                                        wake();
                                    }
                                });
                            }
                        }
                        self.screen = Screen::Stream(live, target);
                    }
                    Err(e) => {
                        if e.contains("pair again") {
                            self.start_pairing(Target { saved: None, ..target });
                        } else {
                            self.screen = Screen::Home { status: format!("{}: {e}", target.name) };
                        }
                    }
                },
                Task::LearnedMac(mac_id, wol_mac) => {
                    self.save_wol_mac(&mac_id, &wol_mac, false);
                }
                Task::WakeProbe(mac_id, reachable) => {
                    if let Some(w) = &mut self.waking {
                        if w.host.mac_id == mac_id {
                            w.probing = false;
                            if reachable {
                                if let Some(addr) = w.host.last_address.clone() {
                                    let host = w.host.clone();
                                    self.waking = None;
                                    self.wol_notice = None;
                                    self.connect(Target {
                                        name: host.name.clone(),
                                        addr,
                                        saved: Some(host),
                                        pairing_required: true,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn save_wol_mac(&mut self, mac_id: &str, wol_mac: &str, overwrite: bool) {
        let mut saved_name = None;
        if let Some(h) = self.hosts.iter_mut().find(|h| h.mac_id == mac_id) {
            if (overwrite || h.wol_mac.is_none()) && h.wol_mac.as_deref() != Some(wol_mac) {
                h.wol_mac = Some(wol_mac.to_string());
                saved_name = Some(h.name.clone());
            }
        }
        if let Some(name) = saved_name {
            identity::save_hosts(&self.hosts);
            log::info!("saved Wake-on-LAN MAC {wol_mac} for {name}");
        }
    }

    fn start_wake(&mut self, host: &SavedHost, mac: &str, auto_connect: bool) {
        match wol::send_wake(mac, host.last_address.as_deref()) {
            Ok(canon) => {
                if auto_connect {
                    self.waking = Some(WakeWatch {
                        host: host.clone(),
                        started: Instant::now(),
                        last_probe: Instant::now(),
                        probing: false,
                        resent_count: 0,
                    });
                    self.wol_notice = None;
                } else {
                    self.wol_notice = Some((
                        format!("Sent Wake-on-LAN to {} ({canon}).", host.name),
                        false,
                        Instant::now(),
                    ));
                }
            }
            Err(e) => {
                self.wol_notice = Some((format!("{}: {e}", host.name), true, Instant::now()));
            }
        }
    }

    fn wake_button(&mut self, ui: &mut egui::Ui, host: &SavedHost, online: bool, live_addr: Option<&str>) {
        let tip = match &host.wol_mac {
            Some(m) if !online => format!("Send Wake-on-LAN to {m} and connect automatically once awake.\nRight-click to edit MAC address."),
            Some(m) => format!("Send Wake-on-LAN to {m}\nRight-click to edit MAC address."),
            None => "Look up this computer's MAC address in the ARP cache (or enter it) and send a Wake-on-LAN packet.".into(),
        };
        let label = if !online { "Wake & Connect" } else { "Wake on LAN" };
        let resp = ui.button(label).on_hover_text(tip);
        if resp.secondary_clicked() {
            self.wol_edit = Some((
                host.mac_id.clone(),
                host.name.clone(),
                host.wol_mac.clone().unwrap_or_default(),
            ));
        } else if resp.clicked() {
            if let Some(mac) = host.wol_mac.clone() {
                self.start_wake(host, &mac, !online);
            } else if let Some(mac) = live_addr
                .or(host.last_address.as_deref())
                .and_then(wol::lookup_arp_mac)
            {
                self.save_wol_mac(&host.mac_id, &mac, false);
                let mut updated = host.clone();
                updated.wol_mac = Some(mac.clone());
                self.start_wake(&updated, &mac, !online);
            } else {
                self.wol_edit = Some((host.mac_id.clone(), host.name.clone(), String::new()));
            }
        }
    }

    fn poll_waking(&mut self) -> Option<Target> {
        let Some(w) = &mut self.waking else { return None };
        let elapsed = w.started.elapsed();
        if elapsed >= Duration::from_secs(60) {
            let name = w.host.name.clone();
            self.waking = None;
            self.wol_notice = Some((
                format!("{name} did not come online within 60 s."),
                true,
                Instant::now(),
            ));
            return None;
        }
        // 1. Check Bonjour first: connect immediately the instant _sill._tcp appears.
        let found = self.browser.found.lock().unwrap().clone();
        for f in &found {
            let matched = f.tag.as_deref().is_some_and(|t| w.host.matches_tag(t)) || f.name == w.host.name;
            if matched {
                if let Some(addr) = f.address() {
                    let host = w.host.clone();
                    self.waking = None;
                    return Some(Target {
                        name: f.name.clone(),
                        addr,
                        saved: Some(host),
                        pairing_required: f.pairing_required(),
                    });
                }
            }
        }
        // 2. Resend WoL magic packet at 10 s and 25 s in case an earlier UDP broadcast dropped.
        if (w.resent_count == 0 && elapsed >= Duration::from_secs(10))
            || (w.resent_count == 1 && elapsed >= Duration::from_secs(25))
        {
            w.resent_count += 1;
            if let Some(mac) = &w.host.wol_mac {
                let _ = wol::send_wake(mac, w.host.last_address.as_deref());
            }
        }
        // 3. Probe last_address every 3 s over TCP (catches hosts before mDNS refreshes or over Tailscale).
        if !w.probing && w.last_probe.elapsed() >= Duration::from_secs(3) {
            if let Some(addr) = w.host.last_address.clone() {
                w.last_probe = Instant::now();
                w.probing = true;
                let (mac_id, tx, wake) = (w.host.mac_id.clone(), self.tasks.0.clone(), self.wake.clone());
                std::thread::spawn(move || {
                    use std::net::{TcpStream, ToSocketAddrs};
                    let ok = addr
                        .to_socket_addrs()
                        .ok()
                        .and_then(|mut it| it.next())
                        .is_some_and(|sa| TcpStream::connect_timeout(&sa, Duration::from_secs(1)).is_ok());
                    let _ = tx.send(Task::WakeProbe(mac_id, ok));
                    wake();
                });
            }
        }
        None
    }

    fn home(&mut self, ui: &mut egui::Ui, status: &str) -> Option<Target> {
        let mut pick = None;
        ui.add_space(16.0);
        ui.heading("Sill Viewer");
        ui.label(RichText::new("An unofficial companion to Sill (getsill.app). Not made by the Sill team.").weak().small());
        ui.label("Computers that run a Sill host on this network:");
        ui.add_space(8.0);
        let found = self.browser.found.lock().unwrap().clone();
        let mut shown = Vec::new();
        egui::Grid::new("hosts").num_columns(4).spacing([16.0, 10.0]).striped(true).show(ui, |ui| {
            for f in &found {
                let saved = self.saved_for(f);
                let f_addr = f.address();
                if let Some(s) = &saved {
                    shown.push(s.mac_id.clone());
                    if s.wol_mac.is_none() && self.arp_probed.insert(s.mac_id.clone()) {
                        if let Some(addr) = f_addr.clone().or_else(|| s.last_address.clone()) {
                            let (mac_id, tx, wake) = (s.mac_id.clone(), self.tasks.0.clone(), self.wake.clone());
                            std::thread::spawn(move || {
                                if let Some(mac) = wol::lookup_arp_mac(&addr) {
                                    let _ = tx.send(Task::LearnedMac(mac_id, mac));
                                    wake();
                                }
                            });
                        }
                    }
                }
                let display_name = saved.as_ref().map(|s| s.name.as_str()).unwrap_or(&f.name);
                ui.label(RichText::new(display_name).strong());
                ui.label(match (&saved, f.door.as_deref()) {
                    (Some(_), _) => "Paired",
                    (None, None) => "Needs a newer Sill",
                    (None, Some("0")) => "Open",
                    _ => "Not paired",
                });
                let enabled = f.door.is_some() && f_addr.is_some();
                ui.horizontal(|ui| {
                    if ui.add_enabled(enabled, egui::Button::new(if saved.is_some() { "Connect" } else { "Pair…" })).clicked() {
                        pick = Some(Target { name: display_name.to_string(), addr: f_addr.clone().unwrap(), saved: saved.clone(),
                                             pairing_required: f.pairing_required() });
                    }
                    if let Some(s) = &saved {
                        self.wake_button(ui, s, true, f_addr.as_deref());
                    }
                });
                match &saved {
                    Some(s) => self.forget_button(ui, &s.mac_id),
                    None => { ui.label(""); }
                }
                ui.end_row();
            }
            let hosts = self.hosts.clone();
            for h in hosts.iter().filter(|h| !shown.contains(&h.mac_id)) {
                ui.label(RichText::new(&h.name).strong());
                ui.label("Paired, not seen now");
                ui.horizontal(|ui| {
                    if let Some(addr) = &h.last_address {
                        if ui.button("Connect").clicked() {
                            pick = Some(Target { name: h.name.clone(), addr: addr.clone(), saved: Some(h.clone()),
                                                 pairing_required: true });
                        }
                    }
                    self.wake_button(ui, h, false, None);
                });
                self.forget_button(ui, &h.mac_id);
                ui.end_row();
            }
        });
        if let Some((mac_id, host_name, mut mac_input)) = self.wol_edit.take() {
            ui.add_space(10.0);
            let mut keep = true;
            let mut do_save = false;
            ui.horizontal(|ui| {
                ui.label(format!("MAC address for {host_name}:"));
                let r = ui.add(
                    egui::TextEdit::singleline(&mut mac_input)
                        .hint_text("AA:BB:CC:DD:EE:FF")
                        .font(egui::TextStyle::Monospace)
                        .desired_width(170.0),
                );
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    do_save = true;
                }
                if ui.button("Save & Wake").clicked() {
                    do_save = true;
                }
                if ui.button("Cancel").clicked() {
                    keep = false;
                }
            });
            if do_save {
                match wol::normalize_mac(&mac_input) {
                    Ok(canon) => {
                        self.save_wol_mac(&mac_id, &canon, true);
                        let is_online = shown.contains(&mac_id);
                        if let Some(host) = self.hosts.iter().find(|h| h.mac_id == mac_id).cloned() {
                            self.start_wake(&host, &canon, !is_online);
                            keep = false;
                        }
                    }
                    Err(e) => {
                        self.wol_notice = Some((e, true, Instant::now()));
                    }
                }
            }
            if keep {
                self.wol_edit = Some((mac_id, host_name, mac_input));
            }
        }
        if let Some((wake_name, left)) = self
            .waking
            .as_ref()
            .map(|w| (w.host.name.clone(), 60u64.saturating_sub(w.started.elapsed().as_secs())))
        {
            let mut cancel_wake = false;
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.colored_label(
                    Color32::LIGHT_GREEN,
                    format!("Waking {wake_name}… will connect automatically ({left} s)"),
                );
                if ui.button("Cancel").clicked() {
                    cancel_wake = true;
                }
            });
            if cancel_wake {
                self.waking = None;
            }
        }
        if self.wol_notice.as_ref().is_some_and(|(_, _, t)| t.elapsed() >= Duration::from_secs(12)) {
            self.wol_notice = None;
        }
        if let Some((msg, is_err, _)) = &self.wol_notice {
            ui.add_space(8.0);
            let color = if *is_err { Color32::LIGHT_RED } else { Color32::LIGHT_GREEN };
            ui.colored_label(color, msg);
        }
        if found.is_empty() && self.hosts.is_empty() {
            ui.label(RichText::new("Looking… (on Linux, the host runs as `sill-linux`)").weak());
        }
        ui.add_space(16.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Or an address:");
            ui.add(egui::TextEdit::singleline(&mut self.manual).hint_text("192.168.1.20:7456").desired_width(220.0));
            if ui.button("Connect").clicked() && !self.manual.trim().is_empty() {
                let addr = self.manual.trim().to_string();
                let addr = if (addr.contains(':') && !addr.starts_with('[') && addr.matches(':').count() == 1) || addr.contains("]:") {
                    addr
                } else if addr.parse::<std::net::Ipv6Addr>().is_ok() {
                    format!("[{addr}]:7456")
                } else {
                    format!("{addr}:7456")
                };
                let saved = self.hosts.iter().find(|h| h.last_address.as_deref() == Some(addr.as_str())).cloned();
                pick = Some(Target { name: addr.clone(), addr, saved, pairing_required: true });
            }
        });
        if !status.is_empty() {
            ui.add_space(8.0);
            ui.colored_label(Color32::LIGHT_RED, status);
        }
        pick
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tasks();
        // Complete a deferred macOS minimize once the window finishes leaving full screen.
        if let Some(since) = self.pending_minimize {
            let os_fs = ctx.input(|i| i.viewport().fullscreen);
            if os_fs == Some(false) {
                self.pending_minimize = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            } else if since.elapsed() > Duration::from_secs(2) {
                self.pending_minimize = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
        // With a tray icon, closing the window hides it; Quit is in the tray's menu.
        if self.tray.is_some() && !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if cfg!(target_os = "macos") {
                let in_fs = ctx.input(|i| i.viewport().fullscreen) == Some(true)
                    || matches!(&self.screen, Screen::Stream(live, _) if live.fullscreen);
                if in_fs {
                    // macOS ignores miniaturize while a window is in native full screen: exit
                    // full screen first (also releasing Match this screen), then minimize.
                    if let Screen::Stream(live, _) = &mut self.screen {
                        if live.match_screen {
                            toggle_match(ctx, live);
                        } else {
                            live.fullscreen = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                        }
                    } else {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    }
                    self.pending_minimize = Some(Instant::now());
                } else {
                    // On a Mac, minimize: a click on the Dock icon brings a minimized window back,
                    // but not a hidden one.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }
        let commands = self.tray.as_ref().map(|t| t.commands()).unwrap_or_default();
        for c in commands {
            self.tray_command(ctx, &c);
        }
        let chrome_due = !matches!(self.screen, Screen::Stream(_, _))
            || self.last_chrome_sync.elapsed() >= Duration::from_millis(500);
        if chrome_due {
            let machines = self.machines();
            if let Screen::Stream(live, _) = &mut self.screen {
                let fp = live.session.host_fp;
                live.machines = machines.into_iter()
                    .map(|(id, name, online, hfp)| (id, name, online, hfp == Some(fp))).collect();
            }
        }
        let screen = std::mem::replace(&mut self.screen, Screen::Home { status: String::new() });
        self.screen = match screen {
            Screen::Home { status } => {
                let mut pick = self.poll_waking();
                egui::CentralPanel::default().show(ctx, |ui| {
                    if let Some(t) = self.home(ui, &status) {
                        pick = Some(t);
                    }
                });
                ctx.request_repaint_after(Duration::from_millis(if self.waking.is_some() { 500 } else { 1000 }));
                match pick {
                    Some(t) => {
                        self.waking = None;
                        self.connect(t);
                        std::mem::replace(&mut self.screen, Screen::Home { status: String::new() })
                    }
                    None => Screen::Home { status },
                }
            }
            Screen::Connecting(t) => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.centered_and_justified(|ui| ui.label(format!("Connecting to {}…", t.name)));
                });
                Screen::Connecting(t)
            }
            Screen::Pairing { target, pin, mut code, status, busy } => {
                let mut submit = false;
                let mut cancel = false;
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.add_space(24.0);
                    ui.heading(format!("Pair with {}", target.name));
                    ui.add_space(8.0);
                    ui.label(&status);
                    ui.add_space(8.0);
                    let r = ui.add_enabled(!busy, egui::TextEdit::singleline(&mut code).hint_text("1234 5678 9012")
                        .font(egui::TextStyle::Monospace).desired_width(200.0));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit = true;
                    }
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy, egui::Button::new("Pair")).clicked() { submit = true; }
                        if ui.button("Cancel").clicked() { cancel = true; }
                    });
                });
                if cancel {
                    Screen::Home { status: String::new() }
                } else {
                    self.screen = Screen::Pairing { target, pin, code, status, busy };
                    if submit && !busy {
                        self.submit_code();
                    }
                    std::mem::replace(&mut self.screen, Screen::Home { status: String::new() })
                }
            }
            Screen::Stream(mut live, target) => match stream(ctx, &mut live, &target, &mut self.remote_cursor_tex) {
                None => Screen::Stream(live, target),
                Some(why) => {
                    live.session.stop();
                    if live.fullscreen {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    }
                    Screen::Home { status: why }
                }
            },
        };
        let learned_wol = if let Screen::Stream(live, target) = &mut self.screen {
            live.learned_wol_mac
                .take()
                .and_then(|mac| target.saved.as_ref().map(|s| (s.mac_id.clone(), mac)))
        } else {
            None
        };
        if let Some((mac_id, mac)) = learned_wol {
            self.save_wol_mac(&mac_id, &mac, false);
        }
        let switch = if let Screen::Stream(live, _) = &mut self.screen { live.switch_to.take() } else { None };
        if let Some(cmd) = switch {
            if let Screen::Stream(live, _) = &mut self.screen {
                if live.match_screen {
                    toggle_match(ctx, live);
                } else if live.fullscreen {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
            }
            self.tray_command(ctx, &cmd);
        }
        #[cfg(target_os = "macos")]
        {
            let hide_chrome = matches!(&self.screen, Screen::Stream(live, _) if live.fullscreen)
                && ctx.input(|i| i.viewport().fullscreen) == Some(true);
            crate::macos::sync_fullscreen_chrome(hide_chrome);
        }
        if chrome_due {
            if self.tray.is_some() {
                let st = self.tray_state(ctx);
                if let Some(t) = self.tray.as_mut() {
                    t.update(st);
                }
            }
            self.last_chrome_sync = Instant::now();
        }
    }
}

/// "Match this screen": on, the host shows its desktop on a virtual screen with exactly this
/// monitor's pixels, and this window goes full screen, so one remote pixel is one screen pixel.
fn toggle_match(ctx: &egui::Context, live: &mut Live) {
    live.match_screen = !live.match_screen;
    let vd = live.settings.as_ref().map(|v| v["settings"]["virtualDisplay"] == true).unwrap_or(false);
    if live.match_screen != vd {
        setting(live, "virtualDisplay", json!(live.match_screen));
    }
    if live.fullscreen != live.match_screen {
        live.fullscreen = live.match_screen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(live.fullscreen));
    }
    live.sent_viewport = (0.0, 0.0, 0, 0, 0, 0);
}

fn setting(live: &mut Live, field: &str, value: Value) {
    live.token += 1;
    let mut m = serde_json::Map::new();
    m.insert("token".into(), json!(live.token));
    m.insert(field.into(), value);
    live.session.send(wire::CHANGE_SETTINGS, &Value::Object(m));
}

/// The stream screen. Returns Some(reason) when the session should end.
fn stream(ctx: &egui::Context, live: &mut Live, target: &Target, cursor_tex: &mut Option<egui::TextureHandle>) -> Option<String> {
    let mut latest_cursor = None;
    while let Ok(ev) = live.events.try_recv() {
        match ev {
            Event::WindowList(v) => {
                live.windows = v["windows"].as_array().cloned().unwrap_or_default();
                live.files_ok = v["files"].as_i64().unwrap_or(0) >= 1;
                let audio_now = v["audio"].as_i64().unwrap_or(0) >= 1;
                if audio_now && !live.audio_ok {
                    live.audio_ok = true;
                    live.audio_on = live.session.set_audio(true);
                }
                // The host draws its cursor into the video only when it says so; otherwise this
                // window's own cursor is the one to see, and it is exactly where the input goes.
                live.cursor_in_video = v["cursorInVideo"] == true;
                live.mac_name = v["macName"].as_str().unwrap_or(&target.name).to_string();
                if let Some(mac) = v["wolMac"].as_str().and_then(|s| wol::normalize_mac(s).ok()) {
                    live.learned_wol_mac = Some(mac);
                }
                live.active = v["active"].clone();
                live.listed = true;
                if live.active.get("none").is_none() {
                    live.auto_pick = None;
                }
            }
            Event::HostSettings(v) => live.settings = Some(v),
            Event::Note(t) => live.note = Some((t, Instant::now())),
            Event::CursorShape(cs) => {
                latest_cursor = Some(cs);
            }
            Event::Rtt(ms) => live.rtt = if live.rtt == 0.0 { ms } else { live.rtt * 0.8 + ms * 0.2 },
            Event::Goodbye(v) => {
                return Some(v["message"].as_str().map(String::from)
                    .unwrap_or_else(|| format!("{} ended the session ({}).", live.mac_name, v["reason"].as_str().unwrap_or("?"))));
            }
            Event::Ended(why) => return Some(format!("{}: {why}", live.mac_name)),
        }
    }
    if let Some(cs) = latest_cursor {
        let img = egui::ColorImage::from_rgba_unmultiplied([cs.img_w, cs.img_h], &cs.rgba);
        match cursor_tex {
            Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
            None => *cursor_tex = Some(ctx.load_texture("remote-cursor", img, egui::TextureOptions::LINEAR)),
        }
        live.remote_cursor = Some((cs.hot_x, cs.hot_y, cs.width_pt, cs.height_pt));
    }
    // Nothing streams: pick the Desktop, 0.5 s after a failed try, doubling to 8 s. A host that
    // cannot start its desktop answers each pick with "none" at once, so without the pause the two
    // loop as fast as the network allows (seen on a Mac host: 25 failed starts a second).
    if live.listed && live.active.get("none").is_some() {
        let due = match live.auto_pick {
            None => true,
            Some((at, n)) => at.elapsed() >= Duration::from_millis((250u64 << (n + 1).min(5)).min(8000)),
        };
        if due {
            let n = live.auto_pick.map(|(_, n)| n + 1).unwrap_or(0);
            live.auto_pick = Some((Instant::now(), n));
            live.session.select(json!({"desktop": {}}));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
    let mut leave = None;

    // Files dropped on the window go to the host's Downloads folder.
    let (dropped, hovering) = ctx.input(|i| (i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>(),
                                             !i.raw.hovered_files.is_empty()));
    if !dropped.is_empty() {
        if live.files_ok {
            live.session.send_files(dropped);
        } else {
            live.note = Some((format!("{} can't receive files. File transfer works with Linux computers \
                                      that run sill-linux.", live.mac_name), Instant::now()));
        }
    }
    let note = if hovering && !live.files_ok {
        Some(format!("{} can't receive files", live.mac_name))
    } else if hovering {
        Some(format!("Drop to send to {}'s Downloads folder", live.mac_name))
    } else {
        live.note.as_ref().filter(|(_, at)| at.elapsed() < Duration::from_secs(6)).map(|(t, _)| t.clone())
    };
    if let Some(text) = note {
        egui::Area::new(egui::Id::new("note")).anchor(egui::Align2::CENTER_BOTTOM, [0.0, -24.0]).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(RichText::new(text).strong()));
        });
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    live.session.focused.store(ctx.input(|i| i.focused), std::sync::atomic::Ordering::Relaxed);

    // Follow a full screen change made outside the app (the green button on a Mac).
    if let Some(now) = ctx.input(|i| i.viewport().fullscreen) {
        if live.os_fullscreen != Some(now) {
            live.os_fullscreen = Some(now);
            if now != live.fullscreen {
                live.fullscreen = now;
                if !now && live.match_screen {
                    toggle_match(ctx, live);   // leaving full screen also leaves Match this screen
                }
            }
        }
    }

    if !live.fullscreen {
        egui::TopBottomPanel::top("bar").show(ctx, |ui| bar(ctx, ui, live, &mut leave));
    }

    let video_id = egui::CentralPanel::default().frame(egui::Frame::none().fill(Color32::BLACK)).show(ctx, |ui| {
        let avail = ui.available_rect_before_wrap();
        let (vw, vh) = live.shared.lock().unwrap().size;
        // The whole picture's rectangle: fitted, or zoomed (then larger than the window, and panned
        // so the part under the pointer shows: the pointer's place in the window is its place in
        // the picture, so moving across the window reaches every corner of the remote screen).
        let rect = if vw > 0 && vh > 0 {
            let fit = (avail.width() / vw as f32).min(avail.height() / vh as f32);
            let s = if zoom() == 0 { fit } else { zoom() as f32 / 100.0 / ctx.pixels_per_point() };
            let size = Vec2::new(vw as f32 * s, vh as f32 * s);
            if avail.width() > 0.0 && avail.height() > 0.0 {
                if let Some(p) = ctx.input(|i| i.pointer.hover_pos()).filter(|p| avail.contains(*p)) {
                    live.pan = ((p.x - avail.min.x) / avail.width(), (p.y - avail.min.y) / avail.height());
                }
            }
            let x = if size.x <= avail.width() { avail.center().x - size.x / 2.0 } else { avail.min.x - live.pan.0 * (size.x - avail.width()) };
            let y = if size.y <= avail.height() { avail.center().y - size.y / 2.0 } else { avail.min.y - live.pan.1 * (size.y - avail.height()) };
            Rect::from_min_size(Pos2::new(x, y), size)
        } else {
            avail
        };
        let shown = rect.intersect(avail);
        let crop = if rect.width() > 0.0 && rect.height() > 0.0 {
            [(shown.min.x - rect.min.x) / rect.width(), (shown.min.y - rect.min.y) / rect.height(),
             (shown.max.x - rect.min.x) / rect.width(), (shown.max.y - rect.min.y) / rect.height()]
        } else {
            [0.0, 0.0, 1.0, 1.0]
        };
        let resp = ui.allocate_rect(avail, egui::Sense::click_and_drag());
        if vw > 0 && shown.width() > 0.0 && shown.height() > 0.0 {
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(shown, VideoCallback { shared: live.shared.clone(), crop }));
        } else {
            let msg = if crate::decode::HW_HUNG.load(std::sync::atomic::Ordering::Relaxed) {
                "The graphics card's video decoder stopped answering.\nClose Sill Viewer and open it again: it will decode in software."
            } else {
                "Waiting for the picture…"
            };
            ui.painter().text(avail.center(), egui::Align2::CENTER_CENTER, msg,
                              egui::FontId::proportional(18.0), Color32::GRAY);
        }
        // The panel's size, in points, so a virtual screen on the host can match this window.
        // "Match this screen": the whole monitor, in its own pixels, for a virtual screen of
        // exactly that size. Otherwise the panel's size in points.
        let (monitor, ppp) = ctx.input(|i| (i.viewport().monitor_size, i.viewport().native_pixels_per_point));
        let pixels = match (live.match_screen, monitor, ppp) {
            (true, Some(m), Some(p)) => Some(((m.x * p).round() as u32, (m.y * p).round() as u32, p)),
            _ => None,
        };
        let size = if live.match_screen { monitor.unwrap_or(avail.size()) } else { avail.size() };
        let ppp_now = ppp.unwrap_or(1.0);
        let vp = (size.x.round(), size.y.round(), live.fps, pixels.map_or(0, |p| p.0), pixels.map_or(0, |p| p.1),
                  (ppp_now * 100.0).round() as u32);
        if vp != live.sent_viewport && avail.width() > 50.0 {
            live.sent_viewport = vp;
            live.session.viewport(vp.0 as f64, vp.1 as f64, vp.2, pixels, ppp_now);
        }
        handle_input(ctx, live, rect, resp.hovered() || resp.dragged(), &mut leave);
        // Render the host's live cursor shape (Mac & Windows hosts) when the pointer is over the video.
        if !live.cursor_in_video
            && (resp.hovered() || resp.dragged())
            && !(live.fullscreen && live.bar_shown)
            && !ctx.memory(|m| m.any_popup_open())
        {
            if let (Some(tex), Some((hx, hy, cw, ch)), Some(pos)) =
                (cursor_tex.as_ref(), live.remote_cursor, ctx.input(|i| i.pointer.hover_pos()))
            {
                if shown.contains(pos) {
                    ctx.set_cursor_icon(egui::CursorIcon::None);
                    let cr = Rect::from_min_size(Pos2::new(pos.x - hx, pos.y - hy), Vec2::new(cw, ch));
                    ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("remote-cursor")))
                        .image(tex.id(), cr, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                }
            }
        }
        resp.id
    }).inner;

    // Full screen hides the bar. Holding the pointer at the top edge brings it back over the
    // picture, as in the Mac's Screen Sharing; it goes away when the pointer leaves it. Over the
    // picture, not above it: a smaller picture would resize a host's virtual screen.
    if live.fullscreen && fullscreen_bar_wanted(ctx, live) {
        // On a Mac the same edge slides down the menu bar and the title bar: sit flush below them.
        #[cfg(target_os = "macos")]
        let top = crate::macos::fullscreen_bar_top();
        #[cfg(not(target_os = "macos"))]
        let top = MAC_MENU_BAR;
        let width = ctx.screen_rect().width();
        let r = egui::Area::new(egui::Id::new("fullscreen-bar"))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(0.0, top))
            .show(ctx, |ui| {
                egui::Frame::side_top_panel(ui.style()).show(ui, |ui| {
                    ui.set_width(width - 16.0);
                    bar(ctx, ui, live, &mut leave);
                });
            });
        live.bar_bottom = r.response.rect.bottom();
    }

    // Keep keyboard focus locked to the remote screen whenever no toolbar menu is open, so Tab,
    // arrows, Escape, Space and Enter go to the remote machine instead of cycling/clicking the bar.
    if !ctx.memory(|m| m.any_popup_open()) {
        ctx.memory_mut(|m| {
            m.request_focus(video_id);
            m.set_focus_lock_filter(
                video_id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }

    if live.scroll_open.is_some_and(|t| t.elapsed() > Duration::from_millis(150)) {
        live.scroll_open = None;
        live.session.input(input::scroll_phase("ended", live.last_pos.0, live.last_pos.1));
    }
    leave.map(|s| if s.is_empty() { String::new() } else { s })
}

/// The stream's controls: computer, source, quality, zoom and the rest.
fn bar(ctx: &egui::Context, ui: &mut egui::Ui, live: &mut Live, leave: &mut Option<String>) {
    ui.horizontal(|ui| {
        // The computer: a menu of the paired ones, to switch quickly.
        egui::ComboBox::from_id_salt("machine")
            .selected_text(RichText::new(&live.mac_name).strong())
            .show_ui(ui, |ui| {
                for (id, name, online, this) in live.machines.clone() {
                    let label = if this || online { RichText::new(&name) } else { RichText::new(format!("{name} (not found)")).weak() };
                    if ui.selectable_label(this, label).clicked() && !this {
                        live.switch_to = Some(format!("connect:{id}"));
                    }
                }
            });
        let cur = if live.active.get("desktop").is_some() { "Desktop".to_string() } else {
            let id = live.active["window"]["_0"].as_u64();
            live.windows.iter().find(|w| w["id"].as_u64() == id)
                .map(|w| w["title"].as_str().unwrap_or("Window").to_string()).unwrap_or("—".into())
        };
        egui::ComboBox::from_id_salt("source").selected_text(cur).width(200.0).show_ui(ui, |ui| {
            if ui.selectable_label(live.active.get("desktop").is_some(), "Desktop").clicked() {
                live.session.select(json!({"desktop": {}}));
            }
            for w in live.windows.clone() {
                let id = w["id"].as_u64().unwrap_or(0);
                let label = format!("{} — {}", w["appName"].as_str().unwrap_or(""), w["title"].as_str().unwrap_or(""));
                if ui.selectable_label(live.active["window"]["_0"].as_u64() == Some(id), label).clicked() {
                    live.session.select(json!({"window": {"_0": id}}));
                }
            }
        });
        if let Some(st) = live.settings.clone() {
            let s = &st["settings"];
            let bitrate = s["bitrate"].as_i64().unwrap_or(0);
            let name = PRESETS.iter().find(|p| p.0 == bitrate).map(|p| p.1.to_string())
                .unwrap_or(format!("{} Mbps", bitrate / 1_000_000));
            egui::ComboBox::from_id_salt("quality").selected_text(name).show_ui(ui, |ui| {
                for (b, n) in PRESETS {
                    if ui.selectable_label(b == bitrate, format!("{n} — {} Mbps", b / 1_000_000)).clicked() {
                        setting(live, "bitrate", json!(b));
                    }
                }
            });
            let z = zoom();
            egui::ComboBox::from_id_salt("zoom")
                .selected_text(ZOOMS.iter().find(|x| x.0 == z).map_or(format!("{z}%"), |x| x.1.to_string()))
                .width(60.0)
                .show_ui(ui, |ui| {
                    for (v, name) in ZOOMS {
                        if ui.selectable_label(v == z, name).clicked() {
                            set_zoom(v);
                        }
                    }
                })
                .response.on_hover_text("Zoom. 100%: one remote pixel per screen pixel. Above Fit, move the pointer to an edge to see more.");
            let fps120 = live.fps == 120;
            if ui.selectable_label(fps120, "120 fps").clicked() {
                live.fps = if fps120 { 60 } else { 120 };
                if !fps120 && s["maxFPS"].as_i64().unwrap_or(60) < 120 {
                    setting(live, "maxFPS", json!(120));
                }
            }
            if st["virtualDisplayAvailable"] == true {
                if st["pixelMatch"] == true && ui.selectable_label(live.match_screen, "Match this screen")
                    .on_hover_text("Full screen, on a virtual screen with exactly this monitor's resolution").clicked() {
                    toggle_match(ctx, live);
                }
                let vd = s["virtualDisplay"] == true;
                if ui.selectable_label(vd, "Fit screen").on_hover_text("Desktop on a virtual screen sized to this window").clicked() {
                    setting(live, "virtualDisplay", json!(!vd));
                }
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Disconnect").clicked() {
                *leave = Some(String::new());
            }
            if live.audio_ok
                && ui
                    .selectable_label(live.audio_on, if live.audio_on { "Audio" } else { "Muted" })
                    .on_hover_text("Toggle remote system audio")
                    .clicked()
            {
                let want = !live.audio_on;
                live.audio_on = live.session.set_audio(want);
            }
            if live.files_ok && ui.button("Get copied files")
                .on_hover_text(format!("Copy files on {} (Ctrl+C in Files), then click here: they come to your \
                                        Downloads folder. To send files there, drop them on this window.", live.mac_name))
                .clicked() {
                live.session.request_files();
                live.note = Some(("Asking for the copied files…".into(), Instant::now()));
            }
            if live.fullscreen {
                let tip = if cfg!(target_os = "macos") {
                    "Exit full screen (Ctrl+Alt+Shift+F)"
                } else {
                    "Ctrl+Alt+Shift+F leaves full screen"
                };
                if ui.button("Exit full screen").on_hover_text(tip).clicked() {
                    if live.match_screen {
                        toggle_match(ctx, live);
                    } else {
                        live.fullscreen = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    }
                }
            } else if !cfg!(target_os = "macos") && ui.button("Full screen").on_hover_text("Ctrl+Alt+Shift+F leaves it").clicked() {
                live.fullscreen = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            }
            let sh = live.shared.lock().unwrap();
            ui.label(RichText::new(format!("{}×{} · {} · {:.0} ms", sh.size.0, sh.size.1, sh.decoder, live.rtt)).weak());
        });
    });
}

/// Whether the full screen bar shows: after the pointer rests BAR_REVEAL at the top edge, or at
/// once when it leaves the window through the top (on a Mac the menu bar slides down there and
/// takes the pointer, so the window never sees it rest at the edge); and while it stays on the
/// bar, above it, or one of the bar's menus is open.
fn fullscreen_bar_wanted(ctx: &egui::Context, live: &mut Live) -> bool {
    if !ctx.input(|i| i.focused) {
        live.bar_shown = false;
        live.bar_hold = None;
        return false;
    }
    let y = ctx.input(|i| i.pointer.hover_pos()).map(|p| p.y);
    let last_y = live.bar_last_y;
    if let Some(y) = y {
        live.bar_last_y = y;
    }
    if live.bar_shown {
        let menu_open = ctx.memory(|m| m.any_popup_open());
        live.bar_shown = menu_open || y.unwrap_or(last_y) <= live.bar_bottom + 24.0;
        if !live.bar_shown {
            live.bar_hold = None;
        }
    } else if y.is_none() && last_y <= TOP_EXIT {
        #[cfg(target_os = "macos")]
        let os_bar_shown = crate::macos::fullscreen_bar_top() > 0.0;
        #[cfg(not(target_os = "macos"))]
        let os_bar_shown = true;
        if os_bar_shown {
            live.bar_shown = true;
        }
    } else if y.is_some_and(|y| y <= 2.0) {
        let since = *live.bar_hold.get_or_insert_with(Instant::now);
        if since.elapsed() >= BAR_REVEAL {
            live.bar_shown = true;
        } else {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    } else {
        live.bar_hold = None;
    }
    live.bar_shown
}

fn handle_input(ctx: &egui::Context, live: &mut Live, rect: Rect, over: bool, leave: &mut Option<String>) {
    let fallback = live.last_pos;
    let to_frac = |p: Pos2| -> (f64, f64) {
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return fallback;
        }
        (((p.x - rect.min.x) / rect.width()).clamp(0.0, 1.0) as f64, ((p.y - rect.min.y) / rect.height()).clamp(0.0, 1.0) as f64)
    };
    let (events, mods, focused) = ctx.input(|i| (i.events.clone(), i.modifiers, i.focused));
    let popup_open = ctx.memory(|m| m.any_popup_open());
    if !focused || popup_open {
        // Leaving the window or opening a toolbar menu lets go of everything, so no key or button stays down on the host.
        release_all(live);
        return;
    }
    if over && live.cursor_in_video {
        ctx.set_cursor_icon(egui::CursorIcon::None);   // the host draws its own cursor into the video
    }
    // Sync modifiers right before each event using that event's own snapshot of `modifiers`, then
    // sync to the end-of-frame `mods` afterwards. Doing it upfront broke Shift+key typing (like ?)
    // whenever Shift was released (or pressed+released) in the same frame as the key.
    let mut last_was_key_down = false;
    let mut pending_move: Option<(f64, f64)> = None;
    let flush_move = |live: &mut Live, pm: &mut Option<(f64, f64)>| {
        if let Some((x, y)) = pm.take() {
            live.last_pos = (x, y);
            live.session.input(input::pointer("move", x, y));
        }
    };
    for ev in events {
        match ev {
            egui::Event::PointerMoved(p) if over || !live.buttons_down.is_empty() => {
                last_was_key_down = false;
                // Coalesce consecutive pointer moves within one UI frame to avoid flooding TLS.
                pending_move = Some(to_frac(p));
            }
            egui::Event::PointerButton { pos, button, pressed, modifiers } if over || !pressed => {
                last_was_key_down = false;
                pending_move = None;
                let action = match (button, pressed) {
                    (egui::PointerButton::Primary, true) => "leftDown",
                    (egui::PointerButton::Primary, false) => "leftUp",
                    (egui::PointerButton::Secondary, true) => "rightDown",
                    (egui::PointerButton::Secondary, false) => "rightUp",
                    _ => continue,
                };
                let down: &'static str = if action.starts_with("left") { "leftDown" } else { "rightDown" };
                if !pressed && !live.buttons_down.contains(&down) {
                    continue;   // an up whose down was not ours (it started outside the video)
                }
                sync_mods(live, &modifiers);
                live.last_pos = to_frac(pos);
                live.session.input(input::pointer(action, live.last_pos.0, live.last_pos.1));
                if pressed { live.buttons_down.push(down) } else { live.buttons_down.retain(|b| *b != down) }
            }
            egui::Event::MouseWheel { unit, delta, modifiers } if over && rect.width() > 0.0 && rect.height() > 0.0 => {
                last_was_key_down = false;
                flush_move(live, &mut pending_move);
                sync_mods(live, &modifiers);
                let px = match unit {
                    egui::MouseWheelUnit::Point => delta,
                    egui::MouseWheelUnit::Line => delta * 40.0,
                    egui::MouseWheelUnit::Page => delta * rect.height(),
                };
                if live.scroll_open.is_none() {
                    live.session.input(input::scroll_phase("began", live.last_pos.0, live.last_pos.1));
                }
                live.scroll_open = Some(Instant::now());
                live.session.input(input::scroll(live.last_pos.0, live.last_pos.1,
                                                 (px.x / rect.width()) as f64, (px.y / rect.height()) as f64));
            }
            egui::Event::Key { key, physical_key, pressed, repeat: _, modifiers } => {
                flush_move(live, &mut pending_move);
                if pressed && key == egui::Key::F && modifiers.ctrl && modifiers.alt && modifiers.shift {
                    last_was_key_down = true;
                    if live.match_screen {
                        toggle_match(ctx, live);
                    } else {
                        live.fullscreen = !live.fullscreen;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(live.fullscreen));
                    }
                    continue;
                }
                // Numpad '+' maps to physical_key = Some(Key::Plus) with shift = false; sending
                // HID 0x2E without Shift would type '='. Let the companion Event::Text("+") send it.
                if physical_key == Some(egui::Key::Plus) && !modifiers.shift && !modifiers.ctrl && !modifiers.alt && !modifiers.mac_cmd {
                    last_was_key_down = false;
                    continue;
                }
                if let Some(u) = input::hid(physical_key.unwrap_or(key)) {
                    if pressed {
                        last_was_key_down = true;
                        // Filter OS key-repeat by physical HID usage, NOT egui's `repeat` flag.
                        // egui tracks `keys_down` by logical key (e.g. Questionmark on Shift+/ down,
                        // Slash on / up if Shift lifted first), which leaves Questionmark/Colon/Pipe/Plus
                        // stuck in egui's set and marks every future press as `repeat = true`.
                        if live.keys_down.contains(&u) {
                            continue;   // the host's own key repeat runs while the key is down
                        }
                        live.keys_down.push(u);
                    } else {
                        last_was_key_down = false;
                        live.keys_down.retain(|k| *k != u);
                    }
                    sync_mods(live, &modifiers);
                    live.session.input(input::key(u, pressed, &modifiers));
                } else {
                    last_was_key_down = false;
                }
            }
            egui::Event::Text(text) => {
                flush_move(live, &mut pending_move);
                // Forward text events that had no preceding handled Event::Key (e.g. Numpad * / . / +,
                // IntlBackslash, or IME-composed characters).
                if !last_was_key_down && !text.is_empty() {
                    live.session.input(input::text(&text));
                    // Hosts release held modifiers when injecting literal text.
                    live.sent_mods = Modifiers::NONE;
                }
                last_was_key_down = false;
            }
            // The platform turned these shortcuts into clipboard events: send the keys they were.
            egui::Event::Copy => {
                last_was_key_down = false;
                flush_move(live, &mut pending_move);
                sync_mods(live, &mods);
                tap(live, egui::Key::C, &mods);
            }
            egui::Event::Cut => {
                last_was_key_down = false;
                flush_move(live, &mut pending_move);
                sync_mods(live, &mods);
                tap(live, egui::Key::X, &mods);
            }
            egui::Event::Paste(text) => {
                last_was_key_down = false;
                flush_move(live, &mut pending_move);
                sync_mods(live, &mods);
                live.session.offer_clipboard(&text);   // the host gets the newest text before the keys
                tap(live, egui::Key::V, &mods);
            }
            _ => {
                last_was_key_down = false;
            }
        }
    }
    flush_move(live, &mut pending_move);
    sync_mods(live, &mods);
    let _ = leave;
}

fn sync_mods(live: &mut Live, target: &Modifiers) {
    for msg in input::apply_modifiers(&mut live.sent_mods, target) {
        live.session.input(msg);
    }
}

fn tap(live: &Live, key: egui::Key, mods: &Modifiers) {
    if let Some(u) = input::hid(key) {
        live.session.input(input::key(u, true, mods));
        live.session.input(input::key(u, false, mods));
    }
}

fn release_all(live: &mut Live) {
    let none = Modifiers::NONE;
    for u in std::mem::take(&mut live.keys_down) {
        live.session.input(input::key(u, false, &none));
    }
    sync_mods(live, &none);
    for b in std::mem::take(&mut live.buttons_down) {
        live.session.input(input::pointer(&b.replace("Down", "Up"), live.last_pos.0, live.last_pos.1));
    }
}
