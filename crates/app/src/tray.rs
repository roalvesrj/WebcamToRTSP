//! Tray icon and menu.
//!
//! On Windows the tray must be created on the thread that owns the Win32
//! message loop; on Linux the KSNI backend runs its D-Bus service on a worker
//! thread and needs no GTK or event loop.

use std::collections::HashMap;
use std::hash::{Hash as _, Hasher as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::daemon::{CameraView, Command};

/// Runs the tray loop on the current thread until the user quits.
///
/// # Errors
///
/// Returns an error when the platform tray cannot be created; callers fall back
/// to headless mode.
pub fn run(
    mut snapshots: watch::Receiver<Arc<Vec<CameraView>>>,
    commands: mpsc::UnboundedSender<Command>,
    quit: Arc<AtomicBool>,
    dashboard_url: Option<String>,
) -> Result<()> {
    let urls: Arc<RwLock<HashMap<String, String>>> = Arc::new(RwLock::new(HashMap::new()));
    let dashboard: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(dashboard_url));

    let handler_urls = Arc::clone(&urls);
    let handler_dashboard = Arc::clone(&dashboard);
    let handler_commands = commands.clone();
    let handler_quit = Arc::clone(&quit);
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let id = event.id.0.clone();
        if id == "quit" {
            handler_quit.store(true, Ordering::Release);
            let _ = handler_commands.send(Command::Shutdown);
            return;
        }
        if id == "dashboard" {
            if let Some(url) = handler_dashboard.read().ok().and_then(|url| url.clone())
                && let Err(error) = webbrowser::open(&url)
            {
                warn!(%error, "could not open the dashboard");
            }
            return;
        }
        if id == "rescan" {
            let _ = handler_commands.send(Command::Rescan);
            return;
        }
        if id == "restart" {
            let _ = handler_commands.send(Command::Restart { camera: None });
            return;
        }
        if let Some(url) = handler_urls
            .read()
            .ok()
            .and_then(|map| map.get(&id).cloned())
        {
            copy_to_clipboard(&url);
        }
    }));

    let initial = snapshots.borrow().clone();
    let tray = build_tray(&initial, &urls).context("creating the tray icon")?;
    let mut last_generation = generation(&initial);

    info!("tray icon ready");

    loop {
        if quit.load(Ordering::Acquire) {
            break;
        }

        platform_pump();

        if snapshots.has_changed().unwrap_or(false) {
            let views = snapshots.borrow_and_update().clone();
            let current = generation(&views);
            if current != last_generation {
                last_generation = current;
                match build_menu(&views, &urls) {
                    Ok(new_menu) => {
                        tray.set_menu(Some(Box::new(new_menu)));
                        update_tooltip(&tray, &views);
                    }
                    Err(error) => warn!(%error, "could not rebuild the tray menu"),
                }
            }
        }

        std::thread::sleep(Duration::from_millis(150));
    }

    drop(tray);
    Ok(())
}

fn generation(views: &[CameraView]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for view in views {
        view.id.hash(&mut hasher);
        view.name.hash(&mut hasher);
        view.online.hash(&mut hasher);
        view.rtsp.hash(&mut hasher);
        view.rtsps.hash(&mut hasher);
    }
    hasher.finish()
}

fn build_tray(
    views: &[CameraView],
    urls: &Arc<RwLock<HashMap<String, String>>>,
) -> Result<TrayIcon> {
    let tray = TrayIconBuilder::new()
        .with_tooltip(tooltip(views))
        .with_icon(build_icon()?)
        .build()?;
    let menu = build_menu(views, urls)?;
    tray.set_menu(Some(Box::new(menu)));
    Ok(tray)
}

fn build_menu(views: &[CameraView], urls: &Arc<RwLock<HashMap<String, String>>>) -> Result<Menu> {
    let menu = Menu::new();
    let camera_count = views.iter().filter(|view| view.online).count();
    menu.append(&MenuItem::with_id(
        "header",
        format!("WebcamToRTSP — {camera_count}/{} online", views.len()),
        false,
        None,
    ))?;
    menu.append(&PredefinedMenuItem::separator())?;

    let mut url_map = HashMap::new();
    for view in views {
        let status = if view.online { "●" } else { "○" };
        menu.append(&MenuItem::with_id(
            format!("name:{}", view.id),
            format!("{status} {}", view.name),
            false,
            None,
        ))?;

        if let Some(rtsps) = &view.rtsps {
            menu.append(&MenuItem::with_id(
                format!("url:{}", view.id),
                format!("  {rtsps}"),
                false,
                None,
            ))?;
            let id = format!("copy-rtsps:{}", view.id);
            menu.append(&MenuItem::with_id(
                id.clone(),
                "  Copiar URL RTSPS",
                true,
                None,
            ))?;
            url_map.insert(id, rtsps.clone());
        }
        if view.rtsps.is_none() {
            menu.append(&MenuItem::with_id(
                format!("url:{}", view.id),
                format!("  {}", view.rtsp),
                false,
                None,
            ))?;
        }
        let id = format!("copy-rtsp:{}", view.id);
        menu.append(&MenuItem::with_id(
            id.clone(),
            "  Copiar URL RTSP",
            true,
            None,
        ))?;
        url_map.insert(id, view.rtsp.clone());
    }

    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&MenuItem::with_id(
        "dashboard",
        "Abrir painel local",
        true,
        None,
    ))?;
    menu.append(&MenuItem::with_id("rescan", "Procurar câmeras", true, None))?;
    menu.append(&MenuItem::with_id(
        "restart",
        "Reiniciar streams",
        true,
        None,
    ))?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&MenuItem::with_id("quit", "Sair", true, None))?;

    if let Ok(mut map) = urls.write() {
        *map = url_map;
    }

    Ok(menu)
}

fn tooltip(views: &[CameraView]) -> String {
    let online = views.iter().filter(|view| view.online).count();
    format!("WebcamToRTSP — {online}/{} câmeras online", views.len())
}

fn update_tooltip(tray: &TrayIcon, views: &[CameraView]) {
    let _ = tray.set_tooltip(Some(tooltip(views)));
}

fn copy_to_clipboard(text: &str) {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text.to_owned())) {
        Ok(()) => info!("stream URL copied to clipboard"),
        Err(error) => warn!(%error, "could not copy to clipboard"),
    }
}

fn build_icon() -> Result<Icon> {
    const SIZE: u32 = 32;
    let mut pixels = vec![0_u8; (SIZE * SIZE * 4) as usize];

    for y in 0..SIZE {
        for x in 0..SIZE {
            let index = ((y * SIZE + x) * 4) as usize;
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let distance = (dx * dx + dy * dy).sqrt();
            if distance <= 15.0 {
                // Rounded badge with a subtle radial gradient.
                let shade = (30.0 + distance * 3.0) as u8;
                pixels[index] = 30 + shade / 6;
                pixels[index + 1] = 90 + shade / 5;
                pixels[index + 2] = 190;
                pixels[index + 3] = 255;
            } else {
                pixels[index + 3] = 0;
            }

            // White camera body.
            if (8..=23).contains(&x) && (11..=21).contains(&y) {
                pixels[index] = 245;
                pixels[index + 1] = 248;
                pixels[index + 2] = 255;
                pixels[index + 3] = 255;
            }
            // Lens.
            let lx = x as f32 - 15.5;
            let ly = y as f32 - 16.0;
            if lx * lx + ly * ly <= 16.0 {
                pixels[index] = 20;
                pixels[index + 1] = 45;
                pixels[index + 2] = 80;
                pixels[index + 3] = 255;
            }
        }
    }

    Icon::from_rgba(pixels, SIZE, SIZE).context("invalid tray icon")
}

#[cfg(windows)]
#[allow(unsafe_code)] // Win32 message pump; the only FFI in this module.
fn platform_pump() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage, WM_QUIT,
    };

    // SAFETY: The message loop uses a stack-allocated MSG and passes no window
    // filter; all returned messages are dispatched before the next iteration.
    unsafe {
        let mut message = MSG::default();
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            if message.message == WM_QUIT {
                break;
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(not(windows))]
fn platform_pump() {}
