//! Minimal RTCP sender reports.

/// Seconds between the NTP epoch (1900) and the Unix epoch (1970).
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// Builds a compound RTCP packet: sender report followed by an SDES CNAME item.
///
/// Most RTSP clients accept a bare sender report, but RFC 3550 requires the
/// compound form and some players use it to learn the canonical name.
#[must_use]
pub fn sender_report(
    ssrc: u32,
    rtp_timestamp: u32,
    packet_count: u32,
    octet_count: u32,
) -> Vec<u8> {
    let (ntp_seconds, ntp_fraction) = ntp_now();

    let mut compound = Vec::with_capacity(64);
    compound.extend_from_slice(&[0x80, 200, 0, 6]);
    compound.extend_from_slice(&ssrc.to_be_bytes());
    compound.extend_from_slice(&ntp_seconds.to_be_bytes());
    compound.extend_from_slice(&ntp_fraction.to_be_bytes());
    compound.extend_from_slice(&rtp_timestamp.to_be_bytes());
    compound.extend_from_slice(&packet_count.to_be_bytes());
    compound.extend_from_slice(&octet_count.to_be_bytes());

    // SDES chunk: SSRC + CNAME item + end + padding to a 32-bit boundary.
    let cname = b"webcam2rtsp";
    let mut chunk = Vec::with_capacity(24);
    chunk.extend_from_slice(&ssrc.to_be_bytes());
    chunk.push(1); // CNAME
    chunk.push(cname.len() as u8);
    chunk.extend_from_slice(cname);
    chunk.push(0); // end of item list
    while !chunk.len().is_multiple_of(4) {
        chunk.push(0);
    }

    let sdes_words = u16::try_from(chunk.len() / 4).unwrap_or(0);
    compound.extend_from_slice(&[0x81, 202]);
    compound.extend_from_slice(&sdes_words.to_be_bytes());
    compound.extend_from_slice(&chunk);

    compound
}

fn ntp_now() -> (u32, u32) {
    let since_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds =
        u32::try_from(since_unix.as_secs().saturating_add(NTP_UNIX_OFFSET)).unwrap_or(u32::MAX);
    // Fractional part scaled to 2^32.
    let fraction = ((u64::from(since_unix.subsec_nanos()) << 32) / 1_000_000_000) as u32;
    (seconds, fraction)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_report_is_a_compound_packet() {
        let bytes = sender_report(0x1122_3344, 90_000, 10, 20_000);
        assert_eq!(bytes[0], 0x80);
        assert_eq!(bytes[1], 200);
        let sr_len = usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) * 4 + 4;
        assert_eq!(sr_len, 28);
        assert_eq!(&bytes[4..8], &0x1122_3344_u32.to_be_bytes());
        assert_eq!(&bytes[16..20], &90_000_u32.to_be_bytes());
        assert_eq!(&bytes[20..24], &10_u32.to_be_bytes());
        assert_eq!(&bytes[24..28], &20_000_u32.to_be_bytes());

        // SDES block.
        assert_eq!(bytes[sr_len], 0x81);
        assert_eq!(bytes[sr_len + 1], 202);
        let sdes_len =
            usize::from(u16::from_be_bytes([bytes[sr_len + 2], bytes[sr_len + 3]])) * 4 + 4;
        assert_eq!(bytes.len(), sr_len + sdes_len);
        assert!(sdes_len.is_multiple_of(4));
    }
}
