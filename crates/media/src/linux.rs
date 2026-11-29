//! Linux capture through V4L2.
//!
//! The V4L2 mmap stream is self-referential (mapped buffers borrow the device),
//! so it is kept inside a dedicated worker thread. The [`VideoSource`] that the
//! pipeline sees is a thin channel endpoint: frames flow out, control commands
//! flow in. Controls are applied by a second thread so a slow `VIDIOC_S_CTRL`
//! never stalls frame delivery.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use tracing::{debug, warn};
use v4l::buffer::Type;
use v4l::control::{
    Control as V4lControl, Description as V4lDescription, MenuItem, Type as V4lControlType,
    Value as V4lValue,
};
use v4l::format::{Format, FourCC};
use v4l::io::traits::CaptureStream;
use v4l::prelude::{Device, MmapStream};
use v4l::video::Capture as _;
use v4l::video::capture::Parameters;
use webcam2rtsp_core::slug::slugify_limited;
use webcam2rtsp_core::{
    Backend, CameraDescriptor, ControlDesc, ControlGroup, ControlKind, ControlValue, MenuEntry,
};

use crate::capture::{CameraOptions, VideoSource};
use crate::error::{MediaError, Result};
use crate::frame::{FrameFormat, VideoFrame};

/// Devices are enumerated by scanning this directory.
const DEV_DIR: &str = "/dev";
/// Stable device links maintained by udev.
const BY_ID_DIR: &str = "/dev/v4l/by-id";
/// How long a control write may take before it is reported as a failure.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to wait for a frame before declaring the camera stalled.
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Poll interval used by the V4L2 worker; bounds the shutdown latency.
const POLL_TIMEOUT: Duration = Duration::from_millis(250);

pub fn enumerate_cameras() -> Result<Vec<CameraDescriptor>> {
    let by_id = by_id_map();
    let mut cameras = Vec::new();

    let entries = match std::fs::read_dir(DEV_DIR) {
        Ok(entries) => entries,
        Err(error) => {
            return Err(MediaError::Device(format!(
                "cannot read {DEV_DIR}: {error}"
            )));
        }
    };

    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("video"))
        })
        .collect();
    paths.sort();

    for path in paths {
        let Ok(device) = Device::with_path(&path) else {
            continue;
        };
        let Ok(caps) = device.query_caps() else {
            continue;
        };
        let capture = caps
            .capabilities
            .contains(v4l::capability::Flags::VIDEO_CAPTURE)
            || caps
                .capabilities
                .contains(v4l::capability::Flags::VIDEO_CAPTURE_MPLANE);
        if !capture {
            continue;
        }

        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let identity = by_id
            .get(&canonical)
            .cloned()
            .unwrap_or_else(|| canonical.display().to_string());
        let name = caps.card.trim();
        let name = if name.is_empty() {
            path.file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("Camera")
                .to_owned()
        } else {
            name.to_owned()
        };

        cameras.push(CameraDescriptor::new(
            name,
            identity,
            canonical.display().to_string(),
            Backend::V4l2,
        ));
    }

    Ok(cameras)
}

fn by_id_map() -> HashMap<PathBuf, String> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(BY_ID_DIR) else {
        return map;
    };
    for entry in entries.flatten() {
        let link = entry.path();
        let Ok(target) = std::fs::read_link(&link) else {
            continue;
        };
        let resolved = if target.is_absolute() {
            target
        } else {
            link.parent()
                .map_or(target.clone(), |parent| parent.join(target))
        };
        if let Ok(canonical) = std::fs::canonicalize(resolved) {
            let name = link
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_owned();
            map.insert(canonical, name);
        }
    }
    map
}

struct WorkerInfo {
    format: FrameFormat,
    width: u32,
    height: u32,
    fps: u32,
    controls: Vec<ControlDesc>,
    control_ids: HashMap<String, u32>,
}

/// A control write delegated to the control thread.
struct ControlRequest {
    id: u32,
    value: ControlValue,
    reply: SyncSender<std::result::Result<(), String>>,
}

pub fn open_camera(
    descriptor: &CameraDescriptor,
    options: &CameraOptions,
) -> Result<Box<dyn VideoSource>> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (frame_tx, frame_rx) = mpsc::sync_channel(2);
    let (control_tx, control_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));

    let worker_descriptor = descriptor.clone();
    let worker_options = options.clone();
    let worker_stop = Arc::clone(&stop);
    let worker = std::thread::Builder::new()
        .name(format!("v4l-{}", descriptor.id))
        .spawn(move || {
            worker(
                worker_descriptor,
                worker_options,
                ready_tx,
                frame_tx,
                control_rx,
                worker_stop,
            );
        })
        .map_err(|error| MediaError::Device(format!("cannot start capture thread: {error}")))?;

    let info = match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(info) => info.map_err(MediaError::Device)?,
        Err(error) => {
            stop.store(true, Ordering::Release);
            let _ = worker.join();
            return Err(MediaError::Device(format!("camera did not start: {error}")));
        }
    };

    Ok(Box::new(LinuxSource {
        descriptor: descriptor.clone(),
        format: info.format,
        width: info.width,
        height: info.height,
        fps: info.fps,
        controls: info.controls,
        control_ids: info.control_ids,
        frame_rx,
        control_tx: Some(control_tx),
        stop,
        worker: Some(worker),
    }))
}

struct LinuxSource {
    descriptor: CameraDescriptor,
    format: FrameFormat,
    width: u32,
    height: u32,
    fps: u32,
    controls: Vec<ControlDesc>,
    control_ids: HashMap<String, u32>,
    frame_rx: mpsc::Receiver<VideoFrame>,
    control_tx: Option<mpsc::Sender<ControlRequest>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl VideoSource for LinuxSource {
    fn descriptor(&self) -> &CameraDescriptor {
        &self.descriptor
    }

    fn format(&self) -> FrameFormat {
        self.format
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn frame_rate(&self) -> u32 {
        self.fps
    }

    fn read_frame(&mut self) -> Result<Option<VideoFrame>> {
        match self.frame_rx.recv_timeout(FRAME_TIMEOUT) {
            Ok(frame) => Ok(Some(frame)),
            Err(RecvTimeoutError::Timeout) => Err(MediaError::Device(
                "camera stopped delivering frames".to_owned(),
            )),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
        }
    }

    fn controls(&mut self) -> Result<Vec<ControlDesc>> {
        Ok(self.controls.clone())
    }

    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()> {
        let Some(control_id) = self.control_ids.get(id).copied() else {
            return Err(MediaError::Control(format!("unknown control '{id}'")));
        };
        let Some(description) = self.controls.iter().find(|control| control.id == id) else {
            return Err(MediaError::Control(format!("unknown control '{id}'")));
        };
        if description.read_only || description.inactive {
            return Err(MediaError::Control(format!(
                "control '{id}' is not writable"
            )));
        }
        if let ControlValue::Integer(raw) = value
            && description.clamp(raw).is_none()
        {
            return Err(MediaError::Control(format!(
                "value {raw} is outside the range of '{id}'"
            )));
        }

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.control_tx
            .as_ref()
            .ok_or_else(|| MediaError::Device("camera controls are unavailable".to_owned()))?
            .send(ControlRequest {
                id: control_id,
                value,
                reply: reply_tx,
            })
            .map_err(|_| MediaError::Device("control thread is gone".to_owned()))?;
        match reply_rx.recv_timeout(CONTROL_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(message)) => Err(MediaError::Control(message)),
            Err(_) => Err(MediaError::Device("control change timed out".to_owned())),
        }
    }
}

impl Drop for LinuxSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Dropping the command sender ends the control thread.
        self.control_tx = None;
        if let Some(worker) = self.worker.take() {
            // The worker polls with POLL_TIMEOUT, so this is bounded.
            let _ = worker.join();
        }
    }
}

fn worker(
    descriptor: CameraDescriptor,
    options: CameraOptions,
    ready: SyncSender<std::result::Result<WorkerInfo, String>>,
    frames: SyncSender<VideoFrame>,
    controls: mpsc::Receiver<ControlRequest>,
    stop: Arc<AtomicBool>,
) {
    match start_worker(&descriptor, &options, &ready, &frames, controls, &stop) {
        Ok(()) => {}
        Err(error) => {
            // If `ready` was already sent, the pipeline will see the channel
            // close; the error is still logged for diagnostics.
            let _ = ready.try_send(Err(error));
        }
    }
}

fn start_worker(
    descriptor: &CameraDescriptor,
    options: &CameraOptions,
    ready: &SyncSender<std::result::Result<WorkerInfo, String>>,
    frames: &SyncSender<VideoFrame>,
    commands: mpsc::Receiver<ControlRequest>,
    stop: &AtomicBool,
) -> std::result::Result<(), String> {
    let device = Device::with_path(&descriptor.path)
        .map_err(|error| format!("open {}: {error}", descriptor.path))?;

    let format = choose_format(&device, options).map_err(|error| error.to_string())?;
    let _ = device.set_params(&Parameters::with_fps(options.fps));
    let fps = device
        .params()
        .ok()
        .and_then(|params| {
            let numerator = params.interval.numerator;
            let denominator = params.interval.denominator;
            (numerator > 0).then(|| (denominator / numerator).max(1))
        })
        .unwrap_or(options.fps);

    let frame_format = match format.fourcc.to_string().as_str() {
        "NV12" => FrameFormat::Nv12,
        "YUYV" => FrameFormat::Yuyv,
        "MJPG" => FrameFormat::Mjpeg,
        "H264" => FrameFormat::H264,
        other => return Err(format!("unsupported pixel format {other}")),
    };

    // A second device handle owns the controls, so `VIDIOC_S_CTRL` does not
    // block the capture stream. Descriptions are read before the stream starts.
    let control_device = Device::with_path(&descriptor.path).ok();
    let (control_descriptions, control_ids) = control_device
        .as_ref()
        .map(describe_controls)
        .unwrap_or_default();
    if let Some(control_device) = control_device {
        let name = format!("v4l-controls-{}", descriptor.id);
        std::thread::Builder::new()
            .name(name)
            .spawn(move || control_thread(control_device, commands))
            .map_err(|error| format!("cannot start control thread: {error}"))?;
    }

    let mut stream = MmapStream::with_buffers(&device, Type::VideoCapture, 4)
        .map_err(|error| format!("start V4L2 stream: {error}"))?;
    stream.set_timeout(POLL_TIMEOUT);

    let info = WorkerInfo {
        format: frame_format,
        width: format.width,
        height: format.height,
        fps,
        controls: control_descriptions,
        control_ids,
    };
    ready
        .send(Ok(info))
        .map_err(|_| "pipeline closed before capture started".to_owned())?;

    let mut first = true;
    let started = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }

        match stream.next() {
            Ok((buffer, metadata)) => {
                let used = if metadata.bytesused == 0 {
                    buffer.len()
                } else {
                    metadata.bytesused as usize
                };
                let used = used.min(buffer.len());
                let pts = if metadata.timestamp.sec == 0 && metadata.timestamp.usec == 0 {
                    // Some drivers leave the buffer timestamp unset.
                    started.elapsed()
                } else {
                    Duration::from_secs(metadata.timestamp.sec.max(0) as u64)
                        + Duration::from_micros(metadata.timestamp.usec.max(0) as u64)
                };

                match VideoFrame::new(
                    buffer[..used].to_vec(),
                    frame_format,
                    format.width,
                    format.height,
                    format.stride as usize,
                    pts,
                ) {
                    Ok(frame) => {
                        if frames.try_send(frame).is_err() && first {
                            debug!(camera = %descriptor.name, "frame consumer is not ready");
                        }
                        first = false;
                    }
                    Err(error) => {
                        warn!(camera = %descriptor.name, %error, "invalid frame from V4L2");
                    }
                }
            }
            Err(error) => {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if error.kind() == std::io::ErrorKind::TimedOut {
                    continue;
                }
                return Err(format!("capture failed: {error}"));
            }
        }
    }
}

fn control_thread(device: Device, commands: mpsc::Receiver<ControlRequest>) {
    for request in commands {
        let result = apply_control(&device, request.id, request.value);
        let _ = request.reply.send(result);
    }
}

fn choose_format(device: &Device, options: &CameraOptions) -> std::io::Result<Format> {
    let mut candidates: Vec<&[u8; 4]> = Vec::with_capacity(4);
    if options.prefer_native_h264 {
        candidates.push(b"H264");
    }
    candidates.extend([b"NV12", b"YUYV", b"MJPG"]);

    let mut last_error = None;
    for fourcc in candidates {
        let wanted = Format::new(options.width, options.height, FourCC::new(fourcc));
        match device.set_format(&wanted) {
            Ok(actual) if actual.fourcc.to_string() == String::from_utf8_lossy(fourcc) => {
                return Ok(actual);
            }
            Ok(_) => {
                last_error = Some(std::io::Error::other("driver picked another format"));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::other(if options.prefer_native_h264 {
            "no supported pixel format (H264, NV12, YUYV, MJPG)"
        } else {
            "no supported pixel format (NV12, YUYV, MJPG)"
        })
    }))
}

fn describe_controls(device: &Device) -> (Vec<ControlDesc>, HashMap<String, u32>) {
    let descriptions = match device.query_controls() {
        Ok(descriptions) => descriptions,
        Err(error) => {
            debug!(%error, "camera does not expose V4L2 controls");
            return (Vec::new(), HashMap::new());
        }
    };

    let mut controls = Vec::with_capacity(descriptions.len());
    let mut ids = HashMap::new();

    for description in descriptions {
        let current = device
            .control(description.id)
            .ok()
            .and_then(|control| match control.value {
                v4l::control::Value::Integer(value) => Some(value),
                v4l::control::Value::Boolean(value) => Some(i64::from(value)),
                _ => None,
            });
        if let Some(control) = map_control(&description, &mut ids, current) {
            controls.push(control);
        }
    }

    (controls, ids)
}

fn map_control(
    description: &V4lDescription,
    ids: &mut HashMap<String, u32>,
    current: Option<i64>,
) -> Option<ControlDesc> {
    let label = description.name.trim().to_owned();
    let base_id = slugify_limited(&label, 64, "control");
    let mut id = base_id.clone();
    let mut suffix = 2_u32;
    while ids.contains_key(&id) {
        id = format!("{base_id}-{suffix}");
        suffix += 1;
    }

    let kind = match description.typ {
        V4lControlType::Integer | V4lControlType::Integer64 => ControlKind::Integer {
            min: description.minimum,
            max: description.maximum,
            step: i64::try_from(description.step).unwrap_or(1),
            default: current.unwrap_or(description.default),
        },
        V4lControlType::Boolean => ControlKind::Boolean {
            default: current.map_or(description.default != 0, |value| value != 0),
        },
        V4lControlType::Menu | V4lControlType::IntegerMenu => {
            let entries: Vec<MenuEntry> = description
                .items
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|(index, item)| {
                            // `Menu` values are item indices; `IntegerMenu`
                            // values are the driver-defined integers.
                            let value = match (description.typ, item) {
                                (V4lControlType::Menu, _) => i64::from(*index),
                                (V4lControlType::IntegerMenu, MenuItem::Value(value)) => *value,
                                _ => return None,
                            };
                            Some(MenuEntry {
                                value,
                                label: item.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if entries.is_empty() {
                return None;
            }
            ControlKind::Menu {
                entries,
                default: current.unwrap_or(description.default),
            }
        }
        V4lControlType::Button => ControlKind::Button,
        _ => return None,
    };

    ids.insert(id.clone(), description.id);
    Some(ControlDesc {
        id,
        label,
        group: group_for(&description.name),
        kind,
        read_only: description.flags.contains(v4l::control::Flags::READ_ONLY),
        inactive: description.flags.contains(v4l::control::Flags::DISABLED),
    })
}

fn group_for(name: &str) -> ControlGroup {
    let name = name.to_ascii_lowercase();
    if name.contains("led") || name.contains("flash") || name.contains("torch") {
        ControlGroup::Led
    } else if [
        "pan",
        "tilt",
        "zoom",
        "focus",
        "exposure",
        "iris",
        "autofocus",
    ]
    .iter()
    .any(|needle| name.contains(needle))
    {
        ControlGroup::Camera
    } else if [
        "brightness",
        "contrast",
        "saturation",
        "hue",
        "gamma",
        "sharpness",
        "white balance",
        "backlight",
        "gain",
    ]
    .iter()
    .any(|needle| name.contains(needle))
    {
        ControlGroup::Image
    } else {
        ControlGroup::Other
    }
}

fn apply_control(device: &Device, id: u32, value: ControlValue) -> std::result::Result<(), String> {
    let value = match value {
        ControlValue::Integer(value) => V4lValue::Integer(value),
        ControlValue::Boolean(value) => V4lValue::Boolean(value),
    };
    device
        .set_control(V4lControl { id, value })
        .map_err(|error| format!("V4L2 rejected the value: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_control_names() {
        assert_eq!(
            slugify_limited("White Balance Temperature", 64, "control"),
            "white-balance-temperature"
        );
        assert_eq!(slugify_limited("LED1 Mode", 64, "control"), "led1-mode");
        assert_eq!(slugify_limited("", 64, "control"), "control");
    }

    #[test]
    fn groups_led_controls() {
        assert_eq!(group_for("LED1 Mode"), ControlGroup::Led);
        assert_eq!(group_for("Flash Torch"), ControlGroup::Led);
        assert_eq!(group_for("Focus, Absolute"), ControlGroup::Camera);
        assert_eq!(group_for("Brightness"), ControlGroup::Image);
    }
}
