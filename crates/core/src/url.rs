//! Public URL construction for the RTSP and RTSPS endpoints.

use std::net::IpAddr;

use crate::token::StreamToken;

/// The two URLs a camera is published under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEndpoints {
    /// Plain RTSP URL.
    pub rtsp: String,
    /// RTSP over TLS URL, with the SRTP hint when enabled.
    pub rtsps: String,
}

/// Builds both public URLs for a camera.
///
/// The URL shape follows the UniFi Protect convention: the capability token is
/// the path, and no username or password is requested. When `srtp` is enabled
/// the RTSPS URL carries the `enableSrtp` hint understood by Protect clients.
#[must_use]
pub fn endpoints(
    host: IpAddr,
    rtsp_port: u16,
    rtsps_port: u16,
    token: &StreamToken,
    srtp: bool,
) -> StreamEndpoints {
    let host = format_host(host);
    let rtsp = format!("rtsp://{host}:{rtsp_port}/{}", token.as_str());
    let mut rtsps = format!("rtsps://{host}:{rtsps_port}/{}", token.as_str());
    if srtp {
        rtsps.push_str("?enableSrtp");
    }
    StreamEndpoints { rtsp, rtsps }
}

/// Formats an IP address for use in a URL authority, bracketing IPv6 literals.
#[must_use]
pub fn format_host(host: IpAddr) -> String {
    match host {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

/// Parses the token from a request path, ignoring the scheme, authority and
/// query parameters.
#[must_use]
pub fn token_from_path(path: &str) -> Option<&str> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let path = match path.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => path.trim_start_matches('/'),
    };
    path.split('/').find(|segment| !segment.is_empty())
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;

    use super::*;

    #[test]
    fn builds_unifi_style_rtsps_url() {
        let token = StreamToken::parse("hyL3UvKLhYoJeNSv").expect("valid");
        let urls = endpoints(
            IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1)),
            7440,
            7441,
            &token,
            true,
        );
        assert_eq!(
            urls.rtsps,
            "rtsps://192.168.0.1:7441/hyL3UvKLhYoJeNSv?enableSrtp"
        );
        assert_eq!(urls.rtsp, "rtsp://192.168.0.1:7440/hyL3UvKLhYoJeNSv");
    }

    #[test]
    fn omits_srtp_hint_when_disabled() {
        let token = StreamToken::parse("hyL3UvKLhYoJeNSv").expect("valid");
        let urls = endpoints(IpAddr::V4(Ipv4Addr::LOCALHOST), 7440, 7441, &token, false);
        assert_eq!(urls.rtsps, "rtsps://127.0.0.1:7441/hyL3UvKLhYoJeNSv");
    }

    #[test]
    fn brackets_ipv6_hosts() {
        let token = StreamToken::parse("hyL3UvKLhYoJeNSv").expect("valid");
        let urls = endpoints(IpAddr::V6(Ipv6Addr::LOCALHOST), 7440, 7441, &token, true);
        assert_eq!(urls.rtsp, "rtsp://[::1]:7440/hyL3UvKLhYoJeNSv");
    }

    #[test]
    fn extracts_token_from_describe_url() {
        assert_eq!(
            token_from_path("rtsp://10.0.0.2:7440/hyL3UvKLhYoJeNSv?enableSrtp"),
            Some("hyL3UvKLhYoJeNSv")
        );
        assert_eq!(
            token_from_path("/hyL3UvKLhYoJeNSv/"),
            Some("hyL3UvKLhYoJeNSv")
        );
        assert_eq!(token_from_path("/"), None);
    }
}
