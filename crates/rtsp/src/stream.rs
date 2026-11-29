//! Per-camera stream registry, fan-out and GOP cache.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::broadcast;
use webcam2rtsp_core::StreamToken;

/// Default RTP payload type for H.264.
pub const H264_PAYLOAD_TYPE: u8 = 96;

/// Standard RTP payload type for G.711 µ-law.
pub const PCMU_PAYLOAD_TYPE: u8 = 0;

/// Wire sample rate for G.711 µ-law.
pub const PCMU_SAMPLE_RATE: u32 = 8_000;

/// Audio codecs advertised by this server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// G.711 µ-law.
    Pcmu,
}

impl AudioCodec {
    /// RTP encoding name used in `a=rtpmap`.
    #[must_use]
    pub fn rtp_name(self) -> &'static str {
        match self {
            Self::Pcmu => "PCMU",
        }
    }
}

/// Audio track description used in SDP and RTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioTrackInfo {
    /// RTP payload type (`0` for PCMU).
    pub payload_type: u8,
    /// Codec.
    pub codec: AudioCodec,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count.
    pub channels: u8,
}

impl AudioTrackInfo {
    /// PCMU (G.711 µ-law) at 8 kHz mono.
    #[must_use]
    pub fn pcmu() -> Self {
        Self {
            payload_type: PCMU_PAYLOAD_TYPE,
            codec: AudioCodec::Pcmu,
            sample_rate: PCMU_SAMPLE_RATE,
            channels: 1,
        }
    }
}

/// Maximum amount of video kept for fast client startup.
const GOP_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of frames kept for fast client startup.
const GOP_CACHE_FRAMES: usize = 120;

/// H.264 track description used in SDP and RTP.
#[derive(Debug, Clone)]
pub struct VideoTrackInfo {
    /// RTP payload type.
    pub payload_type: u8,
    /// Sequence parameter set, without start code.
    pub sps: Vec<u8>,
    /// Picture parameter set, without start code.
    pub pps: Vec<u8>,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Nominal frame rate.
    pub fps: u32,
}

impl VideoTrackInfo {
    /// Derives the `profile-level-id` SDP parameter from the SPS.
    #[must_use]
    pub fn profile_level_id(&self) -> String {
        if self.sps.len() >= 4 {
            format!("{:02x}{:02x}{:02x}", self.sps[1], self.sps[2], self.sps[3])
        } else {
            "42e01f".to_owned()
        }
    }
}

/// Everything needed to serve one camera.
#[derive(Debug, Clone)]
pub struct StreamSpec {
    /// Capability token that authenticates the URL.
    pub token: StreamToken,
    /// Friendly name shown in SDP and logs.
    pub name: String,
    /// Video track.
    pub video: VideoTrackInfo,
    /// Optional audio track.
    pub audio: Option<AudioTrackInfo>,
}

/// One encoded access unit.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// Annex-B access unit.
    pub data: Vec<u8>,
    /// Presentation timestamp in microseconds.
    pub pts_micros: u64,
    /// Whether the access unit contains an IDR slice.
    pub keyframe: bool,
}

/// One encoded audio packet.
#[derive(Debug, Clone)]
pub struct AudioFrame {
    /// Codec payload.
    pub data: Vec<u8>,
    /// Presentation timestamp in microseconds.
    pub pts_micros: u64,
}

struct GopCache {
    frames: VecDeque<Arc<EncodedFrame>>,
    bytes: usize,
}

impl GopCache {
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
        }
    }

    fn push(&mut self, frame: Arc<EncodedFrame>) {
        if frame.keyframe {
            self.frames.clear();
            self.bytes = 0;
        } else if self.frames.is_empty() {
            // Never start a cache on a P-frame.
            return;
        }

        self.bytes += frame.data.len();
        self.frames.push_back(frame);

        while self.frames.len() > GOP_CACHE_FRAMES || self.bytes > GOP_CACHE_BYTES {
            if let Some(removed) = self.frames.pop_front() {
                self.bytes = self.bytes.saturating_sub(removed.data.len());
                if removed.keyframe {
                    // A cache that lost its keyframe can never be useful;
                    // wait for the next IDR instead of serving undecodable
                    // P-frames.
                    self.frames.clear();
                    self.bytes = 0;
                    break;
                }
            }
        }
    }

    fn snapshot(&self) -> Vec<Arc<EncodedFrame>> {
        self.frames.iter().cloned().collect()
    }
}

pub(crate) struct StreamInner {
    spec: RwLock<StreamSpec>,
    sender: broadcast::Sender<Arc<EncodedFrame>>,
    audio_sender: broadcast::Sender<Arc<AudioFrame>>,
    gop: Mutex<GopCache>,
    audio_cache: Mutex<VecDeque<Arc<AudioFrame>>>,
    keyframe_requested: AtomicBool,
    online: AtomicBool,
    viewers: AtomicUsize,
}

/// Publisher side of a stream, handed to the capture pipeline.
#[derive(Clone)]
pub struct StreamHandle {
    pub(crate) inner: Arc<StreamInner>,
}

impl std::fmt::Debug for StreamHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamHandle")
            .field("name", &self.name())
            .field("online", &self.is_online())
            .finish_non_exhaustive()
    }
}

impl StreamHandle {
    pub(crate) fn new(spec: StreamSpec) -> Self {
        let (sender, _) = broadcast::channel(128);
        let (audio_sender, _) = broadcast::channel(64);
        Self {
            inner: Arc::new(StreamInner {
                spec: RwLock::new(spec),
                sender,
                audio_sender,
                gop: Mutex::new(GopCache::new()),
                audio_cache: Mutex::new(VecDeque::new()),
                keyframe_requested: AtomicBool::new(true),
                online: AtomicBool::new(false),
                viewers: AtomicUsize::new(0),
            }),
        }
    }

    /// Camera name.
    #[must_use]
    pub fn name(&self) -> String {
        self.inner
            .spec
            .read()
            .map(|spec| spec.name.clone())
            .unwrap_or_default()
    }

    /// Whether the capture pipeline is currently producing frames.
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.inner.online.load(Ordering::Relaxed)
    }

    /// Number of clients currently playing this stream.
    #[must_use]
    pub fn viewers(&self) -> usize {
        self.inner.viewers.load(Ordering::Relaxed)
    }

    /// Updates the video track parameters after a resolution or encoder change.
    pub fn update_video(&self, video: VideoTrackInfo) {
        if let Ok(mut spec) = self.inner.spec.write() {
            spec.video = video;
        }
    }

    /// Replaces the whole stream description.
    pub fn update_spec(&self, spec: StreamSpec) {
        if let Ok(mut current) = self.inner.spec.write() {
            *current = spec;
        }
    }

    /// Publishes one encoded access unit.
    pub fn publish(&self, frame: EncodedFrame) {
        if frame.data.is_empty() {
            return;
        }
        self.inner.online.store(true, Ordering::Relaxed);

        let shared = Arc::new(frame);
        if let Ok(mut cache) = self.inner.gop.lock() {
            cache.push(Arc::clone(&shared));
        }
        // A send error only means nobody is listening right now.
        let _ = self.inner.sender.send(shared);
    }

    /// Publishes one encoded audio packet.
    pub fn publish_audio(&self, frame: AudioFrame) {
        if frame.data.is_empty() {
            return;
        }
        let shared = Arc::new(frame);
        if let Ok(mut cache) = self.inner.audio_cache.lock() {
            cache.push_back(Arc::clone(&shared));
            while cache.len() > 50 {
                cache.pop_front();
            }
        }
        let _ = self.inner.audio_sender.send(shared);
    }

    /// Takes the pending keyframe request flag.
    #[must_use]
    pub fn take_keyframe_request(&self) -> bool {
        self.inner.keyframe_requested.swap(false, Ordering::AcqRel)
    }

    /// Marks the stream as offline; clients keep their session and wait.
    pub fn set_online(&self, online: bool) {
        self.inner.online.store(online, Ordering::Relaxed);
    }

    /// Snapshots the current description.
    #[must_use]
    pub fn spec(&self) -> StreamSpec {
        self.inner
            .spec
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Asks the capture pipeline for an IDR on the next frame.
    pub fn request_keyframe(&self) {
        self.inner.keyframe_requested.store(true, Ordering::Release);
    }

    pub(crate) fn subscribe(
        &self,
    ) -> (
        broadcast::Receiver<Arc<EncodedFrame>>,
        Vec<Arc<EncodedFrame>>,
    ) {
        // Snapshot first, then subscribe: a frame published in between is
        // either in the cache or in the receiver, never in both — otherwise the
        // client would decode the same access unit twice with two sequence
        // numbers.
        let snapshot = self
            .inner
            .gop
            .lock()
            .map(|cache| cache.snapshot())
            .unwrap_or_default();
        let receiver = self.inner.sender.subscribe();
        (receiver, snapshot)
    }

    pub(crate) fn subscribe_audio(
        &self,
    ) -> (broadcast::Receiver<Arc<AudioFrame>>, Vec<Arc<AudioFrame>>) {
        let snapshot = self
            .inner
            .audio_cache
            .lock()
            .map(|cache| cache.iter().cloned().collect())
            .unwrap_or_default();
        let receiver = self.inner.audio_sender.subscribe();
        (receiver, snapshot)
    }

    pub(crate) fn add_viewer(&self) {
        self.inner.viewers.fetch_add(1, Ordering::Relaxed);
    }
}

/// Decrements the viewer counter when a playback task ends.
pub(crate) struct ViewerGuard {
    inner: Arc<StreamInner>,
}

impl ViewerGuard {
    pub(crate) fn new(handle: &StreamHandle) -> Self {
        handle.add_viewer();
        Self {
            inner: Arc::clone(&handle.inner),
        }
    }
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        self.inner.viewers.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(token: &str) -> StreamSpec {
        StreamSpec {
            token: StreamToken::parse(token).expect("token"),
            name: "Test".to_owned(),
            video: VideoTrackInfo {
                payload_type: H264_PAYLOAD_TYPE,
                sps: vec![0x67, 0x42, 0xc0, 0x1e],
                pps: vec![0x68, 0xce],
                width: 1280,
                height: 720,
                fps: 30,
            },
            audio: None,
        }
    }

    fn frame(keyframe: bool, size: usize) -> EncodedFrame {
        EncodedFrame {
            data: vec![0; size],
            pts_micros: 0,
            keyframe,
        }
    }

    #[test]
    fn cache_starts_at_keyframe() {
        let handle = StreamHandle::new(spec("aaaaaaaa"));
        handle.publish(frame(false, 10));
        assert!(handle.subscribe().1.is_empty());

        handle.publish(frame(true, 10));
        handle.publish(frame(false, 10));
        assert_eq!(handle.subscribe().1.len(), 2);
    }

    #[test]
    fn cache_resets_on_new_keyframe() {
        let handle = StreamHandle::new(spec("aaaaaaaa"));
        handle.publish(frame(true, 10));
        handle.publish(frame(false, 10));
        handle.publish(frame(true, 10));
        assert_eq!(handle.subscribe().1.len(), 1);
    }

    #[test]
    fn keyframe_request_is_taken_once() {
        let handle = StreamHandle::new(spec("aaaaaaaa"));
        // New streams request the first frame as a keyframe.
        assert!(handle.take_keyframe_request());
        assert!(!handle.take_keyframe_request());
    }

    #[test]
    fn profile_level_id_comes_from_sps() {
        let info = spec("aaaaaaaa").video;
        assert_eq!(info.profile_level_id(), "42c01e");
    }
}
