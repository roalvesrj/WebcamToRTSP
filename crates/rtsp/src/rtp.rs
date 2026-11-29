//! RTP packetization for H.264 and RTSP interleaved framing.

use webcam2rtsp_core::h264;

/// Maximum RTP payload size. Kept below the Ethernet MTU to leave room for
/// IP/UDP/SRTP overhead.
pub const DEFAULT_MAX_PAYLOAD: usize = 1200;

/// Largest RTP packet that fits the 16-bit length prefix of an RTSP interleaved
/// frame, minus the 12-byte RTP header.
pub const MAX_INTERLEAVED_PAYLOAD: usize = u16::MAX as usize - 12;

/// Builds an RTP packet with a 12-byte header and no extensions.
#[must_use]
pub fn rtp_packet(
    payload_type: u8,
    marker: bool,
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(12 + payload.len());
    packet.push(0x80);
    packet.push((if marker { 0x80 } else { 0 }) | (payload_type & 0x7f));
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

/// Splits an Annex-B access unit into RTP payloads.
///
/// Small NAL units are sent as single NAL unit packets. Larger ones use FU-A.
/// The caller is responsible for setting the marker bit on the last payload of
/// the access unit.
#[must_use]
pub fn packetize_h264(access_unit: &[u8], max_payload: usize) -> Vec<Vec<u8>> {
    let max_payload = max_payload.max(3);
    let mut payloads = Vec::new();

    for nal in h264::nal_units(access_unit) {
        if nal.is_empty() {
            continue;
        }
        if nal.len() <= max_payload {
            payloads.push(nal.to_vec());
            continue;
        }

        let indicator = (nal[0] & 0xe0) | 28;
        let nal_type = nal[0] & 0x1f;
        let chunk_size = max_payload - 2;
        let mut offset = 1;
        let mut first = true;

        while offset < nal.len() {
            let end = (offset + chunk_size).min(nal.len());
            let last = end == nal.len();
            let fu_header =
                (if first { 0x80 } else { 0 }) | (if last { 0x40 } else { 0 }) | nal_type;
            let mut payload = Vec::with_capacity(2 + end - offset);
            payload.push(indicator);
            payload.push(fu_header);
            payload.extend_from_slice(&nal[offset..end]);
            payloads.push(payload);
            offset = end;
            first = false;
        }
    }

    payloads
}

/// Wraps a packet in RTSP interleaved framing (`$`, channel, length).
///
/// `payload.len()` must not exceed [`MAX_INTERLEAVED_PAYLOAD`]; the server
/// clamps the configured RTP payload size to that limit while binding.
#[must_use]
pub fn interleaved_frame(channel: u8, payload: &[u8]) -> Vec<u8> {
    debug_assert!(
        payload.len() <= usize::from(u16::MAX),
        "interleaved payload too large"
    );
    let length = u16::try_from(payload.len()).unwrap_or(u16::MAX);
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.push(b'$');
    frame.push(channel);
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&payload[..usize::from(length)]);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    fn access_unit(nal: &[u8]) -> Vec<u8> {
        let mut data = vec![0, 0, 0, 1];
        data.extend_from_slice(nal);
        data
    }

    #[test]
    fn small_nal_fits_in_one_payload() {
        let payloads = packetize_h264(&access_unit(&[0x65, 1, 2, 3]), 1200);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0], [0x65, 1, 2, 3]);
    }

    #[test]
    fn large_nal_is_fragmented_with_fu_a() {
        let mut nal = vec![0x65];
        nal.extend(std::iter::repeat_n(7_u8, 3000));
        let payloads = packetize_h264(&access_unit(&nal), 1200);
        assert!(payloads.len() >= 3);
        assert_eq!(payloads[0][0] & 0x1f, 28);
        assert_eq!(payloads[0][1] & 0x80, 0x80, "start bit");
        assert_eq!(payloads[0][1] & 0x1f, 5, "nal type preserved");
        let last = payloads.last().expect("payload");
        assert_eq!(last[1] & 0x40, 0x40, "end bit");
        for payload in &payloads {
            assert!(payload.len() <= 1200);
        }
    }

    #[test]
    fn multiple_nals_are_packetized_in_order() {
        let mut data = access_unit(&[0x67, 1, 2]);
        data.extend_from_slice(&[0, 0, 1, 0x68, 3]);
        data.extend_from_slice(&[0, 0, 1, 0x65, 4]);
        let payloads = packetize_h264(&data, 1200);
        assert_eq!(payloads.len(), 3);
        assert_eq!(payloads[2][0], 0x65);
    }

    #[test]
    fn rtp_header_is_well_formed() {
        let packet = rtp_packet(96, true, 513, 0x1122_3344, 0xaabb_ccdd, &[1, 2]);
        assert_eq!(packet[0], 0x80);
        assert_eq!(packet[1], 0x80 | 96);
        assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), 513);
        assert_eq!(
            u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
            0x1122_3344
        );
        assert_eq!(packet.len(), 14);
    }

    #[test]
    fn interleaved_framing_has_length_prefix() {
        let frame = interleaved_frame(0, &[9, 8, 7]);
        assert_eq!(frame, [b'$', 0, 0, 3, 9, 8, 7]);
    }
}
