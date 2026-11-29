//! Microphone capture with cpal and G.711 µ-law encoding.
//!
//! G.711 is used because it is universally supported by RTSP clients, needs no
//! external codec library, and is cheap on the CPU. Capture happens at the
//! device's native rate; a small linear resampler converts to 8 kHz mono.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{SampleFormat, StreamConfig};
use tracing::{info, warn};

use crate::error::{MediaError, Result};

/// Samples per 20 ms packet at 8 kHz.
const PCMU_FRAME_SAMPLES: usize = 160;
/// Wire sample rate.
pub const PCMU_SAMPLE_RATE: u32 = 8_000;
/// Duration represented by one packet, in microseconds.
const PACKET_MICROS: u64 = 20_000;

/// One encoded audio packet.
#[derive(Debug, Clone)]
pub struct AudioPacket {
    /// G.711 µ-law bytes.
    pub data: Vec<u8>,
    /// Presentation timestamp in microseconds.
    pub pts_micros: u64,
}

/// Opens the microphone and returns 20 ms µ-law packets.
pub struct AudioSource {
    rx: Receiver<AudioPacket>,
    device_name: String,
    stream: Option<cpal::Stream>,
    worker: Option<std::thread::JoinHandle<()>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for AudioSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioSource")
            .field("device", &self.device_name)
            .finish_non_exhaustive()
    }
}

impl AudioSource {
    /// Opens a microphone.
    ///
    /// When `configured` is set, it must match part of an input device name.
    /// Otherwise the device whose name contains the camera name is preferred,
    /// and the system default input is the last resort.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Device`] when no input device matches or the
    /// stream cannot be started.
    pub fn open(camera_name: &str, configured: Option<&str>) -> Result<Self> {
        let host = cpal::default_host();
        let device = pick_device(&host, camera_name, configured)?;
        let device_name = device_name(&device).unwrap_or_else(|| "Microphone".to_owned());

        let mut supported = device
            .supported_input_configs()
            .map_err(|error| MediaError::Device(format!("audio configs: {error}")))?
            .filter(|range| matches!(range.sample_format(), SampleFormat::F32 | SampleFormat::I16))
            .collect::<Vec<_>>();
        if supported.is_empty() {
            return Err(MediaError::Device(
                "microphone has no F32 or I16 input format".to_owned(),
            ));
        }
        supported.sort_by_key(|range| range.channels());
        let range = &supported[0];
        if range.max_sample_rate() < PCMU_SAMPLE_RATE {
            return Err(MediaError::Device(
                "microphone sample rate is below 8 kHz".to_owned(),
            ));
        }
        let sample_format = range.sample_format();
        let channels = range.channels();
        let input_rate = 48_000_u32.clamp(range.min_sample_rate(), range.max_sample_rate());
        let config = StreamConfig {
            channels,
            sample_rate: input_rate,
            buffer_size: cpal::BufferSize::Default,
        };

        let (mono_tx, mono_rx) = mpsc::sync_channel::<Vec<f32>>(64);
        let (packet_tx, packet_rx) = mpsc::sync_channel::<AudioPacket>(64);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let worker_stop = std::sync::Arc::clone(&stop);
        let worker = std::thread::Builder::new()
            .name("audio-encode".to_owned())
            .spawn(move || encode_loop(mono_rx, packet_tx, input_rate, worker_stop))
            .map_err(|error| MediaError::Device(format!("audio thread: {error}")))?;

        let callback_tx = mono_tx;
        let error_name = device_name.clone();
        let stream = device
            .build_input_stream_raw(
                config,
                sample_format,
                move |data, _info| {
                    let mono = downmix(data, sample_format, channels);
                    if !mono.is_empty() {
                        // Dropping audio is preferable to blocking the realtime
                        // callback thread if the encoder falls behind.
                        let _ = callback_tx.try_send(mono);
                    }
                },
                move |error| warn!(device = %error_name, %error, "audio capture error"),
                Some(Duration::from_millis(500)),
            )
            .map_err(|error| MediaError::Device(format!("open microphone: {error}")))?;
        stream
            .play()
            .map_err(|error| MediaError::Device(format!("start microphone: {error}")))?;

        info!(device = %device_name, input_rate, channels, "microphone opened");

        Ok(Self {
            rx: packet_rx,
            device_name,
            stream: Some(stream),
            worker: Some(worker),
            stop,
        })
    }

    /// Returns the next encoded packet without blocking.
    #[must_use]
    pub fn try_next(&self) -> Option<AudioPacket> {
        self.rx.try_recv().ok()
    }

    /// Device name as reported by the backend.
    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }
}

impl Drop for AudioSource {
    fn drop(&mut self) {
        // Closing the stream disconnects the capture callback, which closes the
        // encoder input. The flag guarantees the worker exits even if a backend
        // keeps the callback alive for a moment, and joining prevents a
        // lingering thread from holding the microphone across restarts.
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.stream = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Lists input device names for diagnostics and the dashboard.
#[must_use]
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    devices.filter_map(|device| device_name(&device)).collect()
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device
        .description()
        .ok()
        .map(|description| description.name().to_owned())
}

fn pick_device(
    host: &cpal::Host,
    camera_name: &str,
    configured: Option<&str>,
) -> Result<cpal::Device> {
    if configured.is_some_and(|value| value.eq_ignore_ascii_case("default")) {
        return host
            .default_input_device()
            .ok_or_else(|| MediaError::Device("no default microphone".to_owned()));
    }

    let devices = host
        .input_devices()
        .map_err(|error| MediaError::Device(format!("listing microphones: {error}")))?;
    let mut all = Vec::new();

    for device in devices {
        let Some(name) = device_name(&device) else {
            continue;
        };
        let normalized = name.to_ascii_lowercase();
        if let Some(configured) = configured {
            if !configured.is_empty() && normalized.contains(&configured.to_ascii_lowercase()) {
                return Ok(device);
            }
        } else if normalized.contains(&camera_name.to_ascii_lowercase()) {
            return Ok(device);
        }
        all.push(name);
    }

    if configured.is_some() {
        return Err(MediaError::Device(format!(
            "microphone not found; available: {}",
            all.join(", ")
        )));
    }

    // Deliberately do not fall back to the system default: recording the
    // desktop microphone because a virtual camera has no audio would be a
    // privacy surprise.
    Err(MediaError::Device(format!(
        "camera microphone not found; available: {}. Set audio.device = \"default\" or a device name to override",
        all.join(", ")
    )))
}

fn downmix(data: &cpal::Data, format: SampleFormat, channels: u16) -> Vec<f32> {
    let channels = usize::from(channels.max(1));
    let frames = data.bytes().len() / (format.sample_size() * channels);
    let mut out = Vec::with_capacity(frames);

    match format {
        SampleFormat::F32 => {
            let samples = data.as_slice::<f32>().unwrap_or_default();
            out.extend(
                samples
                    .chunks_exact(channels)
                    .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32),
            );
        }
        SampleFormat::I16 => {
            let samples = data.as_slice::<i16>().unwrap_or_default();
            out.extend(samples.chunks_exact(channels).map(|frame| {
                frame
                    .iter()
                    .map(|&sample| f32::from(sample) / 32_768.0)
                    .sum::<f32>()
                    / channels as f32
            }));
        }
        _ => {}
    }

    out
}

fn encode_loop(
    input: Receiver<Vec<f32>>,
    output: mpsc::SyncSender<AudioPacket>,
    input_rate: u32,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let step = f64::from(input_rate) / f64::from(PCMU_SAMPLE_RATE);
    let mut resampler = LinearResampler::new(step);
    let mut pending = Vec::with_capacity(PCMU_FRAME_SAMPLES * 4);
    // Timestamps follow the capture clock instead of a pure packet counter, so
    // a microphone stall does not shift audio against video forever. The
    // counter keeps packets ordered when the resampler emits a burst.
    let started = std::time::Instant::now();
    let mut next_timestamp = 0_u64;

    loop {
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        match input.recv_timeout(Duration::from_millis(500)) {
            Ok(samples) => resampler.push(&samples),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        resampler.drain_into(&mut pending);
        while pending.len() >= PCMU_FRAME_SAMPLES {
            let frame: Vec<f32> = pending.drain(..PCMU_FRAME_SAMPLES).collect();
            let data = frame.iter().map(|&sample| linear_to_ulaw(sample)).collect();
            let elapsed = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
            let timestamp = next_timestamp.max(elapsed.saturating_sub(PACKET_MICROS));
            next_timestamp = timestamp.wrapping_add(PACKET_MICROS);
            let packet = AudioPacket {
                data,
                pts_micros: timestamp,
            };
            if output.try_send(packet).is_err() {
                // Consumer is slow; drop this packet and let video continue.
            }
        }
    }
}

struct LinearResampler {
    input: VecDeque<f32>,
    position: f64,
    step: f64,
}

impl LinearResampler {
    fn new(step: f64) -> Self {
        Self {
            input: VecDeque::new(),
            position: 0.0,
            step,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        self.input.extend(samples.iter().copied());
    }

    fn drain_into(&mut self, out: &mut Vec<f32>) {
        if (self.step - 1.0).abs() < f64::EPSILON {
            out.extend(self.input.drain(..));
            self.position = 0.0;
            return;
        }

        while self.position + 1.0 < self.input.len() as f64 {
            let index = self.position as usize;
            let fraction = self.position - index as f64;
            let a = self.input[index];
            let b = self.input[index + 1];
            out.push(a + (b - a) * fraction as f32);
            self.position += self.step;
        }

        let consumed = (self.position as usize).min(self.input.len());
        self.input.drain(..consumed);
        self.position -= consumed as f64;
    }
}

/// Converts a mono floating-point sample to 8-bit µ-law.
#[must_use]
pub fn linear_to_ulaw(sample: f32) -> u8 {
    const BIAS: i32 = 0x84;
    const CLIP: i32 = 32_635;

    let sample = (sample.clamp(-1.0, 1.0) * 32_767.0) as i32;
    let sign = if sample < 0 { 0x80 } else { 0 };
    let mut magnitude = sample.unsigned_abs() as i32;
    if magnitude > CLIP {
        magnitude = CLIP;
    }
    magnitude += BIAS;

    let mut exponent = 7;
    let mut mask = 0x4000;
    while exponent > 0 && magnitude & mask == 0 {
        mask >>= 1;
        exponent -= 1;
    }
    let mantissa = (magnitude >> (exponent + 3)) & 0x0f;
    let compressed = sign | (exponent << 4) | mantissa;
    (!compressed) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ulaw_silence_is_the_expected_code() {
        // µ-law silence (zero) encodes to 0xFF.
        assert_eq!(linear_to_ulaw(0.0), 0xFF);
    }

    #[test]
    fn ulaw_extremes_are_distinct() {
        let loud_positive = linear_to_ulaw(1.0);
        let loud_negative = linear_to_ulaw(-1.0);
        assert_ne!(loud_positive, loud_negative);
        assert_eq!(loud_positive & 0x80, 0x80);
        assert_eq!(loud_negative & 0x80, 0);
    }

    #[test]
    fn resampler_preserves_duration() {
        let mut resampler = LinearResampler::new(6.0);
        let mut out = Vec::new();
        // 480 samples at 48 kHz = 10 ms = 80 samples at 8 kHz.
        resampler.push(&vec![0.5_f32; 480]);
        resampler.drain_into(&mut out);
        assert!(out.len().abs_diff(80) <= 1, "got {} samples", out.len());
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 0.001));
    }

    #[test]
    fn resampler_handles_multiple_chunks() {
        let mut resampler = LinearResampler::new(1.0);
        let mut out = Vec::new();
        for _ in 0..10 {
            resampler.push(&[0.25; 48]);
            resampler.drain_into(&mut out);
        }
        assert_eq!(out.len(), 480);
    }
}
