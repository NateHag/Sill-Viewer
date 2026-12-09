//! The door: TLS 1.3 server with mutually pinned P-256 keys, one TCP port.
//!
//! ALPN `sill/1` runs a live session; `sill-pair/1` runs a single pairing exchange.
//! Each accepted connection runs on its own reader + writer threads with frame withholding
//! (`MAX_PENDING_FRAMES = 2`) so slow links drop stale deltas and request a fresh keyframe.

use crate::identity::{cert_fingerprint, short_name, Devices, Identity};
use crate::wire::{self, Reader};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, ServerConfig, ServerConnection, SignatureScheme};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MAX_PENDING_FRAMES: usize = 2;
const BULK_LIMIT: usize = 1 << 20;
const STALL_SECONDS: Duration = Duration::from_secs(4);
const STALL_GRACE: Duration = Duration::from_secs(8);
const SILENT_SECONDS: Duration = Duration::from_secs(20);
const TICK_INTERVAL: Duration = Duration::from_millis(30);

/// Accepts any valid self-signed P-256 client certificate (verifying the TLS 1.3 handshake signature).
/// Authorization (paired vs pairing ALPN) is checked immediately after handshake completion.
#[derive(Debug)]
struct P256ClientVerifier {
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for P256ClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        cert_fingerprint(end_entity.as_ref())
            .ok_or_else(|| rustls::Error::General("client key is not P-256".into()))?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 is not Sill".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

pub trait DoorHandler: Send + Sync + 'static {
    fn handle_pairing(&self, req: Option<&Value>, fp: &[u8; 32]) -> Value;
    fn session_started(&self, session: Arc<Session>);
    fn session_ended(&self, session: &Arc<Session>);
    fn on_message(&self, session: &Arc<Session>, kind: u8, ts: f64, payload: &[u8]);
    fn ticking(&self) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutKind {
    Control,
    Frame,
    Bulk,
    Audio,
}

struct OutQueue {
    items: VecDeque<(Vec<u8>, OutKind)>,
    pending_frames: usize,
    pending_audio: usize,
    bulk_bytes: usize,
    waiting_key: bool,
    withheld: u64,
    alive: bool,
    closing_after_flush: bool,
    last_sent: Instant,
    last_progress: Instant,
}

pub struct Session {
    pub id: u64,
    pub fp: [u8; 32],
    pub peer: String,
    pub name: String,
    started: Instant,
    last_heard: Mutex<Instant>,
    out_lock: Mutex<OutQueue>,
    out_cv: Condvar,
    pub viewport: Mutex<Option<Value>>,
    pub fps: AtomicU64,
    pub hello: Mutex<Option<Value>>,
    pub clip_sub: AtomicBool,
    pub audio_enabled: AtomicBool,
    pub stats_logged: Mutex<Option<Instant>>,
    pub incoming_files: Mutex<crate::files::Incoming>,
    sock: TcpStream,
}

impl Session {
    fn new(id: u64, fp: [u8; 32], peer: String, name: String, sock: TcpStream) -> Self {
        let now = Instant::now();
        Self {
            id,
            fp,
            peer,
            name,
            started: now,
            last_heard: Mutex::new(now),
            out_lock: Mutex::new(OutQueue {
                items: VecDeque::new(),
                pending_frames: 0,
                pending_audio: 0,
                bulk_bytes: 0,
                waiting_key: true,
                withheld: 0,
                alive: true,
                closing_after_flush: false,
                last_sent: now,
                last_progress: now,
            }),
            out_cv: Condvar::new(),
            viewport: Mutex::new(None),
            fps: AtomicU64::new(60),
            hello: Mutex::new(None),
            clip_sub: AtomicBool::new(false),
            audio_enabled: AtomicBool::new(false),
            stats_logged: Mutex::new(None),
            incoming_files: Mutex::new(crate::files::Incoming::default()),
            sock,
        }
    }

    pub fn send(&self, data: Vec<u8>) {
        let mut q = self.out_lock.lock().unwrap();
        if !q.alive || q.closing_after_flush {
            return;
        }
        q.items.push_back((data, OutKind::Control));
        self.out_cv.notify_all();
    }

    pub fn send_audio(&self, data: Vec<u8>) {
        if !self.audio_enabled.load(Ordering::Relaxed) {
            return;
        }
        let mut q = self.out_lock.lock().unwrap();
        if !q.alive || q.closing_after_flush || q.pending_audio >= 4 {
            return;
        }
        q.pending_audio += 1;
        q.items.push_back((data, OutKind::Audio));
        self.out_cv.notify_all();
    }

    pub fn send_bulk(&self, data: Vec<u8>) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut q = self.out_lock.lock().unwrap();
        while q.alive && !q.closing_after_flush && q.bulk_bytes > BULK_LIMIT {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_secs(1));
            let (guard, _) = self.out_cv.wait_timeout(q, wait).unwrap();
            q = guard;
        }
        if !q.alive || q.closing_after_flush {
            return false;
        }
        q.bulk_bytes += data.len();
        q.items.push_back((data, OutKind::Bulk));
        self.out_cv.notify_all();
        true
    }

    /// Offer an encoded video access unit. Returns true if the caller should ask the encoder for a keyframe.
    pub fn offer_au(&self, params_msg: Option<&Vec<u8>>, frame_msg: &[u8], key: bool) -> bool {
        let mut q = self.out_lock.lock().unwrap();
        if !q.alive || q.closing_after_flush {
            return false;
        }
        if q.waiting_key && !key {
            q.withheld += 1;
            return true;
        }
        if !key && q.pending_frames >= MAX_PENDING_FRAMES {
            q.waiting_key = true;
            q.withheld += 1;
            return true;
        }
        if key {
            q.waiting_key = false;
            // Drop any unsent older video frames so keyframes never queue behind stale video.
            if q.pending_frames > 0 {
                let before = q.items.len();
                q.items.retain(|(_, kind)| *kind != OutKind::Frame);
                let dropped = before - q.items.len();
                q.pending_frames = q.pending_frames.saturating_sub(dropped);
                q.withheld += dropped as u64;
            }
            if let Some(p) = params_msg {
                q.items.push_back((p.clone(), OutKind::Control));
            }
        }
        q.items.push_back((frame_msg.to_vec(), OutKind::Frame));
        q.pending_frames += 1;
        self.out_cv.notify_all();
        false
    }

    pub fn is_waiting_key(&self) -> bool {
        self.out_lock.lock().unwrap().waiting_key
    }

    pub fn close(&self, goodbye: Option<Value>) {
        let mut q = self.out_lock.lock().unwrap();
        if !q.alive {
            return;
        }
        if let Some(g) = goodbye {
            q.items.push_back((wire::jmsg(wire::GOODBYE, &g), OutKind::Control));
            q.closing_after_flush = true;
        } else {
            q.alive = false;
            let _ = self.sock.shutdown(std::net::Shutdown::Both);
        }
        self.out_cv.notify_all();
    }

    fn kill(&self) {
        let mut q = self.out_lock.lock().unwrap();
        q.alive = false;
        q.items.clear();
        q.bulk_bytes = 0;
        self.out_cv.notify_all();
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }

    pub fn is_alive(&self) -> bool {
        self.out_lock.lock().unwrap().alive
    }
}

pub struct Door {
    pub port: u16,
    listener: TcpListener,
    tls_cfg: Arc<ServerConfig>,
    devices: Arc<Devices>,
    require_pairing: bool,
    pending: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
}

impl Door {
    pub fn bind(
        identity: &Identity,
        port: u16,
        devices: Arc<Devices>,
        require_pairing: bool,
    ) -> Result<Self, String> {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(P256ClientVerifier { provider: provider.clone() });
        let mut cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![CertificateDer::from(identity.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone())),
            )
            .map_err(|e| e.to_string())?;
        cfg.alpn_protocols = vec![wire::SESSION_ALPN.to_vec(), wire::PAIRING_ALPN.to_vec()];
        cfg.send_tls13_tickets = 0;

        // Bind dual-stack or IPv4 fallback.
        let listener = TcpListener::bind(("0.0.0.0", port))
            .map_err(|e| format!("bind port {port}: {e}"))?;
        let actual_port = listener.local_addr().map_err(|e| e.to_string())?.port();

        Ok(Self {
            port: actual_port,
            listener,
            tls_cfg: Arc::new(cfg),
            devices,
            require_pairing,
            pending: Arc::new(AtomicUsize::new(0)),
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    pub fn serve(self, handler: Arc<dyn DoorHandler>) {
        std::thread::Builder::new()
            .name("door".into())
            .spawn(move || {
                for incoming in self.listener.incoming() {
                    let sock = match incoming {
                        Ok(s) => s,
                        Err(e) => {
                            log::error!("accept: {e}");
                            std::thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                    };
                    if self.pending.load(Ordering::Relaxed) >= 8 {
                        drop(sock);
                        continue;
                    }
                    self.pending.fetch_add(1, Ordering::Relaxed);
                    let cfg = self.tls_cfg.clone();
                    let devices = self.devices.clone();
                    let handler = handler.clone();
                    let pending = self.pending.clone();
                    let require_pairing = self.require_pairing;
                    let next_id = self.next_id.clone();
                    let peer = sock
                        .peer_addr()
                        .map(|a: SocketAddr| a.ip().to_string())
                        .unwrap_or_else(|_| "?".into());
                    std::thread::Builder::new()
                        .name(format!("conn {peer}"))
                        .spawn(move || {
                            handle_connection(
                                sock,
                                peer,
                                cfg,
                                devices,
                                require_pairing,
                                handler,
                                pending,
                                next_id,
                            );
                        })
                        .ok();
                }
            })
            .ok();
    }
}

fn handle_connection(
    mut sock: TcpStream,
    peer: String,
    cfg: Arc<ServerConfig>,
    devices: Arc<Devices>,
    require_pairing: bool,
    handler: Arc<dyn DoorHandler>,
    pending: Arc<AtomicUsize>,
    next_id: Arc<AtomicU64>,
) {
    struct PendingGuard(Arc<AtomicUsize>, bool);
    impl Drop for PendingGuard {
        fn drop(&mut self) {
            if !self.1 {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
    let mut guard = PendingGuard(pending, false);

    let _ = sock.set_nodelay(true);
    let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));

    let mut conn = match ServerConnection::new(cfg) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("TLS init ({peer}): {e}");
            return;
        }
    };
    while conn.is_handshaking() {
        if let Err(e) = conn.complete_io(&mut sock) {
            log::info!("handshake with {peer} failed: {e}");
            return;
        }
    }

    let alpn = conn.alpn_protocol().map(|b| b.to_vec());
    let fp = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(|c| cert_fingerprint(c.as_ref()));
    let (Some(alpn), Some(fp)) = (alpn, fp) else {
        return;
    };

    // Release pending slot now that TLS handshake succeeded.
    guard.0.fetch_sub(1, Ordering::Relaxed);
    guard.1 = true;

    if alpn == wire::PAIRING_ALPN {
        run_pairing(conn, sock, fp, &peer, &handler);
        return;
    }

    if alpn != wire::SESSION_ALPN {
        return;
    }

    if require_pairing && !devices.is_paired(&fp) {
        log::info!("refused unpaired device {} from {peer}", short_name(&fp));
        // Close with a clean goodbye/alert so viewer knows to pair again.
        conn.send_close_notify();
        let _ = conn.complete_io(&mut sock);
        return;
    }

    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let name = devices
        .name(&fp)
        .unwrap_or_else(|| format!("device {}", short_name(&fp)));
    devices.seen(&fp);
    run_session(id, conn, sock, fp, peer, name, handler);
}

fn send_tls(conn: &mut ServerConnection, sock: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    let mut rest = data;
    while !rest.is_empty() {
        let n = conn.writer().write(rest)?;
        rest = &rest[n..];
        let mut flushed = false;
        while conn.wants_write() {
            conn.write_tls(sock)?;
            flushed = true;
        }
        if n == 0 && !flushed {
            return Err(std::io::Error::new(ErrorKind::WriteZero, "TLS write zero"));
        }
    }
    while conn.wants_write() {
        conn.write_tls(sock)?;
    }
    Ok(())
}

fn run_pairing(
    mut conn: ServerConnection,
    mut sock: TcpStream,
    fp: [u8; 32],
    peer: &str,
    handler: &Arc<dyn DoorHandler>,
) {
    let mut reader = Reader::new(wire::MAX_PAIRING_PAYLOAD);
    let mut raw = [0u8; 4096];
    let mut plain = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut req_payload = None;

    while req_payload.is_none() && Instant::now() < deadline {
        let n = match sock.read(&mut raw) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        let mut slice = &raw[..n];
        while !slice.is_empty() {
            if conn.read_tls(&mut slice).is_err() || conn.process_new_packets().is_err() {
                return;
            }
            loop {
                match conn.reader().read(&mut plain) {
                    Ok(0) => break,
                    Ok(k) => reader.feed(&plain[..k]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => return,
                }
            }
        }
        while let Ok(Some(m)) = reader.next() {
            if m.kind == wire::PAIR_REQUEST {
                req_payload = Some(m.payload);
                break;
            }
        }
    }

    let Some(payload) = req_payload else { return };
    let req_val = serde_json::from_slice::<Value>(&payload).ok();
    let result = handler.handle_pairing(req_val.as_ref(), &fp);
    log::info!(
        "pairing from {peer} ({}): {}",
        short_name(&fp),
        result["reason"].as_str().unwrap_or("ok")
    );
    let out = wire::jmsg(wire::PAIR_RESULT, &result);
    let _ = send_tls(&mut conn, &mut sock, &out);
    conn.send_close_notify();
    while conn.wants_write() {
        if conn.write_tls(&mut sock).is_err() {
            break;
        }
    }
}

fn run_session(
    id: u64,
    conn: ServerConnection,
    sock: TcpStream,
    fp: [u8; 32],
    peer: String,
    name: String,
    handler: Arc<dyn DoorHandler>,
) {
    let sock_w = match sock.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let sock_close = match sock.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = sock_w.set_write_timeout(Some(Duration::from_secs(5)));

    let session = Arc::new(Session::new(id, fp, peer.clone(), name.clone(), sock_close));
    let conn = Arc::new(Mutex::new(conn));

    log::info!("session started: {} at {} ({})", name, peer, short_name(&fp));
    handler.session_started(session.clone());

    // Writer + timer thread
    let writer_handle = {
        let session = session.clone();
        let conn = conn.clone();
        let handler = handler.clone();
        let mut sock_w = sock_w;
        std::thread::Builder::new()
            .name(format!("write {peer}"))
            .spawn(move || {
                loop {
                    let next_item = {
                        let mut q = session.out_lock.lock().unwrap();
                        if !q.alive {
                            break;
                        }
                        if q.items.is_empty() {
                            if q.closing_after_flush {
                                q.alive = false;
                                break;
                            }
                            let (guard, _) = session.out_cv.wait_timeout(q, TICK_INTERVAL).unwrap();
                            q = guard;
                        }
                        if !q.alive {
                            break;
                        }
                        let now = Instant::now();
                        // Check silent timeout
                        let silent = now.saturating_duration_since(*session.last_heard.lock().unwrap()) > SILENT_SECONDS;
                        if silent {
                            log::info!("{} at {}: nothing heard for {} s", session.name, session.peer, SILENT_SECONDS.as_secs());
                            q.alive = false;
                            break;
                        }
                        // Check stall timeout
                        if q.pending_frames > 0
                            && now.saturating_duration_since(q.last_progress) > STALL_SECONDS
                            && now.saturating_duration_since(session.started) > STALL_GRACE
                        {
                            log::info!("{} at {}: link stalled", session.name, session.peer);
                            q.alive = false;
                            break;
                        }
                        if let Some(item) = q.items.pop_front() {
                            Some(item)
                        } else if now.saturating_duration_since(q.last_sent) >= TICK_INTERVAL
                            && handler.ticking()
                        {
                            Some((wire::pack(wire::TICK, &[], false, None), OutKind::Control))
                        } else {
                            None
                        }
                    };

                    if let Some((data, kind)) = next_item {
                        let len = data.len();
                        let res = {
                            let mut c = conn.lock().unwrap();
                            send_tls(&mut c, &mut sock_w, &data)
                        };
                        if res.is_err() {
                            session.kill();
                            break;
                        }
                        let now = Instant::now();
                        let mut q = session.out_lock.lock().unwrap();
                        q.last_sent = now;
                        q.last_progress = now;
                        match kind {
                            OutKind::Frame => q.pending_frames = q.pending_frames.saturating_sub(1),
                            OutKind::Audio => q.pending_audio = q.pending_audio.saturating_sub(1),
                            OutKind::Bulk => {
                                q.bulk_bytes = q.bulk_bytes.saturating_sub(len);
                                session.out_cv.notify_all();
                            }
                            OutKind::Control => {}
                        }
                    }
                }
                let mut c = conn.lock().unwrap();
                c.send_close_notify();
                while c.wants_write() {
                    if c.write_tls(&mut sock_w).is_err() {
                        break;
                    }
                }
                let _ = sock_w.shutdown(std::net::Shutdown::Both);
            })
            .ok()
    };

    // Reader loop on current thread
    let mut sock_r = sock;
    let mut raw = vec![0u8; 64 * 1024];
    let mut plain = vec![0u8; 64 * 1024];
    let mut reader = Reader::new(wire::MAX_CLIENT_PAYLOAD);

    while session.is_alive() {
        let n = match sock_r.read(&mut raw) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => break,
        };
        *session.last_heard.lock().unwrap() = Instant::now();
        let mut closed = false;
        {
            let mut c = conn.lock().unwrap();
            let mut slice = &raw[..n];
            while !slice.is_empty() {
                if c.read_tls(&mut slice).is_err() || c.process_new_packets().is_err() {
                    closed = true;
                    break;
                }
                loop {
                    match c.reader().read(&mut plain) {
                        Ok(0) => {
                            closed = true;
                            break;
                        }
                        Ok(k) => reader.feed(&plain[..k]),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => {
                            closed = true;
                            break;
                        }
                    }
                }
            }
            while c.wants_write() {
                if c.write_tls(&mut sock_r).is_err() {
                    break;
                }
            }
        }
        loop {
            match reader.next() {
                Ok(Some(m)) => {
                    if m.kind == wire::PING {
                        session.send(wire::pack(wire::PONG, &m.payload, false, Some(m.ts)));
                    } else {
                        handler.on_message(&session, m.kind, m.ts, &m.payload);
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    log::warn!("{} at {}: {e}; closing", session.name, session.peer);
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            break;
        }
    }

    session.kill();
    if let Some(h) = writer_handle {
        let _ = h.join();
    }
    handler.session_ended(&session);
    log::info!("session ended: {} at {}", session.name, session.peer);
}
