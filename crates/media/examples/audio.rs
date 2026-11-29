//! Diagnostic tool: record 3 seconds of the camera microphone as µ-law.
//!
//! ```text
//! cargo run -p webcam2rtsp-media --example audio -- out.raw "UGREEN Camera 2K"
//! ffplay -f mulaw -ar 8000 -ac 1 out.raw
//! ```

use std::io::Write as _;
use std::time::{Duration, Instant};

use webcam2rtsp_media::audio::AudioSource;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let output = args.next().unwrap_or_else(|| "audio.raw".to_owned());
    let camera = args.next().unwrap_or_else(|| "Camera".to_owned());

    println!("input devices:");
    for name in webcam2rtsp_media::list_input_devices() {
        println!("  {name}");
    }

    let source = AudioSource::open(&camera, None)?;
    println!("recording from {}", source.device_name());
    let mut file = std::fs::File::create(&output)?;
    let started = Instant::now();
    let mut packets = 0_u32;

    while started.elapsed() < Duration::from_secs(3) {
        while let Some(packet) = source.try_next() {
            file.write_all(&packet.data)?;
            packets += 1;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    println!("wrote {packets} packets to {output}");
    Ok(())
}
