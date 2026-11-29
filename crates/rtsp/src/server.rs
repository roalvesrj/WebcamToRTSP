//! Listeners, connection handling, sessions and playback.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, interval, sleep, sleep_until, timeout};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};
use webcam2rtsp_core::StreamToken;
use webcam2rtsp_core::url::token_from_path;
use webrtc_srtp::context::Context as SrtpContext;

use crate::error::RtspError;
use crate::request::{ParseError, Request, read_request_or_keepalive};
use crate::rtp;
use crate::sdp;
use crate::srtp::CryptoOffer;
use crate::stream::{
    AudioFrame, EncodedFrame, PCMU_PAYLOAD_TYPE, PCMU_SAMPLE_RATE, StreamHandle, StreamSpec,
    ViewerGuard,
};
use crate::{rtcp, rtp::interleaved_frame};

/// Maximum number of simultaneous TCP connections across both listeners.
const DEFAULT_MAX_CONNECTIONS: usize = 64;

/// Maximum number of simultaneous connections from a single address.
const MAX_CONNECTIONS_PER_IP: usize = 16;

/// Maximum number of sessions one client may create on a single connection.
const MAX_SESSIONS_PER_CONNECTION: usize = 8;

/// Maximum time a single socket write may take before the client is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a playback task waits for room in the interleaved write queue
/// before giving up on a client that is not reading.
const WRITE_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// RTSP session idle timeout.
const DEFAULT_SESSION_TIMEOUT: Duration = Duration::from_secs(60);

/// Hard limit for a single connection, even if it keeps sending keepalives.
const DEFAULT_MAX_CONNECTION_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// RTCP sender report interval.
const RTCP_INTERVAL: Duration = Duration::from_secs(5);

/// First delay after a failed `accept`; doubled up to [`ACCEPT_BACKOFF_MAX`].
const ACCEPT_BACKOFF_START: Duration = Duration::from_millis(100);

/// Cap for the accept backoff so a broken listener does not spin.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Interleaved reads accepted before the first RTSP request on a connection.
///
/// A playing client sends RTCP-only keepalives for as long as it watches, so
/// this limit applies only before the connection proved it knows a token.
const MAX_EARLY_KEEPALIVES: u32 = 16;

/// Server configuration.
#[derive(Clone)]
pub struct ServerConfig {
    /// Address to bind both listeners to.
    pub bind: IpAddr,
    /// Plain RTSP port. Use 0 for an ephemeral port in tests.
    pub rtsp_port: u16,
    /// Optional RTSPS port and TLS acceptor.
    pub rtsps: Option<(u16, TlsAcceptor)>,
    /// Enable SRTP when the client asks for it over RTSPS.
    pub srtp: bool,
    /// Maximum concurrent connections.
    pub max_connections: usize,
    /// Idle timeout for a connection.
    pub session_timeout: Duration,
    /// Absolute lifetime of a connection, even while keepalives arrive.
    pub max_connection_lifetime: Duration,
    /// Maximum RTP payload size.
    pub max_payload: usize,
}

impl ServerConfig {
    /// Builds a plain-RTSP server configuration.
    #[must_use]
    pub fn new(bind: IpAddr, rtsp_port: u16) -> Self {
        Self {
            bind,
            rtsp_port,
            rtsps: None,
            srtp: false,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            session_timeout: DEFAULT_SESSION_TIMEOUT,
            max_connection_lifetime: DEFAULT_MAX_CONNECTION_LIFETIME,
            max_payload: rtp::DEFAULT_MAX_PAYLOAD,
        }
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind", &self.bind)
            .field("rtsp_port", &self.rtsp_port)
            .field("rtsps_port", &self.rtsps.as_ref().map(|(port, _)| *port))
            .field("srtp", &self.srtp)
            .field("max_connections", &self.max_connections)
            .field("session_timeout", &self.session_timeout)
            .field("max_connection_lifetime", &self.max_connection_lifetime)
            .field("max_payload", &self.max_payload)
            .finish()
    }
}

struct Registry {
    streams: RwLock<Vec<StreamHandle>>,
    srtp: bool,
}

impl Registry {
    fn add(&self, handle: StreamHandle) -> Result<(), RtspError> {
        let token = handle.spec().token;
        let mut streams = self
            .streams
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if streams
            .iter()
            .any(|existing| existing.spec().token == token)
        {
            return Err(RtspError::DuplicateToken);
        }
        streams.push(handle);
        Ok(())
    }

    fn remove(&self, token: &StreamToken) -> bool {
        let mut streams = self
            .streams
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = streams.len();
        streams.retain(|handle| handle.spec().token != *token);
        streams.len() != before
    }

    fn find(&self, candidate: &str) -> Option<StreamHandle> {
        let streams = self
            .streams
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        streams
            .iter()
            .find(|handle| handle.spec().token.verify(candidate))
            .cloned()
    }

    fn list(&self) -> Vec<StreamHandle> {
        self.streams
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

struct Listener {
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
}

/// Per-address connection accounting, shared by both listeners.
struct IpLimiter {
    counts: std::sync::Mutex<HashMap<IpAddr, usize>>,
    max_per_ip: usize,
}

impl IpLimiter {
    fn new(max_per_ip: usize) -> Self {
        Self {
            counts: std::sync::Mutex::new(HashMap::new()),
            max_per_ip: max_per_ip.max(1),
        }
    }

    fn acquire(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        let mut counts = self
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = counts.entry(ip).or_insert(0);
        if *count >= self.max_per_ip {
            return None;
        }
        *count += 1;
        drop(counts);
        Some(IpGuard {
            limiter: Arc::clone(self),
            ip,
        })
    }
}

struct IpGuard {
    limiter: Arc<IpLimiter>,
    ip: IpAddr,
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        let mut counts = self
            .limiter
            .counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

struct RuntimeConfig {
    max_connections: usize,
    session_timeout: Duration,
    max_connection_lifetime: Duration,
    max_payload: usize,
}

/// A bound RTSP/RTSPS server.
pub struct Server {
    registry: Arc<Registry>,
    listeners: std::sync::Mutex<Vec<Listener>>,
    runtime: Arc<RuntimeConfig>,
    rtsp_addr: SocketAddr,
    rtsps_addr: Option<SocketAddr>,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("rtsp_addr", &self.rtsp_addr)
            .field("rtsps_addr", &self.rtsps_addr)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// Binds all configured listeners.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::Io`] when a port cannot be bound.
    pub async fn bind(config: ServerConfig) -> Result<Self, RtspError> {
        let registry = Arc::new(Registry {
            streams: RwLock::new(Vec::new()),
            srtp: config.srtp,
        });
        let runtime = Arc::new(RuntimeConfig {
            max_connections: config.max_connections.clamp(1, Semaphore::MAX_PERMITS),
            session_timeout: config.session_timeout,
            max_connection_lifetime: config.max_connection_lifetime.max(Duration::from_secs(1)),
            max_payload: config.max_payload.clamp(256, rtp::MAX_INTERLEAVED_PAYLOAD),
        });

        let mut listeners = Vec::new();
        let rtsp_listener = TcpListener::bind((config.bind, config.rtsp_port)).await?;
        let rtsp_addr = rtsp_listener.local_addr()?;
        listeners.push(Listener {
            listener: rtsp_listener,
            tls: None,
        });
        let mut rtsps_addr = None;
        if let Some((port, acceptor)) = config.rtsps {
            let listener = TcpListener::bind((config.bind, port)).await?;
            let address = listener.local_addr()?;
            rtsps_addr = Some(address);
            listeners.push(Listener {
                listener,
                tls: Some(acceptor),
            });
        }

        for listener in &listeners {
            if let Ok(address) = listener.listener.local_addr() {
                info!(
                    %address,
                    secure = listener.tls.is_some(),
                    "RTSP listener bound"
                );
            }
        }

        Ok(Self {
            registry,
            listeners: std::sync::Mutex::new(listeners),
            runtime,
            rtsp_addr,
            rtsps_addr,
        })
    }

    /// Actual local address of the plain RTSP listener.
    #[must_use]
    pub fn rtsp_addr(&self) -> SocketAddr {
        self.rtsp_addr
    }

    /// Actual local address of the RTSPS listener, when configured.
    #[must_use]
    pub fn rtsps_addr(&self) -> Option<SocketAddr> {
        self.rtsps_addr
    }

    /// Registers a new camera stream.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::DuplicateToken`] when the token is already in use.
    pub fn add_stream(&self, spec: StreamSpec) -> Result<StreamHandle, RtspError> {
        let handle = StreamHandle::new(spec);
        self.registry.add(handle.clone())?;
        Ok(handle)
    }

    /// Re-registers an existing handle, keeping its broadcast channel and GOP
    /// cache so connected viewers survive a capture restart.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::DuplicateToken`] when the token is already in use.
    pub fn register_stream(&self, handle: &StreamHandle) -> Result<(), RtspError> {
        self.registry.add(handle.clone())
    }

    /// Unregisters a stream. Existing clients keep playing until they
    /// disconnect; new DESCRIBE requests will fail.
    pub fn remove_stream(&self, token: &StreamToken) -> bool {
        self.registry.remove(token)
    }

    /// Lists registered streams.
    #[must_use]
    pub fn streams(&self) -> Vec<StreamHandle> {
        self.registry.list()
    }

    /// Serves until `shutdown` resolves.
    ///
    /// # Errors
    ///
    /// Reserved for accept-loop failures; individual connections never abort
    /// the server.
    pub async fn run<F>(self: Arc<Self>, shutdown: F) -> Result<(), RtspError>
    where
        F: Future<Output = ()> + Send,
    {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let semaphore = Arc::new(Semaphore::new(self.runtime.max_connections));
        let ip_limiter = Arc::new(IpLimiter::new(MAX_CONNECTIONS_PER_IP));
        let mut tasks = Vec::new();

        let listeners = {
            let mut guard = self
                .listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_empty() {
                return Err(RtspError::BadRequest(
                    "server is already running or was never bound".to_owned(),
                ));
            }
            std::mem::take(&mut *guard)
        };

        for listener in listeners {
            let registry = Arc::clone(&self.registry);
            let runtime = Arc::clone(&self.runtime);
            let semaphore = Arc::clone(&semaphore);
            let ip_limiter = Arc::clone(&ip_limiter);
            let shutdown_rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                accept_loop(
                    listener,
                    registry,
                    runtime,
                    semaphore,
                    ip_limiter,
                    shutdown_rx,
                )
                .await;
            }));
        }
        drop(shutdown_rx);

        shutdown.await;
        let _ = shutdown_tx.send(true);
        for task in tasks {
            let _ = task.await;
        }
        Ok(())
    }
}

async fn accept_loop(
    listener: Listener,
    registry: Arc<Registry>,
    runtime: Arc<RuntimeConfig>,
    semaphore: Arc<Semaphore>,
    ip_limiter: Arc<IpLimiter>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = ACCEPT_BACKOFF_START;

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.listener.accept() => {
                let (socket, peer) = match accepted {
                    Ok(value) => {
                        backoff = ACCEPT_BACKOFF_START;
                        value
                    }
                    Err(error) => {
                        // A persistent error (EMFILE, dead listener) must not
                        // turn into a busy loop that floods the log.
                        warn!(%error, "RTSP accept failed; backing off");
                        tokio::select! {
                            _ = sleep(backoff) => {}
                            _ = shutdown.changed() => break,
                        }
                        backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                        continue;
                    }
                };

                if let Err(error) = socket.set_nodelay(true) {
                    debug!(%peer, %error, "could not disable Nagle on the RTSP socket");
                }

                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                    warn!(%peer, "connection limit reached; dropping client");
                    sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let Some(ip_guard) = ip_limiter.acquire(peer.ip()) else {
                    warn!(%peer, "per-address connection limit reached; dropping client");
                    sleep(Duration::from_millis(50)).await;
                    continue;
                };

                let local_ip = socket.local_addr().map_or(
                    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    |address| address.ip(),
                );
                let registry = Arc::clone(&registry);
                let runtime = Arc::clone(&runtime);
                let shutdown = shutdown.clone();
                let tls = listener.tls.clone();

                tokio::spawn(async move {
                    let _permit = permit;
                    let _ip_guard = ip_guard;
                    let result = match tls {
                        Some(acceptor) => {
                            match timeout(Duration::from_secs(10), acceptor.accept(socket)).await {
                                Ok(Ok(stream)) => {
                                    handle_connection(stream, true, peer, local_ip, registry, runtime, shutdown)
                                        .await
                                }
                                Ok(Err(error)) => {
                                    debug!(%peer, %error, "TLS handshake failed");
                                    return;
                                }
                                Err(_) => {
                                    debug!(%peer, "TLS handshake timed out");
                                    return;
                                }
                            }
                        }
                        None => {
                            handle_connection(socket, false, peer, local_ip, registry, runtime, shutdown)
                                .await
                        }
                    };
                    if let Err(error) = result {
                        debug!(%peer, %error, "RTSP connection ended");
                    }
                });
            }
        }
    }
}

async fn handle_connection<S>(
    stream: S,
    secure: bool,
    peer: SocketAddr,
    local_ip: IpAddr,
    registry: Arc<Registry>,
    runtime: Arc<RuntimeConfig>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), RtspError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let (data_tx, data_rx) = mpsc::channel::<Vec<u8>>(256);
    let (response_tx, response_rx) = mpsc::channel::<Vec<u8>>(64);
    let writer = tokio::spawn(writer_task(write_half, response_rx, data_rx));
    let mut reader = BufReader::with_capacity(8 * 1024, read_half);
    let deadline = Instant::now() + runtime.max_connection_lifetime;
    let mut announced = false;
    let mut early_keepalives = 0_u32;
    let mut connection = Connection {
        registry,
        out_tx: data_tx.clone(),
        response_tx: response_tx.clone(),
        peer,
        local_ip,
        secure,
        runtime: Arc::clone(&runtime),
        sessions: HashMap::new(),
        pending_crypto: HashMap::new(),
    };

    loop {
        let request = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            result = timeout(runtime.session_timeout, read_request_or_keepalive(&mut reader)) => {
                match result {
                    Ok(Ok(Some(request))) => request,
                    Ok(Ok(None)) => {
                        // Interleaved RTCP keeps the session alive, but only
                        // after the client sent at least one RTSP request.
                        if !announced {
                            early_keepalives += 1;
                            if early_keepalives > MAX_EARLY_KEEPALIVES {
                                debug!(%peer, "closing keepalive-only connection");
                                break;
                            }
                        }
                        continue;
                    }
                    Ok(Err(ParseError::Closed)) => break,
                    Ok(Err(error)) => {
                        debug!(%peer, %error, "closing malformed RTSP connection");
                        break;
                    }
                    Err(_) => {
                        debug!(%peer, "RTSP connection timed out");
                        break;
                    }
                }
            }
            _ = sleep_until(deadline) => {
                debug!(%peer, "RTSP connection exceeded its maximum lifetime");
                break;
            }
        };

        let method = request.method.clone();
        let response = connection.handle(request).await;
        // Only a successful DESCRIBE proves the peer knows a token. Until then
        // interleaved keepalives are still capped (see MAX_EARLY_KEEPALIVES).
        if method == "DESCRIBE" && response.starts_with(b"RTSP/1.0 200") {
            announced = true;
        }
        if !response.is_empty() {
            let sent = timeout(Duration::from_secs(5), response_tx.send(response)).await;
            if !matches!(sent, Ok(Ok(()))) {
                break;
            }
        }
    }

    connection.close();
    drop(response_tx);
    drop(data_tx);
    let _ = timeout(Duration::from_secs(2), writer).await;
    Ok(())
}

async fn writer_task<W>(
    mut writer: W,
    mut responses: mpsc::Receiver<Vec<u8>>,
    mut data: mpsc::Receiver<Vec<u8>>,
) where
    W: AsyncWrite + Unpin,
{
    let mut responses_open = true;
    let mut data_open = true;

    while responses_open || data_open {
        tokio::select! {
            biased;
            message = responses.recv(), if responses_open => {
                match message {
                    Some(buffer) => {
                        match timeout(WRITE_TIMEOUT, writer.write_all(&buffer)).await {
                            Ok(Ok(())) => {}
                            _ => return,
                        }
                    }
                    None => responses_open = false,
                }
            }
            message = data.recv(), if data_open => {
                match message {
                    Some(buffer) => {
                        match timeout(WRITE_TIMEOUT, writer.write_all(&buffer)).await {
                            Ok(Ok(())) => {}
                            _ => return,
                        }
                    }
                    None => data_open = false,
                }
            }
        }
    }
    let _ = writer.shutdown().await;
}

#[derive(Clone)]
enum Transport {
    Tcp {
        rtp_channel: u8,
        rtcp_channel: u8,
    },
    Udp {
        rtp: Arc<UdpSocket>,
        rtcp: Arc<UdpSocket>,
        rtp_peer: SocketAddr,
        rtcp_peer: SocketAddr,
    },
}

struct SessionState {
    stream: StreamHandle,
    tracks: HashMap<u8, TrackState>,
    viewer: Option<ViewerGuard>,
}

impl SessionState {
    fn stop_all(&mut self) {
        for track in self.tracks.values_mut() {
            track.stop();
        }
    }
}

struct TrackState {
    kind: TrackKind,
    transport: Transport,
    srtp: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    ssrc: u32,
    next_sequence: Arc<AtomicU16>,
    next_timestamp: Arc<AtomicU32>,
    has_played: bool,
    playing: Option<JoinHandle<()>>,
}

impl TrackState {
    fn stop(&mut self) {
        if let Some(task) = self.playing.take() {
            task.abort();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackKind {
    Video,
    Audio,
}

struct Connection {
    registry: Arc<Registry>,
    out_tx: mpsc::Sender<Vec<u8>>,
    response_tx: mpsc::Sender<Vec<u8>>,
    peer: SocketAddr,
    local_ip: IpAddr,
    secure: bool,
    runtime: Arc<RuntimeConfig>,
    sessions: HashMap<String, SessionState>,
    /// SRTP keys advertised by the last DESCRIBE, keyed by `(token, track)`.
    pending_crypto: HashMap<(String, u8), CryptoOffer>,
}

impl Connection {
    async fn handle(&mut self, request: Request) -> Vec<u8> {
        let cseq = request.cseq();
        debug!(
            method = %request.method,
            uri = %redact_uri(&request.uri),
            cseq,
            "RTSP request"
        );

        match request.method.as_str() {
            "OPTIONS" => response(
                200,
                "OK",
                cseq,
                &[(
                    "Public",
                    "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN, GET_PARAMETER, SET_PARAMETER"
                        .to_owned(),
                )],
                None,
            ),
            "DESCRIBE" => self.describe(&request),
            "SETUP" => self.setup(&request).await,
            "PLAY" => self.play(&request).await,
            "PAUSE" => self.simple_session_action(&request, SessionAction::Pause),
            "TEARDOWN" => self.simple_session_action(&request, SessionAction::Teardown),
            "GET_PARAMETER" | "SET_PARAMETER" => response(200, "OK", cseq, &[], None),
            _ => response(
                405,
                "Method Not Allowed",
                cseq,
                &[(
                    "Allow",
                    "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN, GET_PARAMETER, SET_PARAMETER"
                        .to_owned(),
                )],
                None,
            ),
        }
    }

    fn describe(&mut self, request: &Request) -> Vec<u8> {
        let cseq = request.cseq();
        let Some(stream) = self.stream_for(&request.uri) else {
            return not_found(cseq);
        };
        let spec = stream.spec();
        let base = base_url(&request.uri);

        let wants_srtp = self.registry.srtp && self.secure && query_has_srtp(&request.uri);
        let token_key = spec.token.as_str().to_owned();
        // Drop keys from an earlier DESCRIBE before installing new ones.
        self.pending_crypto
            .retain(|(token, _), _| token != &token_key);

        let mut video_crypto = None;
        let mut audio_crypto = None;
        if wants_srtp {
            video_crypto = match CryptoOffer::generate() {
                Ok(offer) => {
                    self.pending_crypto
                        .insert((token_key.clone(), 0), offer.clone());
                    Some(offer)
                }
                Err(error) => {
                    warn!(%error, "could not generate SRTP key for the video track");
                    None
                }
            };
            if spec.audio.is_some() {
                audio_crypto = match CryptoOffer::generate() {
                    Ok(offer) => {
                        self.pending_crypto.insert((token_key, 1), offer.clone());
                        Some(offer)
                    }
                    Err(error) => {
                        warn!(%error, "could not generate SRTP key for the audio track");
                        None
                    }
                };
            }
        }

        let sdp = sdp::build(
            &spec,
            random_u64(),
            &self.local_ip.to_string(),
            video_crypto.as_ref(),
            audio_crypto.as_ref(),
        );
        response(
            200,
            "OK",
            cseq,
            &[
                ("Content-Base", format!("{base}/")),
                ("Content-Type", "application/sdp".to_owned()),
            ],
            Some(sdp),
        )
    }

    async fn setup(&mut self, request: &Request) -> Vec<u8> {
        let cseq = request.cseq();
        let Some(stream) = self.stream_for(&request.uri) else {
            return not_found(cseq);
        };
        let spec = stream.spec();

        let track_id = requested_track(&request.uri);
        let kind = match track_id {
            0 => TrackKind::Video,
            1 if spec.audio.is_some() => TrackKind::Audio,
            _ => return response(404, "Not Found", cseq, &[], None),
        };

        if request.session_id().is_none() && self.sessions.len() >= MAX_SESSIONS_PER_CONNECTION {
            return response(503, "Service Unavailable", cseq, &[], None);
        }

        let Some(transport_header) = request.header("transport") else {
            return response(400, "Bad Request", cseq, &[], None);
        };
        let Some(parsed) = parse_transport(transport_header) else {
            return response(461, "Unsupported Transport", cseq, &[], None);
        };

        let transport = match parsed {
            SetupTransport::Tcp {
                rtp_channel,
                rtcp_channel,
            } => Transport::Tcp {
                rtp_channel,
                rtcp_channel,
            },
            SetupTransport::Udp { client_port } => {
                let bind_address = if self.peer.is_ipv4() {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
                } else {
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
                };
                let rtp = match UdpSocket::bind(bind_address).await {
                    Ok(socket) => Arc::new(socket),
                    Err(error) => {
                        warn!(%error, "could not bind RTP socket");
                        return response(500, "Internal Server Error", cseq, &[], None);
                    }
                };
                let rtcp = match UdpSocket::bind(bind_address).await {
                    Ok(socket) => Arc::new(socket),
                    Err(error) => {
                        warn!(%error, "could not bind RTCP socket");
                        return response(500, "Internal Server Error", cseq, &[], None);
                    }
                };
                Transport::Udp {
                    rtp,
                    rtcp,
                    rtp_peer: SocketAddr::new(self.peer.ip(), client_port.0),
                    rtcp_peer: SocketAddr::new(self.peer.ip(), client_port.1),
                }
            }
        };

        let token = spec.token;
        let crypto = if self.secure && self.registry.srtp {
            self.pending_crypto
                .get(&(token.as_str().to_owned(), track_id))
                .cloned()
        } else {
            None
        };
        let srtp = match crypto {
            Some(offer) => match offer.context() {
                Ok(context) => Some(Arc::new(std::sync::Mutex::new(context))),
                Err(error) => {
                    warn!(%error, "could not initialize SRTP for this track");
                    return response(500, "Internal Server Error", cseq, &[], None);
                }
            },
            None => None,
        };

        let session_id = match request.session_id() {
            Some(id) => {
                if !self.sessions.contains_key(id) {
                    return response(454, "Session Not Found", cseq, &[], None);
                }
                id.to_owned()
            }
            None => random_session_id(),
        };

        if !self.sessions.contains_key(&session_id) {
            self.sessions.insert(
                session_id.clone(),
                SessionState {
                    stream,
                    tracks: HashMap::new(),
                    viewer: None,
                },
            );
        }

        let ssrc = random_u32().max(1);
        let response_header = match &transport {
            Transport::Tcp {
                rtp_channel,
                rtcp_channel,
            } => format!(
                "RTP/AVP/TCP;unicast;interleaved={rtp_channel}-{rtcp_channel};ssrc={ssrc:08X}"
            ),
            Transport::Udp {
                rtp,
                rtcp,
                rtp_peer,
                rtcp_peer,
            } => {
                let rtp_port = rtp.local_addr().map_or(0, |address| address.port());
                let rtcp_port = rtcp.local_addr().map_or(0, |address| address.port());
                format!(
                    "RTP/AVP;unicast;client_port={}-{};server_port={rtp_port}-{rtcp_port};ssrc={ssrc:08X}",
                    rtp_peer.port(),
                    rtcp_peer.port()
                )
            }
        };

        let Some(session) = self.sessions.get_mut(&session_id) else {
            return response(500, "Internal Server Error", cseq, &[], None);
        };
        if session.stream.spec().token != token {
            return response(454, "Session Not Found", cseq, &[], None);
        }
        if let Some(mut previous) = session.tracks.remove(&track_id) {
            previous.stop();
        }
        session.tracks.insert(
            track_id,
            TrackState {
                kind,
                transport,
                srtp,
                ssrc,
                next_sequence: Arc::new(AtomicU16::new(random_u16())),
                next_timestamp: Arc::new(AtomicU32::new(random_u32())),
                has_played: false,
                playing: None,
            },
        );

        response(
            200,
            "OK",
            cseq,
            &[
                ("Session", self.session_header(&session_id)),
                ("Transport", response_header),
            ],
            None,
        )
    }

    async fn play(&mut self, request: &Request) -> Vec<u8> {
        let cseq = request.cseq();
        let Some(session_id) = request.session_id().map(str::to_owned) else {
            return response(454, "Session Not Found", cseq, &[], None);
        };
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return response(454, "Session Not Found", cseq, &[], None);
        };

        session.stop_all();
        if session.tracks.is_empty() {
            return response(455, "Method Not Valid in This State", cseq, &[], None);
        }
        if session.viewer.is_none() {
            session.viewer = Some(ViewerGuard::new(&session.stream));
        }
        session.stream.request_keyframe();
        let stream = session.stream.clone();
        let base = base_url(&request.uri);
        let mut info = Vec::with_capacity(session.tracks.len());
        let mut pending = Vec::with_capacity(session.tracks.len());

        for (track_id, track) in &mut session.tracks {
            let seq_start = track.next_sequence.load(Ordering::Acquire);
            let timestamp_start = if track.has_played {
                // Continue the clock from the last transmitted frame instead
                // of reusing the old seq/timestamp (which would reuse the SRTP
                // keystream and duplicate sequence numbers).
                track.next_timestamp.load(Ordering::Acquire).wrapping_add(1)
            } else {
                track.next_timestamp.load(Ordering::Acquire)
            };
            let use_cache = !track.has_played;
            track.has_played = true;

            info.push(format!(
                "url={base}/trackID={track_id};seq={seq_start};rtptime={timestamp_start}"
            ));
            pending.push((
                *track_id,
                track.kind,
                track.transport.clone(),
                track.srtp.clone(),
                track.ssrc,
                seq_start,
                timestamp_start,
                use_cache,
                Arc::clone(&track.next_sequence),
                Arc::clone(&track.next_timestamp),
            ));
        }

        let answer = response(
            200,
            "OK",
            cseq,
            &[
                ("Session", self.session_header(&session_id)),
                ("RTP-Info", info.join(",")),
            ],
            None,
        );

        // Send the PLAY answer before any RTP packet can be queued for the
        // same TCP connection.
        let sent = timeout(Duration::from_secs(5), self.response_tx.send(answer)).await;
        if !matches!(sent, Ok(Ok(()))) {
            return Vec::new();
        }

        if let Some(session) = self.sessions.get_mut(&session_id) {
            for (
                track_id,
                kind,
                transport,
                crypto,
                ssrc,
                seq_start,
                timestamp_start,
                use_cache,
                shared_sequence,
                shared_timestamp,
            ) in pending
            {
                let task = match kind {
                    TrackKind::Video => spawn_video_playback(
                        stream.clone(),
                        transport,
                        crypto,
                        self.out_tx.clone(),
                        ssrc,
                        seq_start,
                        timestamp_start,
                        self.runtime.max_payload,
                        use_cache,
                        shared_sequence,
                        shared_timestamp,
                    ),
                    TrackKind::Audio => spawn_audio_playback(
                        stream.clone(),
                        transport,
                        crypto,
                        self.out_tx.clone(),
                        ssrc,
                        seq_start,
                        timestamp_start,
                        self.runtime.max_payload,
                        use_cache,
                        shared_sequence,
                        shared_timestamp,
                    ),
                };
                if let Some(track) = session.tracks.get_mut(&track_id) {
                    track.playing = Some(task);
                }
            }
        }

        Vec::new()
    }

    fn simple_session_action(&mut self, request: &Request, action: SessionAction) -> Vec<u8> {
        let cseq = request.cseq();
        let Some(session_id) = request.session_id().map(str::to_owned) else {
            return response(454, "Session Not Found", cseq, &[], None);
        };
        let Some(session) = self.sessions.get_mut(&session_id) else {
            return response(454, "Session Not Found", cseq, &[], None);
        };

        session.stop_all();
        if action == SessionAction::Teardown {
            let token = session.stream.spec().token;
            let token = token.as_str().to_owned();
            self.pending_crypto
                .retain(|(pending, _), _| pending != &token);
            self.sessions.remove(&session_id);
            response(200, "OK", cseq, &[], None)
        } else {
            // PAUSE stops the playback tasks; the viewer must stop being
            // counted too, or the dashboard reports a phantom client.
            session.viewer = None;
            response(
                200,
                "OK",
                cseq,
                &[("Session", self.session_header(&session_id))],
                None,
            )
        }
    }

    fn session_header(&self, session_id: &str) -> String {
        format!(
            "{session_id};timeout={}",
            self.runtime.session_timeout.as_secs().max(1)
        )
    }

    fn stream_for(&self, uri: &str) -> Option<StreamHandle> {
        token_from_path(uri).and_then(|token| self.registry.find(token))
    }

    fn close(&mut self) {
        for (_, mut session) in self.sessions.drain() {
            session.stop_all();
        }
        debug!(peer = %self.peer, "RTSP connection closed");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionAction {
    Pause,
    Teardown,
}

#[allow(clippy::too_many_arguments)]
fn spawn_video_playback(
    stream: StreamHandle,
    transport: Transport,
    crypto: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    ssrc: u32,
    seq_start: u16,
    timestamp_start: u32,
    max_payload: usize,
    use_cache: bool,
    shared_sequence: Arc<AtomicU16>,
    shared_timestamp: Arc<AtomicU32>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = playback(
            stream,
            transport,
            crypto,
            out_tx,
            ssrc,
            seq_start,
            timestamp_start,
            max_payload,
            use_cache,
            shared_sequence,
            shared_timestamp,
        )
        .await
        {
            debug!(%error, "playback ended");
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_audio_playback(
    stream: StreamHandle,
    transport: Transport,
    crypto: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    ssrc: u32,
    seq_start: u16,
    timestamp_start: u32,
    max_payload: usize,
    use_cache: bool,
    shared_sequence: Arc<AtomicU16>,
    shared_timestamp: Arc<AtomicU32>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = audio_playback(
            stream,
            transport,
            crypto,
            out_tx,
            ssrc,
            seq_start,
            timestamp_start,
            max_payload,
            use_cache,
            shared_sequence,
            shared_timestamp,
        )
        .await
        {
            debug!(%error, "audio playback ended");
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn playback(
    stream: StreamHandle,
    transport: Transport,
    crypto: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    ssrc: u32,
    seq_start: u16,
    timestamp_start: u32,
    max_payload: usize,
    use_cache: bool,
    shared_sequence: Arc<AtomicU16>,
    shared_timestamp: Arc<AtomicU32>,
) -> Result<(), RtspError> {
    let (mut receiver, cache) = stream.subscribe();
    let mut sender = PacketSender {
        stream: stream.clone(),
        transport,
        srtp: crypto,
        out_tx,
        ssrc,
        sequence: seq_start,
        timestamp_start,
        first_pts: cache.first().map(|frame| frame.pts_micros),
        max_payload,
        last_timestamp: timestamp_start,
        packets: 0,
        octets: 0,
        last_packet_at: Instant::now(),
        shared_sequence,
        shared_timestamp,
    };

    if use_cache {
        for frame in cache {
            if !sender.send(&frame).await {
                return Ok(());
            }
        }
    }

    // Anchor the RTP clock immediately for A/V sync and latency estimation.
    sender.send_report().await;

    let mut ticker = interval(RTCP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;

    loop {
        tokio::select! {
            frame = receiver.recv() => {
                match frame {
                    Ok(frame) => {
                        if !sender.send(&frame).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        sender.request_keyframe();
                        stream.request_keyframe();
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ticker.tick() => {
                sender.send_report().await;
            }
        }
    }

    Ok(())
}

struct PacketSender {
    stream: StreamHandle,
    transport: Transport,
    srtp: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    ssrc: u32,
    sequence: u16,
    timestamp_start: u32,
    first_pts: Option<u64>,
    max_payload: usize,
    last_timestamp: u32,
    packets: u32,
    octets: u32,
    last_packet_at: Instant,
    shared_sequence: Arc<AtomicU16>,
    shared_timestamp: Arc<AtomicU32>,
}

impl PacketSender {
    /// Sends one access unit. Returns `false` when the client can no longer keep
    /// up (or encryption failed) and playback should stop.
    async fn send(&mut self, frame: &EncodedFrame) -> bool {
        let first_pts = *self.first_pts.get_or_insert(frame.pts_micros);
        let delta = frame.pts_micros.saturating_sub(first_pts);
        let timestamp = self
            .timestamp_start
            .wrapping_add((delta.saturating_mul(9) / 100) as u32);
        self.last_timestamp = timestamp;

        let payloads = rtp::packetize_h264(&frame.data, self.max_payload);
        let last_index = payloads.len().saturating_sub(1);

        for (index, payload) in payloads.iter().enumerate() {
            let packet = rtp::rtp_packet(
                crate::stream::H264_PAYLOAD_TYPE,
                index == last_index,
                self.sequence,
                timestamp,
                self.ssrc,
                payload,
            );
            self.sequence = self.sequence.wrapping_add(1);
            self.shared_sequence.store(self.sequence, Ordering::Release);
            self.shared_timestamp.store(timestamp, Ordering::Release);
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add(payload.len() as u32);

            let packet = match &self.srtp {
                Some(context) => {
                    let mut context = context
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match context.encrypt_rtp(&packet) {
                        Ok(encrypted) => encrypted.to_vec(),
                        Err(error) => {
                            debug!(%error, "SRTP encryption failed");
                            return false;
                        }
                    }
                }
                None => packet,
            };

            if !write_rtp(&self.transport, &self.out_tx, &packet).await {
                return false;
            }
        }
        self.last_packet_at = Instant::now();
        true
    }

    fn request_keyframe(&self) {
        self.stream.request_keyframe();
    }

    async fn send_report(&mut self) {
        let elapsed = self.last_packet_at.elapsed();
        let rtp_timestamp = self
            .last_timestamp
            .wrapping_add((elapsed.as_micros().saturating_mul(9) / 100) as u32);
        let report = rtcp::sender_report(self.ssrc, rtp_timestamp, self.packets, self.octets);
        let report = match &self.srtp {
            Some(context) => {
                let mut context = context
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match context.encrypt_rtcp(&report) {
                    Ok(encrypted) => encrypted.to_vec(),
                    Err(error) => {
                        debug!(%error, "SRTCP encryption failed");
                        return;
                    }
                }
            }
            None => report,
        };

        match &self.transport {
            Transport::Tcp { rtcp_channel, .. } => {
                let _ = self
                    .out_tx
                    .try_send(interleaved_frame(*rtcp_channel, &report));
            }
            Transport::Udp {
                rtcp, rtcp_peer, ..
            } => {
                let _ = rtcp.send_to(&report, *rtcp_peer).await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn audio_playback(
    stream: StreamHandle,
    transport: Transport,
    crypto: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    ssrc: u32,
    seq_start: u16,
    timestamp_start: u32,
    max_payload: usize,
    use_cache: bool,
    shared_sequence: Arc<AtomicU16>,
    shared_timestamp: Arc<AtomicU32>,
) -> Result<(), RtspError> {
    let (mut receiver, cache) = stream.subscribe_audio();
    // At most two packets (40 ms) of pre-roll; replaying a second of speech on
    // every PAUSE/PLAY is worse than a tiny gap.
    let cache_start = if use_cache {
        cache.len().saturating_sub(2)
    } else {
        cache.len()
    };
    let mut sender = AudioSender {
        transport,
        srtp: crypto,
        out_tx,
        ssrc,
        sequence: seq_start,
        timestamp_start,
        first_pts: cache.get(cache_start).map(|frame| frame.pts_micros),
        max_payload,
        last_timestamp: timestamp_start,
        packets: 0,
        octets: 0,
        last_packet_at: Instant::now(),
        shared_sequence,
        shared_timestamp,
    };

    for frame in &cache[cache_start..] {
        if !sender.send(frame).await {
            return Ok(());
        }
    }

    // Immediate SR for clock anchoring.
    sender.send_report().await;

    let mut ticker = interval(RTCP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;

    loop {
        tokio::select! {
            frame = receiver.recv() => {
                match frame {
                    Ok(frame) => {
                        if !sender.send(&frame).await {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ticker.tick() => {
                sender.send_report().await;
            }
        }
    }

    Ok(())
}

struct AudioSender {
    transport: Transport,
    srtp: Option<Arc<std::sync::Mutex<SrtpContext>>>,
    out_tx: mpsc::Sender<Vec<u8>>,
    ssrc: u32,
    sequence: u16,
    timestamp_start: u32,
    first_pts: Option<u64>,
    max_payload: usize,
    last_timestamp: u32,
    packets: u32,
    octets: u32,
    last_packet_at: Instant,
    shared_sequence: Arc<AtomicU16>,
    shared_timestamp: Arc<AtomicU32>,
}

impl AudioSender {
    /// Sends one audio packet batch. Returns `false` when playback must stop.
    async fn send(&mut self, frame: &AudioFrame) -> bool {
        let first_pts = *self.first_pts.get_or_insert(frame.pts_micros);
        let delta = frame.pts_micros.saturating_sub(first_pts);
        let timestamp = self
            .timestamp_start
            .wrapping_add(((u128::from(delta) * u128::from(PCMU_SAMPLE_RATE)) / 1_000_000) as u32);
        self.last_timestamp = timestamp;

        let max_payload = self.max_payload.max(1);
        let mut offset = 0_usize;
        for chunk in frame.data.chunks(max_payload) {
            // PCMU has one byte per sample, so each chunk advances the clock
            // by its length. The marker belongs on the first packet of a
            // talkspurt.
            let packet_timestamp = timestamp.wrapping_add(offset as u32);
            let marker = self.packets == 0 && offset == 0;
            let packet = rtp::rtp_packet(
                PCMU_PAYLOAD_TYPE,
                marker,
                self.sequence,
                packet_timestamp,
                self.ssrc,
                chunk,
            );
            offset = offset.saturating_add(chunk.len());
            self.sequence = self.sequence.wrapping_add(1);
            self.shared_sequence.store(self.sequence, Ordering::Release);
            self.shared_timestamp
                .store(packet_timestamp, Ordering::Release);
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add(chunk.len() as u32);

            let packet = match &self.srtp {
                Some(context) => {
                    let mut context = context
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    match context.encrypt_rtp(&packet) {
                        Ok(encrypted) => encrypted.to_vec(),
                        Err(error) => {
                            debug!(%error, "SRTP audio encryption failed");
                            return false;
                        }
                    }
                }
                None => packet,
            };

            if !write_rtp(&self.transport, &self.out_tx, &packet).await {
                return false;
            }
        }
        self.last_packet_at = Instant::now();
        true
    }

    async fn send_report(&mut self) {
        let elapsed = self.last_packet_at.elapsed();
        let rtp_timestamp = self.last_timestamp.wrapping_add(
            ((elapsed.as_micros() * u128::from(PCMU_SAMPLE_RATE)) / 1_000_000) as u32,
        );
        let report = rtcp::sender_report(self.ssrc, rtp_timestamp, self.packets, self.octets);
        let report = match &self.srtp {
            Some(context) => {
                let mut context = context
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match context.encrypt_rtcp(&report) {
                    Ok(encrypted) => encrypted.to_vec(),
                    Err(error) => {
                        debug!(%error, "SRTCP encryption failed");
                        return;
                    }
                }
            }
            None => report,
        };

        match &self.transport {
            Transport::Tcp { rtcp_channel, .. } => {
                let _ = self
                    .out_tx
                    .try_send(interleaved_frame(*rtcp_channel, &report));
            }
            Transport::Udp {
                rtcp, rtcp_peer, ..
            } => {
                let _ = rtcp.send_to(&report, *rtcp_peer).await;
            }
        }
    }
}

/// Queues one RTP packet for the client. Returns `false` when the client is
/// gone or has stopped draining the write queue.
async fn write_rtp(transport: &Transport, out_tx: &mpsc::Sender<Vec<u8>>, packet: &[u8]) -> bool {
    match transport {
        Transport::Tcp { rtp_channel, .. } => {
            let frame = interleaved_frame(*rtp_channel, packet);
            // Backpressure instead of silently dropping: a client that cannot
            // keep up ends its playback session rather than receiving a
            // truncated access unit.
            match timeout(WRITE_QUEUE_TIMEOUT, out_tx.send(frame)).await {
                Ok(Ok(())) => true,
                Ok(Err(_)) => false,
                Err(_) => {
                    debug!("client did not drain the interleaved write queue in time");
                    false
                }
            }
        }
        Transport::Udp { rtp, rtp_peer, .. } => match rtp.send_to(packet, *rtp_peer).await {
            Ok(_) => true,
            Err(error) => {
                debug!(%error, "RTP send failed");
                false
            }
        },
    }
}

enum SetupTransport {
    Tcp { rtp_channel: u8, rtcp_channel: u8 },
    Udp { client_port: (u16, u16) },
}

fn parse_transport(value: &str) -> Option<SetupTransport> {
    let lower = value.to_ascii_lowercase();
    if lower.contains("multicast") || !lower.starts_with("rtp/avp") {
        return None;
    }

    if lower.starts_with("rtp/avp/tcp") {
        let mut rtp_channel = 0_u8;
        let mut rtcp_channel = 1_u8;
        for part in lower.split(';') {
            let part = part.trim();
            if let Some(channels) = part.strip_prefix("interleaved=") {
                let (first, second) = parse_pair(channels)?;
                rtp_channel = u8::try_from(first).ok()?;
                rtcp_channel = second.map_or(rtp_channel.saturating_add(1), |value| {
                    u8::try_from(value).unwrap_or(u8::MAX)
                });
            }
        }
        return Some(SetupTransport::Tcp {
            rtp_channel,
            rtcp_channel,
        });
    }

    for part in lower.split(';') {
        let part = part.trim();
        if let Some(ports) = part.strip_prefix("client_port=") {
            let (first, second) = parse_pair(ports)?;
            let rtp = u16::try_from(first).ok()?;
            let rtcp = second.map_or(rtp.saturating_add(1), |value| {
                u16::try_from(value).unwrap_or(u16::MAX)
            });
            return Some(SetupTransport::Udp {
                client_port: (rtp, rtcp),
            });
        }
    }

    None
}

fn parse_pair(value: &str) -> Option<(u32, Option<u32>)> {
    let value = value.split('&').next().unwrap_or(value).trim();
    let (first, second) = value
        .split_once('-')
        .map_or((value, None), |(first, second)| (first, Some(second)));
    let first = first.trim().parse().ok()?;
    let second = match second {
        Some(value) => Some(value.trim().parse().ok()?),
        None => None,
    };
    Some((first, second))
}

fn random_session_id() -> String {
    const ALPHABET: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    // 252 = 7 * 36, so every accepted byte maps uniformly onto the alphabet.
    const REJECTION_THRESHOLD: u8 = 252;

    let mut out = String::with_capacity(16);
    let mut buffer = [0_u8; 32];
    while out.len() < 16 {
        if getrandom::fill(&mut buffer).is_err() {
            // Last resort: still unique within the process. Session ids are
            // scoped to a single connection, so predictability here is not a
            // cross-client risk, but it is documented in the fallback helper.
            let fallback = fallback_random_u64().to_le_bytes();
            for &byte in &fallback {
                if out.len() == 16 {
                    break;
                }
                out.push(char::from(ALPHABET[usize::from(byte % 36)]));
            }
            continue;
        }
        for &byte in &buffer {
            if byte < REJECTION_THRESHOLD {
                out.push(char::from(ALPHABET[usize::from(byte % 36)]));
                if out.len() == 16 {
                    break;
                }
            }
        }
    }
    out
}

fn random_u32() -> u32 {
    let mut bytes = [0_u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return fallback_random_u64() as u32;
    }
    u32::from_ne_bytes(bytes)
}

fn random_u16() -> u16 {
    u16::try_from(random_u32() & 0xffff).unwrap_or(0)
}

fn random_u64() -> u64 {
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return fallback_random_u64();
    }
    u64::from_ne_bytes(bytes)
}

/// Last-resort identifier source when the OS CSPRNG is unavailable. Uses the
/// monotonically increasing process clock plus a counter so identifiers are
/// still unique within the process (but not cryptographically random).
fn fallback_random_u64() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    nanos
        ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(32)
        ^ (u64::from(std::process::id()) << 16)
}

fn query_has_srtp(uri: &str) -> bool {
    uri.split_once('?').is_some_and(|(_, query)| {
        query
            .split('&')
            .any(|part| part.eq_ignore_ascii_case("enableSrtp"))
    })
}

fn base_url(uri: &str) -> String {
    let base = uri.split('?').next().unwrap_or(uri);
    // The URI is echoed in `Content-Base`/`RTP-Info`; keep only printable
    // characters so a client cannot smuggle control bytes into the response.
    base.trim_end_matches('/')
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

/// Removes the capability token before a URI reaches the logs.
fn redact_uri(uri: &str) -> String {
    match uri.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split('/').next().unwrap_or_default();
            format!("{scheme}://{authority}/***")
        }
        None if uri == "*" => "*".to_owned(),
        None => "/***".to_owned(),
    }
}

fn requested_track(uri: &str) -> u8 {
    uri.split_once("trackID=")
        .map(|(_, rest)| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

fn not_found(cseq: Option<u32>) -> Vec<u8> {
    response(404, "Not Found", cseq, &[], None)
}

fn response(
    status: u16,
    reason: &str,
    cseq: Option<u32>,
    headers: &[(&str, String)],
    body: Option<String>,
) -> Vec<u8> {
    let mut out = String::with_capacity(256 + body.as_ref().map_or(0, String::len));
    out.push_str(&format!("RTSP/1.0 {status} {reason}\r\n"));
    if let Some(cseq) = cseq {
        out.push_str(&format!("CSeq: {cseq}\r\n"));
    }
    out.push_str("Server: webcam2rtsp/0.1\r\n");
    for (name, value) in headers {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    if let Some(body) = body {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
        out.push_str("\r\n");
        out.push_str(&body);
    } else {
        out.push_str("Content-Length: 0\r\n\r\n");
    }
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn parse_transport_never_panics(value in ".{0,256}") {
            let _ = parse_transport(&value);
        }

        #[test]
        fn base_url_never_emits_control_characters(uri in ".{0,256}") {
            prop_assert!(base_url(&uri).chars().all(|character| !character.is_control()));
        }

        #[test]
        fn session_ids_are_alphanumeric_and_short(_seed in any::<u8>()) {
            let id = random_session_id();
            prop_assert_eq!(id.len(), 16);
            prop_assert!(id.bytes().all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase()));
        }
    }

    #[test]
    fn parses_tcp_transport_with_interleaved_channels() {
        let parsed = parse_transport("RTP/AVP/TCP;unicast;interleaved=2-3").expect("transport");
        assert!(matches!(
            parsed,
            SetupTransport::Tcp {
                rtp_channel: 2,
                rtcp_channel: 3
            }
        ));
    }

    #[test]
    fn parses_udp_transport_with_client_ports() {
        let parsed = parse_transport("RTP/AVP;unicast;client_port=5000-5001").expect("transport");
        assert!(matches!(
            parsed,
            SetupTransport::Udp {
                client_port: (5000, 5001),
                ..
            }
        ));
    }

    #[test]
    fn rejects_multicast() {
        assert!(parse_transport("RTP/AVP;multicast;client_port=5000-5001").is_none());
    }

    #[test]
    fn detects_srtp_query() {
        assert!(query_has_srtp("rtsps://host:7441/token?enableSrtp"));
        assert!(!query_has_srtp("rtsps://host:7441/token"));
        assert!(!query_has_srtp("rtsps://host:7441/token?foo=bar"));
    }

    #[test]
    fn parses_track_ids() {
        assert_eq!(requested_track("rtsp://host:7440/token/trackID=0"), 0);
        assert_eq!(requested_track("rtsp://host:7440/token/trackID=1"), 1);
        assert_eq!(requested_track("rtsp://host:7440/token"), 0);
    }
}
