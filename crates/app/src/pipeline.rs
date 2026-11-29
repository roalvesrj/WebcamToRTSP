//! One capture thread per camera.
//!
//! The thread owns the blocking camera handle. It negotiates the format, builds
//! the encoder, waits until parameter sets are available, asks the supervisor to
//! register the RTSP stream, and then publishes frames forever.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};
use webcam2rtsp_core::h264;
use webcam2rtsp_core::{CameraConfig, CameraDescriptor, ControlDesc, ControlValue, StreamToken};
use webcam2rtsp_media::audio::AudioSource;
use webcam2rtsp_media::{
    CameraOptions, EncodedVideoFrame, FrameFormat, OpenH264Encoder, VideoEncoder, VideoSource,
    open_camera,
};
use webcam2rtsp_rtsp::{AudioFrame, AudioTrackInfo, EncodedFrame, StreamHandle, VideoTrackInfo};

/// Negotiated geometry reported to the dashboard.
#[derive(Debug, Clone, Copy)]
pub struct ActualVideo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Frame rate reported by the backend.
    pub fps: u32,
}

/// Messages sent from the capture thread to the supervisor.
pub enum Event {
    /// The encoder has parameter sets; the stream can now be advertised.
    Ready {
        camera_id: String,
        generation: u64,
        token: StreamToken,
        name: String,
        video: VideoTrackInfo,
        actual: ActualVideo,
        controls: Vec<ControlDesc>,
        audio: Option<AudioTrackInfo>,
        reply: mpsc::SyncSender<StreamHandle>,
    },
    /// Result of a control write.
    ControlResult {
        camera_id: String,
        generation: u64,
        control: String,
        error: Option<String>,
    },
    /// The capture thread stopped because of an error.
    Failed {
        camera_id: String,
        generation: u64,
        message: String,
    },
    /// The capture thread stopped normally.
    Stopped { camera_id: String, generation: u64 },
}

/// Commands accepted by a capture thread.
pub enum Command {
    /// Applies a camera control.
    SetControl { id: String, value: ControlValue },
    /// Stops the thread at the next frame boundary.
    Stop,
}

/// Starts a capture thread and returns its command channel.
pub fn spawn(
    camera_id: String,
    descriptor: CameraDescriptor,
    camera: CameraConfig,
    events: UnboundedSender<Event>,
    stop: Arc<AtomicBool>,
    generation: u64,
) -> Sender<Command> {
    let (command_tx, command_rx) = mpsc::channel();
    let thread_stop = Arc::clone(&stop);
    let thread_id = camera_id.clone();
    let events_for_error = events.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("camera-{camera_id}"))
        .spawn(move || {
            let result = run(
                &thread_id,
                generation,
                &descriptor,
                &camera,
                &events,
                &command_rx,
                &thread_stop,
            );
            match result {
                Ok(()) => {
                    let _ = events.send(Event::Stopped {
                        camera_id: thread_id,
                        generation,
                    });
                }
                Err(message) => {
                    let _ = events.send(Event::Failed {
                        camera_id: thread_id,
                        generation,
                        message,
                    });
                }
            }
        });
    if let Err(error) = spawned {
        warn!(%error, camera = %camera_id, "could not start capture thread");
        // Report the failure through the normal event path so the supervisor
        // retries the camera instead of leaving it stuck "unknown".
        let _ = events_for_error.send(Event::Failed {
            camera_id,
            generation,
            message: format!("could not start capture thread: {error}"),
        });
    }
    command_tx
}

fn run(
    camera_id: &str,
    generation: u64,
    descriptor: &CameraDescriptor,
    camera: &CameraConfig,
    events: &UnboundedSender<Event>,
    commands: &mpsc::Receiver<Command>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let options = CameraOptions {
        width: camera.video.width,
        height: camera.video.height,
        fps: camera.video.fps,
        // `auto` prefers a native H.264 stream and silently falls back to
        // encoding; `copy` requires it and fails below when unavailable.
        prefer_native_h264: matches!(
            camera.video.codec,
            webcam2rtsp_core::VideoCodec::Copy | webcam2rtsp_core::VideoCodec::Auto
        ),
    };
    let source = open_camera(descriptor, &options).map_err(|error| error.to_string())?;
    run_with_source(
        source, camera_id, generation, descriptor, camera, events, commands, stop,
    )
}

/// Runs the capture loop for an already opened source.
///
/// Split from [`run`] so tests can drive the loop with a fake [`VideoSource`]
/// instead of requiring a physical camera.
#[allow(clippy::too_many_arguments)]
fn run_with_source(
    mut source: Box<dyn VideoSource>,
    camera_id: &str,
    generation: u64,
    descriptor: &CameraDescriptor,
    camera: &CameraConfig,
    events: &UnboundedSender<Event>,
    commands: &mpsc::Receiver<Command>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let (width, height) = source.size();
    let fps = source.frame_rate().max(1);
    if matches!(camera.video.codec, webcam2rtsp_core::VideoCodec::Copy)
        && source.format() != FrameFormat::H264
    {
        return Err("video.codec = \"copy\" requires a camera with native H.264 output".to_owned());
    }
    let controls = source.controls().unwrap_or_default();
    info!(
        camera = %descriptor.name,
        width, height, fps,
        format = source.format().as_str(),
        controls = controls.len(),
        "capture started"
    );

    let passthrough = source.format() == FrameFormat::H264
        && matches!(
            camera.video.codec,
            webcam2rtsp_core::VideoCodec::Copy | webcam2rtsp_core::VideoCodec::Auto
        );
    let mut encoder = if passthrough {
        None
    } else {
        Some(
            OpenH264Encoder::new(
                width,
                height,
                fps,
                camera.video.bitrate_kbps,
                camera.video.gop_seconds,
            )
            .map_err(|error| error.to_string())?,
        )
    };

    apply_saved_controls(source.as_mut(), &controls, &camera.controls);

    let audio = if camera.audio.enabled {
        match AudioSource::open(&descriptor.name, camera.audio.device.as_deref()) {
            Ok(source) => {
                info!(camera = %descriptor.name, device = %source.device_name(), "audio capture started");
                Some(source)
            }
            Err(error) => {
                warn!(camera = %descriptor.name, %error, "microphone unavailable; continuing without audio");
                None
            }
        }
    } else {
        None
    };

    let mut handle: Option<StreamHandle> = None;
    let mut last_keyframe_request = Instant::now();
    let mut frames_since_keyframe = 0_u32;
    let mut stream_parameter_sets: Option<(Vec<u8>, Vec<u8>)> = None;

    loop {
        if stop.load(Ordering::Acquire) {
            if let Some(handle) = &handle {
                handle.set_online(false);
            }
            return Ok(());
        }

        while let Ok(command) = commands.try_recv() {
            match command {
                Command::SetControl { id, value } => {
                    let error = source
                        .set_control(&id, value)
                        .err()
                        .map(|error| error.to_string());
                    let _ = events.send(Event::ControlResult {
                        camera_id: camera_id.to_owned(),
                        generation,
                        control: id,
                        error,
                    });
                }
                Command::Stop => {
                    if let Some(handle) = &handle {
                        handle.set_online(false);
                    }
                    return Ok(());
                }
            }
        }

        let frame = match source.read_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                if let Some(handle) = &handle {
                    handle.set_online(false);
                }
                return Ok(());
            }
            Err(error) => {
                if let Some(handle) = &handle {
                    handle.set_online(false);
                }
                return Err(error.to_string());
            }
        };

        // Native H.264 may arrive as AVCC (length-prefixed); everything
        // downstream expects Annex-B. Normalizing before keyframe detection also
        // makes SPS/PPS extraction work on cameras that use AVCC.
        let passthrough: Option<Cow<'_, [u8]>> = encoder
            .is_none()
            .then(|| h264::normalize_access_unit(frame.data()));
        let keyframe_hint = passthrough.as_deref().is_some_and(h264::is_keyframe);
        let frame_pts = frame.pts();

        let mut encoded = match encoder.as_mut() {
            Some(encoder) => {
                if handle
                    .as_ref()
                    .is_some_and(StreamHandle::take_keyframe_request)
                {
                    encoder.request_keyframe();
                    last_keyframe_request = Instant::now();
                }
                match encoder.encode(&frame) {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        warn!(camera = %descriptor.name, %error, "encode failed");
                        frames_since_keyframe = 0;
                        continue;
                    }
                }
            }
            None => EncodedVideoFrame {
                data: passthrough.map(Cow::into_owned).unwrap_or_default(),
                pts: frame_pts,
                keyframe: keyframe_hint,
            },
        };

        // Keep SPS/PPS in-band on every keyframe. Some passthrough cameras only
        // send them once, which breaks clients that join later or reconnect.
        if encoded.keyframe
            && let Some((sps, pps)) = &stream_parameter_sets
            && !h264::has_parameter_sets(&encoded.data)
        {
            encoded.data = h264::prepend_parameter_sets(&encoded.data, sps, pps);
        }

        if encoded.keyframe {
            frames_since_keyframe = 0;
        } else {
            frames_since_keyframe = frames_since_keyframe.saturating_add(1);
        }

        if handle.is_none() {
            let parameter_sets = match encoder.as_ref() {
                Some(encoder) => {
                    let (sps, pps) = encoder.parameter_sets();
                    sps.zip(pps).map(|(sps, pps)| (sps.to_vec(), pps.to_vec()))
                }
                None => {
                    let (sps, pps) = h264::parameter_sets(&encoded.data);
                    sps.zip(pps)
                }
            };
            let Some((sps, pps)) = parameter_sets else {
                debug!(camera = %descriptor.name, "waiting for SPS/PPS");
                continue;
            };
            if !encoded.keyframe {
                debug!(camera = %descriptor.name, "waiting for the first keyframe");
                continue;
            }

            stream_parameter_sets = Some((sps.clone(), pps.clone()));
            let video = VideoTrackInfo {
                payload_type: webcam2rtsp_rtsp::H264_PAYLOAD_TYPE,
                sps,
                pps,
                width,
                height,
                fps,
            };
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            let actual = ActualVideo { width, height, fps };
            let sent = events.send(Event::Ready {
                camera_id: camera_id.to_owned(),
                generation,
                token: camera.token.clone(),
                name: camera.name.clone(),
                video,
                actual,
                controls: controls.clone(),
                audio: audio.as_ref().map(|_| AudioTrackInfo::pcmu()),
                reply: reply_tx,
            });
            if sent.is_err() {
                return Ok(());
            }
            let Ok(stream_handle) = reply_rx.recv_timeout(Duration::from_secs(5)) else {
                return Err("supervisor did not register the stream".to_owned());
            };
            stream_handle.set_online(true);
            handle = Some(stream_handle);
            info!(camera = %descriptor.name, "stream registered");
        }

        if let Some(handle) = &handle {
            if frames_since_keyframe > fps * camera.video.gop_seconds.max(1)
                && last_keyframe_request.elapsed() > Duration::from_secs(1)
            {
                handle.request_keyframe();
                last_keyframe_request = Instant::now();
            }
            handle.publish(EncodedFrame {
                data: encoded.data,
                pts_micros: u64::try_from(encoded.pts.as_micros()).unwrap_or(0),
                keyframe: encoded.keyframe,
            });

            if let Some(audio) = &audio {
                while let Some(packet) = audio.try_next() {
                    handle.publish_audio(AudioFrame {
                        data: packet.data,
                        pts_micros: packet.pts_micros,
                    });
                }
            }
        }
    }
}

fn apply_saved_controls(
    source: &mut dyn VideoSource,
    controls: &[ControlDesc],
    saved: &std::collections::BTreeMap<String, i64>,
) {
    for (id, value) in saved {
        let Some(description) = controls.iter().find(|control| control.id == *id) else {
            continue;
        };
        let value = match description.kind {
            webcam2rtsp_core::ControlKind::Boolean { .. } => ControlValue::Boolean(*value != 0),
            webcam2rtsp_core::ControlKind::Integer { .. }
            | webcam2rtsp_core::ControlKind::Menu { .. } => ControlValue::Integer(*value),
            webcam2rtsp_core::ControlKind::Button => continue,
        };
        let _ = source.set_control(id, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    use webcam2rtsp_core::Backend;
    use webcam2rtsp_media::{MediaError, VideoFrame};
    use webcam2rtsp_rtsp::{Server, ServerConfig, StreamSpec};

    /// Deterministic H.264-producing source; no hardware involved.
    struct FakeSource {
        descriptor: CameraDescriptor,
        sent: usize,
    }

    impl VideoSource for FakeSource {
        fn descriptor(&self) -> &CameraDescriptor {
            &self.descriptor
        }

        fn format(&self) -> FrameFormat {
            FrameFormat::H264
        }

        fn size(&self) -> (u32, u32) {
            (640, 360)
        }

        fn frame_rate(&self) -> u32 {
            30
        }

        fn read_frame(&mut self) -> std::result::Result<Option<VideoFrame>, MediaError> {
            self.sent += 1;
            if self.sent > 8 {
                std::thread::sleep(Duration::from_millis(10));
                return Ok(None);
            }
            let mut data = Vec::new();
            for nal in [&[0x67, 0x42, 0xc0, 0x1e][..], &[0x68, 0xce][..]] {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(nal);
            }
            data.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x01, 0x02]);
            VideoFrame::new(
                data,
                FrameFormat::H264,
                640,
                360,
                0,
                Duration::from_millis(33),
            )
            .map(Some)
        }

        fn controls(&mut self) -> std::result::Result<Vec<ControlDesc>, MediaError> {
            Ok(Vec::new())
        }

        fn set_control(
            &mut self,
            _id: &str,
            _value: ControlValue,
        ) -> std::result::Result<(), MediaError> {
            Ok(())
        }
    }

    #[test]
    fn registers_the_stream_and_publishes_frames() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let server = runtime
            .block_on(Server::bind(ServerConfig::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                0,
            )))
            .expect("bind");

        let descriptor = CameraDescriptor::new("Fake", "fake-identity", "/dev/null", Backend::V4l2);
        let mut camera = CameraConfig::from_descriptor(&descriptor).expect("config");
        camera.audio.enabled = false;
        camera.video.codec = webcam2rtsp_core::VideoCodec::Auto;

        let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_commands_tx, commands_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));

        let thread_descriptor = descriptor.clone();
        let thread_camera = camera.clone();
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            run_with_source(
                Box::new(FakeSource {
                    descriptor: thread_descriptor.clone(),
                    sent: 0,
                }),
                "fake-identity",
                1,
                &thread_descriptor,
                &thread_camera,
                &events_tx,
                &commands_rx,
                &thread_stop,
            )
        });

        let event = events_rx.blocking_recv().expect("ready event");
        let Event::Ready {
            token,
            video,
            reply,
            ..
        } = event
        else {
            panic!("expected a Ready event");
        };
        assert_eq!(video.sps, vec![0x67, 0x42, 0xc0, 0x1e]);

        let spec = StreamSpec {
            token,
            name: "Fake".to_owned(),
            video,
            audio: None,
        };
        let handle = server.add_stream(spec).expect("register stream");
        reply.send(handle.clone()).expect("reply to the pipeline");

        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_online() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(handle.is_online(), "pipeline never published a frame");

        stop.store(true, Ordering::Release);
        let result = thread.join().expect("pipeline thread");
        assert!(result.is_ok(), "pipeline failed: {:?}", result.err());
    }
}
