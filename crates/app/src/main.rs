//! WebcamToRTSP: native USB webcams exposed as token-protected RTSP streams.

#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod daemon;
mod dashboard;
mod logging;
mod pipeline;
mod tray;

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use webcam2rtsp_core::config::Config;

/// Turn USB webcams into RTSP feeds.
#[derive(Debug, Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    /// Configuration file (defaults to the per-user data directory).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Hide the console window (Windows only; useful for autostart).
    #[arg(long, global = true)]
    background: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the daemon and, when available, the tray icon (default).
    Run {
        /// Do not create a tray icon.
        #[arg(long)]
        headless: bool,
        /// Do not start the local dashboard.
        #[arg(long)]
        no_dashboard: bool,
    },
    /// List attached cameras and their URLs.
    List,
    /// Print the configured URLs.
    Urls,
    /// Validate the configuration file.
    Check,
    /// Print the TLS certificate path.
    Cert,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if cli.background {
        hide_console();
    }

    let config_path = cli
        .config
        .clone()
        .map_or_else(webcam2rtsp_core::paths::config_file, Ok)
        .context("could not resolve the configuration path")?;
    let _log_guard = logging::init(
        /* to_file */ !matches!(cli.command, Some(Command::Check)),
    )?;

    match cli.command.unwrap_or(Command::Run {
        headless: false,
        no_dashboard: false,
    }) {
        Command::List => list_cameras(&config_path),
        Command::Urls => print_urls(&config_path),
        Command::Check => check_config(&config_path),
        Command::Cert => print_certificate(&config_path),
        Command::Run {
            headless,
            no_dashboard,
        } => run(config_path, headless, no_dashboard),
    }
}

fn run(config_path: PathBuf, headless: bool, no_dashboard: bool) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("webcam2rtsp")
        .build()
        .context("could not start the async runtime")?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (tray_tx, tray_rx) = watch::channel(Arc::new(Vec::<daemon::CameraView>::new()));
    let (startup_tx, startup_rx) = watch::channel(None::<Result<(), String>>);

    let daemon_options = daemon::Options {
        config_path: config_path.clone(),
        dashboard: !no_dashboard,
        shutdown: shutdown_rx,
        commands: command_rx,
        command_tx: command_tx.clone(),
        tray: tray_tx,
        startup: startup_tx.clone(),
    };
    let daemon_startup = startup_tx.clone();
    let daemon = runtime.spawn(async move {
        let result = daemon::run(daemon_options).await;
        if let Err(error) = &result {
            let _ = daemon_startup.send(Some(Err(format!("{error:#}"))));
        }
        result
    });

    if headless || std::env::var_os("WEBCAM2RTSP_HEADLESS").is_some() {
        let result = runtime.block_on(daemon);
        return report_daemon_result(result);
    }

    let startup = runtime.block_on(async {
        let mut startup_rx = startup_rx;
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(10), startup_rx.changed()).await;
        startup_rx.borrow().clone()
    });
    if let Some(Err(error)) = startup {
        anyhow::bail!("startup failed: {error}");
    }

    let quit = Arc::new(AtomicBool::new(false));
    let dashboard_url = if no_dashboard {
        None
    } else {
        Config::load_or_create(&config_path)
            .ok()
            .map(|config| format!("http://127.0.0.1:{}/", config.server.dashboard_port))
    };
    let tray_result = tray::run(tray_rx, command_tx, Arc::clone(&quit), dashboard_url);

    if let Err(error) = tray_result {
        warn!(%error, "tray icon unavailable; continuing headless");
        let outcome = runtime.block_on(async {
            tokio::select! {
                result = daemon => report_daemon_result(result),
                _ = tokio::signal::ctrl_c() => {
                    let _ = shutdown_tx.send(true);
                    Ok(())
                }
            }
        });
        return outcome;
    }

    let _ = shutdown_tx.send(true);
    runtime.block_on(async {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), daemon).await;
    });
    Ok(())
}

fn report_daemon_result(result: Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.context("webcam2rtsp stopped")),
        Err(error) => Err(anyhow::anyhow!("webcam2rtsp task failed: {error}")),
    }
}

fn list_cameras(config_path: &std::path::Path) -> Result<()> {
    let mut config = Config::load_or_create(config_path)?;
    let cameras = webcam2rtsp_media::enumerate_cameras().context("could not enumerate cameras")?;
    let advertise = resolve_advertise(&config);

    if cameras.is_empty() {
        println!("Nenhuma câmera encontrada.");
        return Ok(());
    }

    for descriptor in &cameras {
        let outcome = config.upsert_camera(descriptor)?;
        let camera = config
            .cameras
            .get(&outcome.id)
            .context("camera disappeared from config")?;
        let urls = webcam2rtsp_core::url::endpoints(
            advertise,
            config.server.rtsp_port,
            config.server.rtsps_port,
            &camera.token,
            config.server.srtp,
        );
        println!("📷 {}", descriptor.name);
        println!("   id:    {}", outcome.id);
        println!("   RTSP:  {}", urls.rtsp);
        if config.server.tls {
            println!("   RTSPS: {}", urls.rtsps);
        }
    }
    config.save(config_path)?;
    Ok(())
}

fn print_urls(config_path: &std::path::Path) -> Result<()> {
    let mut config = Config::load_or_create(config_path)?;
    let cameras = webcam2rtsp_media::enumerate_cameras().unwrap_or_default();
    for descriptor in &cameras {
        config.upsert_camera(descriptor)?;
    }
    let advertise = resolve_advertise(&config);

    for (id, camera) in &config.cameras {
        if !camera.enabled {
            continue;
        }
        let urls = webcam2rtsp_core::url::endpoints(
            advertise,
            config.server.rtsp_port,
            config.server.rtsps_port,
            &camera.token,
            config.server.srtp,
        );
        println!("{id}\t{}\t{}", camera.name, urls.rtsp);
        if config.server.tls {
            println!("{id}\t{}\t{}", camera.name, urls.rtsps);
        }
    }
    config.save(config_path)?;
    Ok(())
}

fn check_config(config_path: &std::path::Path) -> Result<()> {
    let config = Config::load(config_path)?;
    println!(
        "Configuração válida: {} câmera(s), RTSP :{}, RTSPS :{}.",
        config.cameras.len(),
        config.server.rtsp_port,
        config.server.rtsps_port
    );
    Ok(())
}

fn print_certificate(config_path: &std::path::Path) -> Result<()> {
    let config = Config::load_or_create(config_path)?;
    let advertise = resolve_advertise(&config);
    let material = load_or_create_tls(advertise)?;
    let dir = webcam2rtsp_core::paths::tls_dir()?;
    println!("Certificado: {}", dir.join("cert.pem").display());
    println!("Chave:       {}", dir.join("key.pem").display());
    println!("Endereço nos SANs: {advertise}");
    println!("Self-signed; use -k / allow insecure in your client.");
    println!("{} bytes of PEM certificate", material.cert_pem.len());
    Ok(())
}

pub(crate) fn resolve_advertise(config: &Config) -> IpAddr {
    if let Some(advertise) = config.server.advertise {
        return advertise;
    }
    local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

pub(crate) fn load_or_create_tls(advertise: IpAddr) -> Result<webcam2rtsp_rtsp::TlsMaterial> {
    let dir = webcam2rtsp_core::paths::tls_dir()?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    let marker_path = dir.join("sans.txt");
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".to_owned());
    let marker = format!("{advertise}\n{hostname}\n");

    if cert_path.exists() && key_path.exists() {
        let cert_pem = std::fs::read_to_string(&cert_path)
            .with_context(|| format!("reading {}", cert_path.display()))?;
        let key_pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("reading {}", key_path.display()))?;
        let stored_marker = std::fs::read_to_string(&marker_path).unwrap_or_default();
        let material = webcam2rtsp_rtsp::TlsMaterial { cert_pem, key_pem };
        match material.acceptor() {
            Ok(_) if stored_marker == marker => return Ok(material),
            Ok(_) => {
                warn!("advertised address or hostname changed; regenerating the TLS certificate");
            }
            Err(error) => {
                warn!(%error, "stored TLS material is invalid; regenerating");
            }
        }
    }

    let mut hosts = vec!["localhost".to_owned(), hostname.clone()];
    let mut ips = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    ];
    if !advertise.is_unspecified() {
        hosts.push(advertise.to_string());
        ips.push(advertise);
    }

    let material = webcam2rtsp_rtsp::TlsMaterial::self_signed(&hosts, &ips)
        .context("could not generate the TLS certificate")?;
    webcam2rtsp_core::fsutil::atomic_write_private(&cert_path, material.cert_pem.as_bytes())?;
    webcam2rtsp_core::fsutil::atomic_write_private(&key_path, material.key_pem.as_bytes())?;
    webcam2rtsp_core::fsutil::atomic_write_private(&marker_path, marker.as_bytes())?;
    info!(path = %cert_path.display(), "generated self-signed TLS certificate");
    Ok(material)
}

#[cfg(windows)]
#[allow(unsafe_code)] // Two documented Win32 calls; everything else is safe.
fn hide_console() {
    use windows::Win32::System::Console::GetConsoleWindow;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};
    // SAFETY: Both calls are side-effect free with respect to memory; SW_HIDE
    // is a valid ShowWindow command.
    unsafe {
        let window = GetConsoleWindow();
        if !window.is_invalid() {
            let _ = ShowWindow(window, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
fn hide_console() {}
