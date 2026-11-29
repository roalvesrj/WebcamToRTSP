//! Camera supervisor: hotplug, pipelines, RTSP registration and state.

use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal as _;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::time::interval;
use tracing::{error, info, warn};
use webcam2rtsp_core::config::Config;
use webcam2rtsp_core::{CameraConfig, CameraDescriptor, ControlDesc, ControlValue, StreamToken};
use webcam2rtsp_rtsp::{Server, ServerConfig, StreamHandle, StreamSpec};

use crate::pipeline::{self, ActualVideo, Event};

/// A camera as seen by the dashboard and the tray.
#[derive(Debug, Clone, Serialize)]
pub struct CameraView {
    /// Configuration key.
    pub id: String,
    /// Friendly name.
    pub name: String,
    /// Whether frames are currently flowing.
    pub online: bool,
    /// Number of RTSP clients.
    pub viewers: usize,
    /// Plain RTSP URL.
    pub rtsp: String,
    /// RTSPS URL, when TLS is enabled.
    pub rtsps: Option<String>,
    /// Actual or requested width.
    pub width: u32,
    /// Actual or requested height.
    pub height: u32,
    /// Actual or requested frame rate.
    pub fps: u32,
    /// Capture backend.
    pub backend: String,
    /// Controls advertised by the device.
    pub controls: Vec<ControlDesc>,
    /// Last error, if any.
    pub error: Option<String>,
    /// Last control write error, if any.
    pub control_error: Option<String>,
    /// Whether an audio track is published.
    pub audio: bool,
}

/// Server information exposed to the dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct ServerView {
    /// Advertised address.
    pub advertise: IpAddr,
    /// Plain RTSP port.
    pub rtsp_port: u16,
    /// RTSPS port.
    pub rtsps_port: u16,
    /// Whether TLS is enabled.
    pub tls: bool,
    /// Whether SRTP is offered.
    pub srtp: bool,
    /// Dashboard URL, when enabled.
    pub dashboard: Option<String>,
}

/// Shared state read by the dashboard.
pub struct AppState {
    /// Camera snapshot.
    pub views: RwLock<Vec<CameraView>>,
    /// Server description.
    pub server: ServerView,
    /// Command channel used by the dashboard.
    pub commands: mpsc::UnboundedSender<Command>,
}

/// Commands accepted by the supervisor.
#[derive(Debug)]
pub enum Command {
    /// Writes a control value.
    SetControl {
        /// Camera id.
        camera: String,
        /// Control id.
        control: String,
        /// New value.
        value: ControlValue,
    },
    /// Restarts one camera, or every camera when `None`.
    Restart {
        /// Camera id.
        camera: Option<String>,
    },
    /// Rescans USB devices.
    Rescan,
    /// Stops the application.
    Shutdown,
}

/// Options passed from `main`.
pub struct Options {
    /// Configuration file path.
    pub config_path: PathBuf,
    /// Start the loopback dashboard.
    pub dashboard: bool,
    /// Shutdown receiver.
    pub shutdown: watch::Receiver<bool>,
    /// Command receiver.
    pub commands: mpsc::UnboundedReceiver<Command>,
    /// Command sender (for dashboard and tray).
    pub command_tx: mpsc::UnboundedSender<Command>,
    /// Tray snapshot sender.
    pub tray: watch::Sender<Arc<Vec<CameraView>>>,
    /// Signals the first successful bind (or an early failure) to the UI.
    pub startup: watch::Sender<Option<Result<(), String>>>,
}

struct CameraRuntime {
    descriptor: CameraDescriptor,
    generation: u64,
    command_tx: std::sync::mpsc::Sender<pipeline::Command>,
    stop: Arc<AtomicBool>,
    stream: Option<StreamHandle>,
    controls: Vec<ControlDesc>,
    actual: Option<ActualVideo>,
    audio: bool,
    error: Option<String>,
    control_error: Option<String>,
    failed_at: Option<Instant>,
}

impl CameraRuntime {
    fn is_online(&self) -> bool {
        self.error.is_none() && self.stream.as_ref().is_some_and(StreamHandle::is_online)
    }

    fn stop_pipeline(&mut self, server: &Server) {
        self.stop.store(true, Ordering::Release);
        let _ = self.command_tx.send(pipeline::Command::Stop);
        if let Some(stream) = &self.stream {
            stream.set_online(false);
            server.remove_stream(&stream.spec().token);
        }
    }
}

struct Supervisor {
    config: Config,
    config_path: PathBuf,
    advertise: IpAddr,
    server: Arc<Server>,
    state: Arc<AppState>,
    events_tx: mpsc::UnboundedSender<Event>,
    tray: watch::Sender<Arc<Vec<CameraView>>>,
    runtimes: BTreeMap<String, CameraRuntime>,
    present: HashMap<String, CameraDescriptor>,
    next_generation: u64,
    scan_tx: mpsc::UnboundedSender<std::result::Result<Vec<CameraDescriptor>, String>>,
    scanning: bool,
}

impl Supervisor {
    #[allow(clippy::too_many_arguments)] // internal constructor; named fields stay explicit
    fn new(
        config: Config,
        config_path: PathBuf,
        advertise: IpAddr,
        server: Arc<Server>,
        state: Arc<AppState>,
        events_tx: mpsc::UnboundedSender<Event>,
        tray: watch::Sender<Arc<Vec<CameraView>>>,
        scan_tx: mpsc::UnboundedSender<std::result::Result<Vec<CameraDescriptor>, String>>,
    ) -> Self {
        Self {
            config,
            config_path,
            advertise,
            server,
            state,
            events_tx,
            tray,
            runtimes: BTreeMap::new(),
            present: HashMap::new(),
            next_generation: 1,
            scan_tx,
            scanning: false,
        }
    }

    /// Starts a hotplug scan on the blocking pool.
    ///
    /// Enumeration can take seconds (DirectShow control probing, slow USB
    /// cameras); awaiting it inside the event loop would delay `Shutdown` and
    /// every queued command.
    fn request_scan(&mut self) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        let scan_tx = self.scan_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = webcam2rtsp_media::enumerate_cameras().map_err(|error| error.to_string());
            let _ = scan_tx.send(result);
        });
    }

    fn apply_scan(&mut self, result: std::result::Result<Vec<CameraDescriptor>, String>) {
        self.scanning = false;
        let cameras = match result {
            Ok(cameras) => cameras,
            Err(error) => {
                warn!(%error, "camera enumeration failed");
                return;
            }
        };

        let mut present = HashMap::new();
        let mut changed = false;

        for descriptor in cameras {
            present.insert(descriptor.identity.clone(), descriptor.clone());
            match self.config.upsert_camera(&descriptor) {
                Ok(outcome) => {
                    changed |= outcome.changed;
                    let camera = self.config.cameras.get(&outcome.id).cloned();
                    let Some(camera) = camera else {
                        continue;
                    };
                    if !camera.enabled {
                        self.suspend_camera(&outcome.id);
                        continue;
                    }

                    let should_start = match self.runtimes.get(&outcome.id) {
                        None => true,
                        Some(runtime) => runtime
                            .failed_at
                            .is_some_and(|failed| failed.elapsed() > Duration::from_secs(10)),
                    };
                    if should_start {
                        self.start_camera(&outcome.id, &descriptor, &camera);
                    }
                }
                Err(error) => warn!(
                    camera = %descriptor.name,
                    %error,
                    "could not register camera in configuration"
                ),
            }
        }

        // Cameras that disappeared.
        let removed: Vec<String> = self
            .present
            .keys()
            .filter(|identity| !present.contains_key(*identity))
            .cloned()
            .collect();
        for identity in removed {
            self.suspend_camera_by_identity(&identity);
        }
        self.present = present;

        if changed {
            self.save_config();
        }
        self.publish_state();
    }

    fn start_camera(&mut self, id: &str, descriptor: &CameraDescriptor, camera: &CameraConfig) {
        let previous_stream = self.runtimes.remove(id).and_then(|mut runtime| {
            runtime.stop_pipeline(&self.server);
            runtime.stream
        });
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let stop = Arc::new(AtomicBool::new(false));
        let command_tx = pipeline::spawn(
            id.to_owned(),
            descriptor.clone(),
            camera.clone(),
            self.events_tx.clone(),
            Arc::clone(&stop),
            generation,
        );
        self.runtimes.insert(
            id.to_owned(),
            CameraRuntime {
                descriptor: descriptor.clone(),
                generation,
                command_tx,
                stop,
                stream: previous_stream,
                controls: Vec::new(),
                actual: None,
                audio: false,
                error: None,
                control_error: None,
                failed_at: None,
            },
        );
    }

    fn suspend_camera(&mut self, id: &str) {
        if let Some(runtime) = self.runtimes.get_mut(id) {
            runtime.stop_pipeline(&self.server);
            runtime.error = Some("camera unavailable".to_owned());
            runtime.failed_at = Some(Instant::now());
        }
    }

    fn suspend_camera_by_identity(&mut self, identity: &str) {
        let id = self
            .runtimes
            .iter()
            .find(|(_, runtime)| runtime.descriptor.identity == identity)
            .map(|(id, _)| id.clone());
        if let Some(id) = id {
            self.suspend_camera(&id);
        }
    }

    fn stop_camera(&mut self, id: &str) {
        if let Some(mut runtime) = self.runtimes.remove(id) {
            runtime.stop_pipeline(&self.server);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_ready(
        &mut self,
        camera_id: String,
        generation: u64,
        token: StreamToken,
        name: String,
        video: webcam2rtsp_rtsp::VideoTrackInfo,
        actual: ActualVideo,
        controls: Vec<ControlDesc>,
        audio: Option<webcam2rtsp_rtsp::AudioTrackInfo>,
        reply: std::sync::mpsc::SyncSender<StreamHandle>,
    ) {
        let existing = match self.runtimes.get_mut(&camera_id) {
            Some(runtime)
                if runtime.generation == generation && !runtime.stop.load(Ordering::Acquire) =>
            {
                runtime.stream.clone()
            }
            _ => return,
        };

        let has_audio = audio.is_some();
        let spec = StreamSpec {
            token,
            name,
            video,
            audio,
        };
        let handle = match existing {
            Some(stream) if stream.spec().token == spec.token => {
                // Keep the same broadcast/GOP handle so viewers connected to an
                // earlier session survive a capture restart.
                stream.update_spec(spec);
                stream.request_keyframe();
                match self.server.register_stream(&stream) {
                    Ok(()) => stream,
                    Err(error) => {
                        warn!(camera = %camera_id, %error, "could not re-register RTSP stream");
                        self.on_failed(&camera_id, generation, error.to_string());
                        return;
                    }
                }
            }
            Some(stream) => {
                self.server.remove_stream(&stream.spec().token);
                match self.server.add_stream(spec) {
                    Ok(handle) => handle,
                    Err(error) => {
                        warn!(camera = %camera_id, %error, "could not register RTSP stream");
                        self.on_failed(&camera_id, generation, error.to_string());
                        return;
                    }
                }
            }
            None => match self.server.add_stream(spec) {
                Ok(handle) => handle,
                Err(error) => {
                    warn!(camera = %camera_id, %error, "could not register RTSP stream");
                    self.on_failed(&camera_id, generation, error.to_string());
                    return;
                }
            },
        };

        let Some(runtime) = self.runtimes.get_mut(&camera_id) else {
            self.server.remove_stream(&handle.spec().token);
            return;
        };
        if runtime.generation != generation {
            self.server.remove_stream(&handle.spec().token);
            return;
        }

        let _ = reply.send(handle.clone());
        runtime.stream = Some(handle);
        runtime.controls = controls;
        runtime.actual = Some(actual);
        runtime.audio = has_audio;
        runtime.error = None;
        runtime.control_error = None;
        runtime.failed_at = None;
        info!(camera = %camera_id, "RTSP stream ready");
        self.publish_state();
    }

    fn on_failed(&mut self, camera_id: &str, generation: u64, message: String) {
        let Some(runtime) = self.runtimes.get_mut(camera_id) else {
            return;
        };
        if runtime.generation != generation || runtime.stop.load(Ordering::Acquire) {
            return;
        }
        warn!(camera = %camera_id, %message, "capture failed");
        if let Some(stream) = &runtime.stream {
            stream.set_online(false);
            self.server.remove_stream(&stream.spec().token);
        }
        runtime.error = Some(message);
        runtime.failed_at = Some(Instant::now());
        self.publish_state();
    }

    fn on_stopped(&mut self, camera_id: &str, generation: u64) {
        let Some(runtime) = self.runtimes.get_mut(camera_id) else {
            return;
        };
        if runtime.generation != generation || runtime.stop.load(Ordering::Acquire) {
            return;
        }
        if let Some(stream) = &runtime.stream {
            stream.set_online(false);
            self.server.remove_stream(&stream.spec().token);
        }
        runtime.error = Some("capture stopped unexpectedly".to_owned());
        runtime.failed_at = Some(Instant::now());
        self.publish_state();
    }

    fn on_control_result(
        &mut self,
        camera_id: &str,
        generation: u64,
        control: String,
        error: Option<String>,
    ) {
        if let Some(runtime) = self.runtimes.get_mut(camera_id)
            && runtime.generation == generation
        {
            runtime.control_error = error.map(|message| format!("{control}: {message}"));
        }
        self.publish_state();
    }

    fn handle_command(&mut self, command: Command) {
        match command {
            Command::SetControl {
                camera,
                control,
                value,
            } => {
                if let Some(stream) = self
                    .runtimes
                    .get(&camera)
                    .and_then(|runtime| runtime.stream.clone())
                {
                    stream.request_keyframe();
                }
                if let Some(runtime) = self.runtimes.get(&camera) {
                    let _ = runtime.command_tx.send(pipeline::Command::SetControl {
                        id: control.clone(),
                        value,
                    });
                }
                // Persist only control ids the device actually advertised;
                // otherwise a stray request would grow the config forever.
                let known = self.runtimes.get(&camera).is_some_and(|runtime| {
                    runtime.controls.iter().any(|known| known.id == control)
                });
                if known
                    && let Some(value) = value.as_i64()
                    && let Some(config) = self.config.cameras.get_mut(&camera)
                {
                    config.controls.insert(control, value);
                    self.save_config();
                }
            }
            Command::Restart { camera } => {
                if let Some(camera) = camera {
                    self.restart_camera(&camera);
                } else {
                    let ids: Vec<String> = self.runtimes.keys().cloned().collect();
                    for id in ids {
                        self.restart_camera(&id);
                    }
                }
            }
            Command::Rescan => self.request_scan(),
            Command::Shutdown => {}
        }
    }

    fn restart_camera(&mut self, id: &str) {
        let identity = self
            .config
            .cameras
            .get(id)
            .map(|camera| camera.identity.clone());
        let descriptor = self
            .runtimes
            .get(id)
            .map(|runtime| runtime.descriptor.clone())
            .or_else(|| {
                identity
                    .as_deref()
                    .and_then(|identity| self.present.get(identity).cloned())
            });
        let camera = self.config.cameras.get(id).cloned();
        if let (Some(descriptor), Some(camera)) = (descriptor, camera) {
            self.start_camera(id, &descriptor, &camera);
            self.publish_state();
        }
    }

    fn publish_state(&self) {
        let views = self.build_views();
        if let Ok(mut guard) = self.state.views.write() {
            *guard = views.clone();
        }
        let _ = self.tray.send(Arc::new(views));
    }

    fn build_views(&self) -> Vec<CameraView> {
        let tls = self.config.server.tls;
        let srtp = self.config.server.srtp;
        self.config
            .cameras
            .iter()
            .map(|(id, camera)| {
                let runtime = self.runtimes.get(id);
                let urls = webcam2rtsp_core::url::endpoints(
                    self.advertise,
                    self.config.server.rtsp_port,
                    self.config.server.rtsps_port,
                    &camera.token,
                    srtp,
                );
                let actual = runtime.and_then(|runtime| runtime.actual);
                CameraView {
                    id: id.clone(),
                    name: camera.name.clone(),
                    online: runtime.is_some_and(CameraRuntime::is_online),
                    viewers: runtime
                        .and_then(|runtime| runtime.stream.as_ref())
                        .map_or(0, StreamHandle::viewers),
                    rtsp: urls.rtsp,
                    rtsps: tls.then_some(urls.rtsps),
                    width: actual.map_or(camera.video.width, |actual| actual.width),
                    height: actual.map_or(camera.video.height, |actual| actual.height),
                    fps: actual.map_or(camera.video.fps, |actual| actual.fps),
                    backend: runtime.map_or_else(
                        || "unknown".to_owned(),
                        |runtime| runtime.descriptor.backend.as_str().to_owned(),
                    ),
                    controls: runtime.map_or_else(Vec::new, |runtime| runtime.controls.clone()),
                    error: runtime.and_then(|runtime| runtime.error.clone()),
                    control_error: runtime.and_then(|runtime| runtime.control_error.clone()),
                    audio: runtime.is_some_and(|runtime| runtime.audio),
                }
            })
            .collect()
    }

    fn save_config(&self) {
        if let Err(error) = self.config.save(&self.config_path) {
            error!(%error, "could not save configuration");
        }
    }

    fn stop_all(&mut self) {
        let ids: Vec<String> = self.runtimes.keys().cloned().collect();
        for id in ids {
            self.stop_camera(&id);
        }
    }
}

/// Runs the supervisor until shutdown.
pub async fn run(options: Options) -> Result<()> {
    let config = Config::load_or_create(&options.config_path)
        .with_context(|| format!("loading {}", options.config_path.display()))?;
    let advertise = crate::resolve_advertise(&config);

    // A wildcard bind with a loopback "advertise" address produces URLs that no
    // other machine can reach. This is the usual symptom of a sandbox that
    // blocks address discovery (for example a systemd unit without AF_NETLINK),
    // so fail loudly instead of publishing unusable endpoints.
    let allow_loopback = std::env::var_os("WEBCAM2RTSP_ALLOW_LOOPBACK_ADVERTISE").is_some();
    if !allow_loopback && !config.server.bind.is_loopback() && advertise.is_loopback() {
        anyhow::bail!(
            "could not determine a LAN address to advertise (resolved to {advertise}); \
             set `server.advertise` in the config, check AF_NETLINK/netlink access, or set \
             WEBCAM2RTSP_ALLOW_LOOPBACK_ADVERTISE=1 to stream on loopback only"
        );
    }

    let acceptor = if config.server.tls {
        let material = crate::load_or_create_tls(advertise)?;
        Some(material.acceptor().context("building the TLS listener")?)
    } else {
        None
    };

    let srtp_enabled = config.server.srtp && config.server.tls;
    let mut server_config = ServerConfig::new(config.server.bind, config.server.rtsp_port);
    server_config.srtp = srtp_enabled;
    server_config.rtsps = acceptor.map(|acceptor| (config.server.rtsps_port, acceptor));
    let server = Arc::new(
        Server::bind(server_config)
            .await
            .context("binding the RTSP listeners")?,
    );

    let (server_stop_tx, mut server_stop_rx) = watch::channel(false);
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server
                .run(async move {
                    let _ = server_stop_rx.changed().await;
                })
                .await
        }
    });

    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (scan_tx, mut scan_rx) = mpsc::unbounded_channel();
    let (command_tx, mut commands_rx) = (options.command_tx.clone(), options.commands);

    let dashboard_url = options
        .dashboard
        .then(|| format!("http://127.0.0.1:{}/", config.server.dashboard_port));
    let state = Arc::new(AppState {
        views: RwLock::new(Vec::new()),
        server: ServerView {
            advertise,
            rtsp_port: config.server.rtsp_port,
            rtsps_port: config.server.rtsps_port,
            tls: config.server.tls,
            srtp: srtp_enabled,
            dashboard: dashboard_url.clone(),
        },
        commands: command_tx.clone(),
    });

    if options.dashboard {
        if let Err(error) =
            crate::dashboard::spawn(Arc::clone(&state), config.server.dashboard_port)
        {
            warn!(%error, "dashboard could not start");
        } else if let Some(url) = &dashboard_url {
            info!(%url, "dashboard available");
        }
    }

    let _ = options.startup.send(Some(Ok(())));

    let mut supervisor = Supervisor::new(
        config,
        options.config_path.clone(),
        advertise,
        Arc::clone(&server),
        Arc::clone(&state),
        events_tx,
        options.tray,
        scan_tx,
    );

    let mut shutdown = options.shutdown;
    supervisor.request_scan();
    // Wait for the first scan so the startup banner lists the detected cameras
    // (the previous implementation did the same). Later scans stay async.
    if let Some(scan) = scan_rx.recv().await {
        supervisor.apply_scan(scan);
    }
    print_endpoints(&supervisor.config, advertise, dashboard_url.as_deref());

    let mut hotplug = interval(Duration::from_secs(5));
    hotplug.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let terminate = shutdown_signal();
    tokio::pin!(terminate);

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = &mut ctrl_c => {
                info!("interrupted; shutting down");
                break;
            }
            _ = &mut terminate => {
                info!("termination signal received; shutting down");
                break;
            }
            Some(event) = events_rx.recv() => {
                match event {
                    Event::Ready { camera_id, generation, token, name, video, actual, controls, audio, reply } => {
                        supervisor.on_ready(camera_id, generation, token, name, video, actual, controls, audio, reply);
                    }
                    Event::ControlResult { camera_id, generation, control, error } => {
                        supervisor.on_control_result(&camera_id, generation, control, error);
                    }
                    Event::Failed { camera_id, generation, message } => {
                        supervisor.on_failed(&camera_id, generation, message);
                    }
                    Event::Stopped { camera_id, generation } => {
                        supervisor.on_stopped(&camera_id, generation);
                    }
                }
            }
            Some(command) = commands_rx.recv() => {
                let shutdown_requested = matches!(command, Command::Shutdown);
                supervisor.handle_command(command);
                if shutdown_requested {
                    break;
                }
            }
            Some(scan) = scan_rx.recv() => {
                supervisor.apply_scan(scan);
            }
            _ = hotplug.tick() => {
                supervisor.request_scan();
            }
        }
    }

    supervisor.stop_all();
    supervisor.save_config();
    let _ = server_stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
    info!("webcam2rtsp stopped");
    Ok(())
}

fn print_endpoints(config: &Config, advertise: IpAddr, dashboard: Option<&str>) {
    let enabled: Vec<_> = config
        .cameras
        .iter()
        .filter(|(_, camera)| camera.enabled)
        .collect();
    // Tokens are credentials. When stdout is a pipe (systemd journal, CI,
    // log collectors) print a redacted URL; an interactive terminal still gets
    // the copy-pasteable one.
    let interactive = std::io::stdout().is_terminal();
    let any_enabled = !enabled.is_empty();

    println!();
    println!("WebcamToRTSP — {} câmera(s) publicada(s)", enabled.len());
    for (id, camera) in enabled {
        let urls = webcam2rtsp_core::url::endpoints(
            advertise,
            config.server.rtsp_port,
            config.server.rtsps_port,
            &camera.token,
            config.server.srtp,
        );
        let (rtsp, rtsps) = if interactive {
            (urls.rtsp, urls.rtsps)
        } else {
            (redact_url(&urls.rtsp), redact_url(&urls.rtsps))
        };
        println!("  {}  [{id}]", camera.name);
        println!("    RTSP:  {rtsp}");
        if config.server.tls {
            println!("    RTSPS: {rtsps}");
        }
    }
    if !interactive && any_enabled {
        println!("  URLs completas: painel local ou menu da bandeja.");
    }
    if let Some(url) = dashboard {
        println!("  Painel local: {url}");
    }
    println!("  As URLs também aparecem no menu da bandeja (botão direito no ícone).");
    println!();
}

/// Replaces the capability token (the last path segment) with `***`.
fn redact_url(url: &str) -> String {
    url.rsplit_once('/')
        .map_or_else(|| "***".to_owned(), |(base, _)| format!("{base}/***"))
}

#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(_) => {
            std::future::pending::<()>().await;
            return;
        }
    };
    let _ = terminate.recv().await;
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    std::future::pending::<()>().await;
}
