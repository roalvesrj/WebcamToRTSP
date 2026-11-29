//! Minimal Annex-B H.264 helpers used by the encoder and the RTP packetizer.

use std::borrow::Cow;

/// Iterator over NAL units in an Annex-B byte stream.
#[derive(Debug, Clone)]
pub struct NalUnits<'a> {
    data: &'a [u8],
    offset: usize,
}

/// Splits an Annex-B buffer into NAL units, without their start codes.
#[must_use]
pub fn nal_units(data: &[u8]) -> NalUnits<'_> {
    NalUnits { data, offset: 0 }
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.offset >= self.data.len() {
                return None;
            }
            let (start, prefix_len) = find_start_code(self.data, self.offset)?;
            let payload_start = start + prefix_len;
            let end =
                find_start_code(self.data, payload_start).map_or(self.data.len(), |(next, _)| next);
            // Always move past the start code we just consumed. An access unit
            // made of consecutive start codes used to recurse once per empty NAL
            // unit, which overflowed the stack (and, with `panic = "abort"`,
            // took the whole process down). A loop keeps the depth constant.
            self.offset = end.max(payload_start).max(self.offset.saturating_add(1));
            if payload_start < end {
                return Some(&self.data[payload_start..end]);
            }
        }
    }
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut index = from;
    while index + 3 <= data.len() {
        if data[index] == 0 && data[index + 1] == 0 {
            if data[index + 2] == 1 {
                return Some((index, 3));
            }
            if index + 4 <= data.len() && data[index + 2] == 0 && data[index + 3] == 1 {
                return Some((index, 4));
            }
        }
        index += 1;
    }
    None
}

/// Returns `true` when the buffer contains at least one Annex-B start code.
#[must_use]
pub fn has_start_code(data: &[u8]) -> bool {
    find_start_code(data, 0).is_some()
}

/// Heuristic used before trying the AVCC layout: the buffer must start with a
/// start code *and* the following byte must look like a NAL header. AVCC
/// lengths can begin with `00 00 01`, so the second check matters.
fn looks_like_annex_b(data: &[u8]) -> bool {
    let Some((start, prefix)) = find_start_code(data, 0) else {
        return false;
    };
    if start != 0 {
        return false;
    }
    data.get(start + prefix)
        .is_some_and(|header| (1..=23).contains(&(header & 0x1f)))
}

/// Returns the `nal_unit_type` of a NAL payload.
#[must_use]
pub fn nal_unit_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|byte| byte & 0x1f)
}

/// Returns `true` when the access unit contains an IDR slice (keyframe).
#[must_use]
pub fn is_keyframe(data: &[u8]) -> bool {
    nal_units(data).any(|nal| nal_unit_type(nal) == Some(5))
}

/// Collects SPS and PPS NAL payloads (without start codes).
#[must_use]
pub fn parameter_sets(data: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut sps = None;
    let mut pps = None;
    for nal in nal_units(data) {
        match nal_unit_type(nal) {
            Some(7) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(8) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

/// Returns `true` when the access unit already carries SPS and PPS.
#[must_use]
pub fn has_parameter_sets(data: &[u8]) -> bool {
    let (sps, pps) = parameter_sets(data);
    sps.is_some() && pps.is_some()
}

/// Prepends start-coded SPS/PPS to an access unit.
#[must_use]
pub fn prepend_parameter_sets(data: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + sps.len() + pps.len() + 8);
    for nal in [sps, pps] {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out.extend_from_slice(data);
    out
}

/// Converts length-prefixed (AVCC) H.264 into Annex-B.
///
/// Some cameras and Media Foundation sources deliver access units with 4-byte
/// big-endian NAL lengths instead of start codes. Everything downstream of this
/// module (packetizer, SPS/PPS extraction, keyframe detection) expects Annex-B,
/// so the passthrough path normalizes here. Buffers without a recognizable
/// layout are returned untouched, so callers keep whatever the device sent.
#[must_use]
pub fn normalize_access_unit(data: &[u8]) -> Cow<'_, [u8]> {
    if data.is_empty() || looks_like_annex_b(data) {
        return Cow::Borrowed(data);
    }

    // Prefer the AVCC interpretation only when the length prefixes consume the
    // whole buffer: payload bytes may legitimately contain `00 00 01`.
    if let Some(converted) = avcc_to_annex_b(data) {
        return Cow::Owned(converted);
    }
    Cow::Borrowed(data)
}

fn avcc_to_annex_b(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut offset = 0_usize;
    while offset + 4 <= data.len() {
        let length = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let start = offset + 4;
        let end = start.checked_add(length)?;
        if length == 0 || end > data.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[start..end]);
        offset = end;
    }

    (offset == data.len() && !out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 4] = [0x67, 0x42, 0xc0, 0x1e];
    const PPS: [u8; 2] = [0x68, 0xce];
    const IDR: [u8; 3] = [0x65, 0x88, 0x84];

    fn sample_stream() -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(&SPS);
        data.extend_from_slice(&[0, 0, 1]);
        data.extend_from_slice(&PPS);
        data.extend_from_slice(&[0, 0, 1]);
        data.extend_from_slice(&IDR);
        data
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let stream = sample_stream();
        let units: Vec<_> = nal_units(&stream).collect();
        assert_eq!(units.len(), 3);
        assert_eq!(units[0], SPS);
        assert_eq!(units[1], PPS);
        assert_eq!(units[2], IDR);
    }

    #[test]
    fn detects_keyframes() {
        assert!(is_keyframe(&sample_stream()));
        let mut p_frame = Vec::new();
        p_frame.extend_from_slice(&[0, 0, 1, 0x41, 0x9a]);
        assert!(!is_keyframe(&p_frame));
    }

    #[test]
    fn extracts_parameter_sets() {
        let (sps, pps) = parameter_sets(&sample_stream());
        assert_eq!(sps.as_deref(), Some(SPS.as_slice()));
        assert_eq!(pps.as_deref(), Some(PPS.as_slice()));
    }

    #[test]
    fn prepends_parameter_sets() {
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0, 0, 1]);
        frame.extend_from_slice(&IDR);
        let out = prepend_parameter_sets(&frame, &SPS, &PPS);
        assert!(has_parameter_sets(&out));
        assert!(is_keyframe(&out));
    }

    #[test]
    fn tolerates_empty_input() {
        assert_eq!(nal_units(&[]).count(), 0);
        assert!(!is_keyframe(&[]));
    }

    #[test]
    fn many_empty_nal_units_do_not_overflow_the_stack() {
        // This used to recurse once per empty NAL unit.
        let data = [0_u8, 0, 1].repeat(300_000);
        assert_eq!(nal_units(&data).count(), 0);
    }

    #[test]
    fn normalizes_avcc_to_annex_b() {
        let mut data = Vec::new();
        for nal in [SPS.as_slice(), PPS.as_slice(), IDR.as_slice()] {
            data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            data.extend_from_slice(nal);
        }
        let normalized = normalize_access_unit(&data);
        assert!(matches!(normalized, Cow::Owned(_)));
        assert!(has_parameter_sets(&normalized));
        assert!(is_keyframe(&normalized));
    }

    #[test]
    fn annex_b_is_returned_untouched() {
        let stream = sample_stream();
        let normalized = normalize_access_unit(&stream);
        assert!(matches!(normalized, Cow::Borrowed(_)));
        assert_eq!(&normalized[..], &stream[..]);
    }

    #[test]
    fn unrecognized_buffers_are_returned_untouched() {
        let data = [0xde, 0xad, 0xbe, 0xef, 0x00];
        assert!(matches!(normalize_access_unit(&data), Cow::Borrowed(_)));
    }

    #[test]
    fn avcc_with_start_code_shaped_length_is_converted() {
        // Length 256 encodes as `00 00 01 00`, which starts with a 3-byte start
        // code. The heuristic must still classify this as AVCC.
        let mut payload = vec![0x65];
        payload.extend(std::iter::repeat_n(0x11_u8, 255));
        let mut data = Vec::new();
        data.extend_from_slice(&[0, 0, 1, 0]);
        data.extend_from_slice(&payload);

        let normalized = normalize_access_unit(&data);
        assert!(matches!(normalized, Cow::Owned(_)));
        assert!(is_keyframe(&normalized));
    }
}
