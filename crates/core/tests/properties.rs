//! Property tests for the parsing helpers that handle untrusted input.
//!
//! These complement the example-based unit tests: they assert that no input can
//! make the parsers panic, which matters because both the network and the
//! camera feed reach them.

use proptest::prelude::*;
use webcam2rtsp_core::h264::{nal_units, normalize_access_unit};
use webcam2rtsp_core::slug::slugify;
use webcam2rtsp_core::url::token_from_path;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn token_from_path_never_panics(path in ".{0,512}") {
        let token = token_from_path(&path);
        if let Some(token) = token {
            // The returned slice must come from the input, never be invented.
            prop_assert!(path.contains(token));
        }
    }

    #[test]
    fn nal_units_never_panics(data in prop::collection::vec(any::<u8>(), 0..2048)) {
        let count = nal_units(&data).count();
        // Each NAL unit consumes at least a start code.
        prop_assert!(count <= data.len() / 3);
    }

    #[test]
    fn normalize_access_unit_never_panics(data in prop::collection::vec(any::<u8>(), 0..2048)) {
        let normalized = normalize_access_unit(&data);
        prop_assert!(!normalized.is_empty() || data.is_empty());
    }

    #[test]
    fn slugs_only_contain_url_safe_characters(value in ".{0,256}") {
        let slug = slugify(&value);
        prop_assert!(slug.bytes().all(|byte| byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || byte == b'-'));
        prop_assert!(!slug.starts_with('-') && !slug.ends_with('-'));
    }
}
