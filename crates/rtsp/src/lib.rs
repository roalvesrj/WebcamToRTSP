#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]
//! RTSP/RTSPS server with capability-token authentication.
//!
//! The server is transport-agnostic: the capture pipeline feeds Annex-B H.264
//! access units through [`StreamHandle::publish`], and the server handles SDP,
//! RTP packetization, RTCP sender reports, TCP interleaving, UDP unicast and
//! SRTP (SDES) for clients that ask for it.

#![warn(missing_docs)]

pub mod error;
pub mod request;
pub mod rtcp;
pub mod rtp;
pub mod sdp;
pub mod server;
pub mod srtp;
pub mod stream;
pub mod tls;

pub use error::RtspError;
pub use server::{Server, ServerConfig};
pub use srtp::CryptoOffer;
pub use stream::{
    AudioCodec, AudioFrame, AudioTrackInfo, EncodedFrame, H264_PAYLOAD_TYPE, PCMU_PAYLOAD_TYPE,
    PCMU_SAMPLE_RATE, StreamHandle, StreamSpec, VideoTrackInfo,
};
pub use tls::TlsMaterial;
