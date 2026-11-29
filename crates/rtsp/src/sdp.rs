//! SDP generation for the camera tracks.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::srtp::CryptoOffer;
use crate::stream::StreamSpec;

/// Builds the SDP answer returned by DESCRIBE.
///
/// Each media section gets its own SDES key. Sharing one key between the video
/// and audio tracks works with the current SRTP stack (the key derivation
/// includes the SSRC) but is discouraged by RFC 3711 and confuses clients that
/// keep one context per media section.
#[must_use]
pub fn build(
    spec: &StreamSpec,
    session_id: u64,
    host: &str,
    video_crypto: Option<&CryptoOffer>,
    audio_crypto: Option<&CryptoOffer>,
) -> String {
    let name = sanitize_text(&spec.name);
    let video = &spec.video;
    let payload_type = video.payload_type;
    let sps = BASE64.encode(&video.sps);
    let pps = BASE64.encode(&video.pps);
    let family = if host.contains(':') { "IP6" } else { "IP4" };
    let connection_address = if family == "IP6" { "::" } else { "0.0.0.0" };

    let mut sdp = String::with_capacity(512);
    sdp.push_str("v=0\r\n");
    sdp.push_str(&format!("o=- {session_id} 1 IN {family} {host}\r\n"));
    sdp.push_str(&format!("s={name}\r\n"));
    sdp.push_str(&format!("c=IN {family} {connection_address}\r\n"));
    sdp.push_str("t=0 0\r\n");
    sdp.push_str("a=tool:webcam2rtsp\r\n");
    sdp.push_str("a=type:broadcast\r\n");
    sdp.push_str("a=control:*\r\n");
    sdp.push_str(&format!("m=video 0 RTP/AVP {payload_type}\r\n"));
    sdp.push_str(&format!("a=rtpmap:{payload_type} H264/90000\r\n"));
    sdp.push_str(&format!(
        "a=fmtp:{payload_type} packetization-mode=1;profile-level-id={};sprop-parameter-sets={sps},{pps}\r\n",
        video.profile_level_id()
    ));
    if let Some(crypto) = video_crypto {
        sdp.push_str(&crypto.sdp_attribute());
        sdp.push_str("\r\n");
    }
    sdp.push_str("a=control:trackID=0\r\n");

    if let Some(audio) = &spec.audio {
        sdp.push_str(&format!("m=audio 0 RTP/AVP {}\r\n", audio.payload_type));
        sdp.push_str(&format!(
            "a=rtpmap:{} {}/{}\r\n",
            audio.payload_type,
            audio.codec.rtp_name(),
            audio.sample_rate
        ));
        sdp.push_str("a=ptime:20\r\n");
        if let Some(crypto) = audio_crypto {
            sdp.push_str(&crypto.sdp_attribute());
            sdp.push_str("\r\n");
        }
        sdp.push_str("a=control:trackID=1\r\n");
    }

    sdp
}

/// Removes CR/LF and other control characters from device-provided text.
fn sanitize_text(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '\r' | '\n' => ' ',
            control if control.is_control() => ' ',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{H264_PAYLOAD_TYPE, VideoTrackInfo};
    use webcam2rtsp_core::StreamToken;

    fn spec() -> StreamSpec {
        StreamSpec {
            token: StreamToken::parse("hyL3UvKLhYoJeNSv").expect("token"),
            name: "Camera\r\nInjected".to_owned(),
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

    #[test]
    fn sdp_contains_h264_parameters() {
        let sdp = build(&spec(), 42, "192.168.0.10", None, None);
        assert!(sdp.contains("m=video 0 RTP/AVP 96\r\n"));
        assert!(sdp.contains("a=rtpmap:96 H264/90000\r\n"));
        assert!(sdp.contains("packetization-mode=1"));
        assert!(sdp.contains("profile-level-id=42c01e"));
        assert!(sdp.contains("sprop-parameter-sets=Z0LAHg==,aM4="));
        assert!(sdp.contains("a=control:trackID=0\r\n"));
    }

    #[test]
    fn sdp_sanitizes_session_name() {
        let sdp = build(&spec(), 42, "127.0.0.1", None, None);
        assert!(!sdp.contains("\r\nInjected"));
        assert!(sdp.contains("s=Camera  Injected\r\n"));
        assert!(!sdp.contains('\u{7}'));
    }

    #[test]
    fn sdp_includes_crypto_when_offered() {
        let crypto = CryptoOffer::generate().expect("crypto");
        let sdp = build(&spec(), 42, "127.0.0.1", Some(&crypto), None);
        assert!(sdp.contains("a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:"));
    }

    #[test]
    fn sdp_includes_audio_track() {
        let mut spec = spec();
        spec.audio = Some(crate::stream::AudioTrackInfo::pcmu());
        let sdp = build(&spec, 42, "127.0.0.1", None, None);
        assert!(sdp.contains("m=audio 0 RTP/AVP 0\r\n"));
        assert!(sdp.contains("a=rtpmap:0 PCMU/8000\r\n"));
        assert!(sdp.contains("a=ptime:20\r\n"));
        assert!(sdp.contains("a=control:trackID=1\r\n"));
    }

    #[test]
    fn video_and_audio_get_distinct_keys() {
        let mut spec = spec();
        spec.audio = Some(crate::stream::AudioTrackInfo::pcmu());
        let video = CryptoOffer::generate().expect("video");
        let audio = CryptoOffer::generate().expect("audio");
        let sdp = build(&spec, 42, "127.0.0.1", Some(&video), Some(&audio));

        let keys: Vec<&str> = sdp
            .lines()
            .filter(|line| line.starts_with("a=crypto:"))
            .map(|line| line.rsplit(':').next().unwrap_or_default())
            .collect();
        assert_eq!(keys.len(), 2);
        assert_ne!(keys[0], keys[1], "each media section needs its own key");
    }
}
