//! Diagnostic tool: enumerate cameras, capture a few seconds and write an
//! Annex-B H.264 file that can be inspected with ffprobe or VLC.
//!
//! Run with:
//!
//! ```text
//! cargo run -p webcam2rtsp-media --example capture -- out.h264
//! ```

use std::io::Write as _;
use std::time::{Duration, Instant};

use webcam2rtsp_media::{
    CameraOptions, OpenH264Encoder, VideoEncoder, enumerate_cameras, open_camera,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let output = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "capture.h264".into());
    let cameras = enumerate_cameras()?;
    if cameras.is_empty() {
        eprintln!("no cameras found");
        return Ok(());
    }
    for camera in &cameras {
        println!(
            "{}  [{}]  {}",
            camera.id,
            camera.backend.as_str(),
            camera.name
        );
    }

    let camera = &cameras[0];
    println!("opening {}", camera.name);
    let options = CameraOptions::default();
    let mut source = open_camera(camera, &options)?;
    let (width, height) = source.size();
    println!(
        "negotiated {width}x{height}@{} {:?}",
        source.frame_rate(),
        source.format()
    );
    match source.controls() {
        Ok(controls) => {
            println!("controls ({}):", controls.len());
            for control in &controls {
                println!(
                    "  {:<32} {:<40} read_only={} inactive={} {:?}",
                    control.id, control.label, control.read_only, control.inactive, control.kind
                );
            }
        }
        Err(error) => println!("controls failed: {error}"),
    }

    let mut encoder = OpenH264Encoder::new(width, height, options.fps, 2500, 2)?;
    let mut file = std::fs::File::create(&output)?;
    let started = Instant::now();
    let mut frames = 0_u32;
    let mut read_time = Duration::ZERO;
    let mut encode_time = Duration::ZERO;
    let mut first_pts = None;
    let mut last_pts = Duration::ZERO;

    while started.elapsed() < Duration::from_secs(5) {
        let read_started = Instant::now();
        let Some(frame) = source.read_frame()? else {
            break;
        };
        read_time += read_started.elapsed();
        first_pts.get_or_insert(frame.pts());
        last_pts = frame.pts();

        let encode_started = Instant::now();
        let encoded = encoder.encode(&frame)?;
        encode_time += encode_started.elapsed();

        file.write_all(&encoded.data)?;
        frames += 1;
    }

    let elapsed = started.elapsed();
    println!(
        "wrote {frames} frames in {:.2}s ({:.1} fps, read {:?}, encode {:?}, pts span {:?}) to {output}",
        elapsed.as_secs_f64(),
        f64::from(frames) / elapsed.as_secs_f64(),
        read_time / frames.max(1),
        encode_time / frames.max(1),
        last_pts.saturating_sub(first_pts.unwrap_or_default())
    );
    Ok(())
}
