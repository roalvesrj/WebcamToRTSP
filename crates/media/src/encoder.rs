//! H.264 encoding through OpenH264.

use std::time::Duration;

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, UsageType,
};
use openh264::formats::YUVSlices;

use crate::error::{MediaError, Result};
use crate::frame::VideoFrame;
use crate::h264;

/// One encoded access unit in Annex-B format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    /// Annex-B access unit, including start codes.
    pub data: Vec<u8>,
    /// Presentation timestamp copied from the source frame.
    pub pts: Duration,
    /// Whether the access unit contains an IDR slice.
    pub keyframe: bool,
}

/// Encoder abstraction used by the streaming pipeline.
pub trait VideoEncoder: Send {
    /// Encodes one raw frame.
    ///
    /// # Errors
    ///
    /// Returns a [`MediaError`] for malformed or unsupported input.
    fn encode(&mut self, frame: &VideoFrame) -> Result<EncodedVideoFrame>;

    /// Requests an IDR on the next encoded frame.
    fn request_keyframe(&mut self);

    /// Returns the most recent SPS and PPS payloads, when known.
    fn parameter_sets(&self) -> (Option<&[u8]>, Option<&[u8]>);
}

/// OpenH264 software encoder configured for low-latency camera capture.
pub struct OpenH264Encoder {
    inner: Encoder,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    force_keyframe: bool,
}

impl std::fmt::Debug for OpenH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenH264Encoder")
            .field("has_sps", &self.sps.is_some())
            .field("has_pps", &self.pps.is_some())
            .field("force_keyframe", &self.force_keyframe)
            .finish_non_exhaustive()
    }
}

impl OpenH264Encoder {
    /// Creates an encoder for the given geometry and target bitrate.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Unsupported`] for invalid geometry and
    /// [`MediaError::Encoder`] when OpenH264 cannot be initialized.
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        gop_seconds: u32,
    ) -> Result<Self> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::Unsupported(format!(
                "H.264 requires non-zero even dimensions, got {width}x{height}"
            )));
        }
        if fps == 0 {
            return Err(MediaError::Unsupported("fps must be non-zero".to_owned()));
        }

        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_kbps.saturating_mul(1000)))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(
                fps.saturating_mul(gop_seconds).max(1),
            ))
            .usage_type(UsageType::CameraVideoRealTime)
            .complexity(Complexity::Low)
            .profile(Profile::Baseline)
            .num_threads(1);

        let inner = Encoder::with_api_config(OpenH264API::from_source(), config)
            .map_err(|error| MediaError::Encoder(error.to_string()))?;

        Ok(Self {
            inner,
            sps: None,
            pps: None,
            force_keyframe: true,
        })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn encode(&mut self, frame: &VideoFrame) -> Result<EncodedVideoFrame> {
        let i420 = frame.to_i420()?;
        let width = i420.width() as usize;
        let height = i420.height() as usize;

        let source = YUVSlices::new(
            (i420.y(), i420.u(), i420.v()),
            (width, height),
            (width, width / 2, width / 2),
        );

        if self.force_keyframe {
            self.inner.force_intra_frame();
            self.force_keyframe = false;
        }

        let bitstream = self
            .inner
            .encode(&source)
            .map_err(|error| MediaError::Encoder(error.to_string()))?;
        let mut data = bitstream.to_vec();

        let (sps, pps) = h264::parameter_sets(&data);
        if sps.is_some() {
            self.sps = sps;
        }
        if pps.is_some() {
            self.pps = pps;
        }

        let keyframe = h264::is_keyframe(&data);
        if keyframe
            && !h264::has_parameter_sets(&data)
            && let (Some(sps), Some(pps)) = (&self.sps, &self.pps)
        {
            data = h264::prepend_parameter_sets(&data, sps, pps);
        }

        Ok(EncodedVideoFrame {
            data,
            pts: frame.pts(),
            keyframe,
        })
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn parameter_sets(&self) -> (Option<&[u8]>, Option<&[u8]>) {
        (self.sps.as_deref(), self.pps.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FrameFormat, VideoFrame};

    fn gradient(width: u32, height: u32) -> VideoFrame {
        let mut y = Vec::with_capacity((width * height) as usize);
        for row in 0..height {
            for column in 0..width {
                y.push(((row * 3 + column * 2) % 255) as u8);
            }
        }
        let uv = vec![128_u8; (width * height) as usize / 2];
        let mut data = y;
        data.extend_from_slice(&uv);
        VideoFrame::new(
            data,
            FrameFormat::Nv12,
            width,
            height,
            width as usize,
            Duration::ZERO,
        )
        .expect("frame")
    }

    #[test]
    fn first_frame_is_a_keyframe_with_parameter_sets() {
        let mut encoder = OpenH264Encoder::new(64, 64, 30, 800, 2).expect("encoder");
        let frame = gradient(64, 64);
        let encoded = encoder.encode(&frame).expect("encode");
        assert!(encoded.keyframe);
        assert!(h264::has_parameter_sets(&encoded.data));
        let (sps, pps) = encoder.parameter_sets();
        assert!(sps.is_some());
        assert!(pps.is_some());
    }

    #[test]
    fn subsequent_frames_are_not_keyframes() {
        let mut encoder = OpenH264Encoder::new(64, 64, 30, 800, 2).expect("encoder");
        let frame = gradient(64, 64);
        let _first = encoder.encode(&frame).expect("first");
        let second = encoder.encode(&frame).expect("second");
        assert!(!second.keyframe);
    }

    #[test]
    fn rejects_odd_dimensions() {
        assert!(OpenH264Encoder::new(63, 64, 30, 800, 2).is_err());
    }
}
