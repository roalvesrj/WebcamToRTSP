//! Property tests for the RTSP request parser.
//!
//! The parser is the first thing an unauthenticated peer can reach, so "never
//! panics on arbitrary bytes" is a security property, not only a quality one.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use proptest::prelude::*;
use tokio::io::BufReader;
use webcam2rtsp_rtsp::request::{ParseError, read_request};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn read_request_never_panics(data in prop::collection::vec(any::<u8>(), 0..1024)) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let result = runtime.block_on(async {
            let mut reader = BufReader::new(data.as_slice());
            read_request(&mut reader).await
        });
        // Any outcome is acceptable as long as the parser returned instead of
        // panicking.
        match result {
            Ok(_) | Err(ParseError::Closed) | Err(ParseError::Malformed(_)) | Err(ParseError::Io(_)) => {}
        }
    }
}
