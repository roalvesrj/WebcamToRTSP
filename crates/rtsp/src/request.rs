//! Bounded RTSP request parser.

use tokio::io::{AsyncBufRead, AsyncBufReadExt as _};

/// Maximum size of the request line plus all headers.
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Maximum size of an RTSP body we accept.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// Maximum number of header fields.
const MAX_HEADERS: usize = 64;

/// Maximum size of an interleaved frame we silently discard.
const MAX_INTERLEAVED_BYTES: usize = 64 * 1024;

/// Maximum number of interleaved frames consumed before returning to the
/// connection loop.
///
/// Without a cap, a client that only sends `$` frames keeps the read future
/// busy forever, which both pins a connection slot and resets the idle timeout
/// on every frame. Returning after a small batch makes the loop re-evaluate
/// shutdown and the idle timer.
const MAX_INTERLEAVED_PER_READ: usize = 4;

/// A parsed RTSP request.
#[derive(Debug, Clone)]
pub struct Request {
    /// Method, e.g. `DESCRIBE`.
    pub method: String,
    /// Request URI as sent by the client.
    pub uri: String,
    /// Protocol version, e.g. `RTSP/1.0`.
    pub version: String,
    /// Header fields with lowercased names.
    pub headers: Vec<(String, String)>,
    /// Optional body (usually SDP for ANNOUNCE, which we reject later).
    pub body: Vec<u8>,
}

impl Request {
    /// Returns the first header with the given (case-insensitive) name.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Parses the `CSeq` header.
    #[must_use]
    pub fn cseq(&self) -> Option<u32> {
        self.header("cseq")?.trim().parse().ok()
    }

    /// Returns the session id from the `Session` header, without parameters.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.header("session")?
            .split(';')
            .next()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }
}

/// Errors returned by the request parser.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// The peer closed the connection cleanly.
    #[error("connection closed")]
    Closed,
    /// Network failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// The request violates the RTSP grammar or our size limits.
    #[error("malformed request: {0}")]
    Malformed(&'static str),
}

/// Reads one RTSP request from a buffered stream.
///
/// Empty lines between requests are ignored, as some cameras/clients use them
/// as keepalives.
///
/// # Errors
///
/// Returns [`ParseError::Closed`] on a clean EOF and [`ParseError::Malformed`]
/// when the input exceeds our limits or does not look like RTSP.
pub async fn read_request<R>(reader: &mut R) -> Result<Request, ParseError>
where
    R: AsyncBufRead + Unpin,
{
    loop {
        if let Some(request) = read_request_or_keepalive(reader).await? {
            return Ok(request);
        }
    }
}

/// Reads one RTSP request, or returns `Ok(None)` when only interleaved data
/// (typically an RTCP receiver report) was consumed.
///
/// The connection loop uses this to refresh the session idle timer: players
/// often keep a session alive with RTCP alone, without any RTSP request.
///
/// # Errors
///
/// Returns [`ParseError::Closed`] on a clean EOF and [`ParseError::Malformed`]
/// when the input exceeds our limits or does not look like RTSP.
pub async fn read_request_or_keepalive<R>(reader: &mut R) -> Result<Option<Request>, ParseError>
where
    R: AsyncBufRead + Unpin,
{
    if skip_interleaved(reader).await? {
        return Ok(None);
    }

    let request_line = loop {
        match read_line(reader, MAX_HEADER_BYTES).await? {
            Some(line) => {
                let line = trim_line(&line);
                if !line.is_empty() {
                    break line;
                }
            }
            None => return Err(ParseError::Closed),
        }
    };

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(ParseError::Malformed("missing method"))?
        .to_owned();
    let uri = parts
        .next()
        .ok_or(ParseError::Malformed("missing request URI"))?
        .to_owned();
    let version = parts
        .next()
        .ok_or(ParseError::Malformed("missing RTSP version"))?
        .to_owned();
    if !version.starts_with("RTSP/1.") {
        return Err(ParseError::Malformed("not an RTSP/1.x request"));
    }
    if !method
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit())
        || method.len() > 16
    {
        return Err(ParseError::Malformed("invalid method"));
    }
    if uri.len() > 4096 {
        return Err(ParseError::Malformed("request URI too long"));
    }

    let mut headers = Vec::new();
    let mut total = request_line.len();
    loop {
        let line = read_line(reader, MAX_HEADER_BYTES).await?;
        let Some(line) = line else {
            return Err(ParseError::Malformed("unexpected EOF in headers"));
        };
        let line = trim_line(&line);
        if line.is_empty() {
            break;
        }
        total = total.saturating_add(line.len());
        if total > MAX_HEADER_BYTES {
            return Err(ParseError::Malformed("headers too large"));
        }
        if headers.len() >= MAX_HEADERS {
            return Err(ParseError::Malformed("too many headers"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or(ParseError::Malformed("header without colon"))?;
        let name = name.trim();
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b':')
        {
            return Err(ParseError::Malformed("invalid header name"));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }

    let mut content_length = None;
    for (name, value) in &headers {
        if name == "content-length" {
            let parsed: usize = value
                .parse()
                .map_err(|_| ParseError::Malformed("invalid Content-Length"))?;
            if content_length.is_some_and(|current| current != parsed) {
                return Err(ParseError::Malformed("conflicting Content-Length"));
            }
            content_length = Some(parsed);
        }
    }

    let body = if let Some(length) = content_length {
        if length > MAX_BODY_BYTES {
            return Err(ParseError::Malformed("body too large"));
        }
        let mut body = vec![0_u8; length];
        read_exact_buffered(reader, &mut body).await?;
        body
    } else {
        Vec::new()
    };

    Ok(Some(Request {
        method,
        uri,
        version,
        headers,
        body,
    }))
}

async fn skip_interleaved<R>(reader: &mut R) -> Result<bool, ParseError>
where
    R: AsyncBufRead + Unpin,
{
    let mut skipped = false;
    for _ in 0..MAX_INTERLEAVED_PER_READ {
        let buffer = reader.fill_buf().await?;
        if buffer.first() != Some(&b'$') {
            return Ok(skipped);
        }
        skipped = true;

        // Consume the `$`, channel and length through the buffered reader so no
        // bytes are lost if the RTSP request arrived in the same TCP segment.
        let mut header = [0_u8; 4];
        read_exact_buffered(reader, &mut header).await?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        if length > MAX_INTERLEAVED_BYTES {
            return Err(ParseError::Malformed("interleaved frame too large"));
        }
        let mut discard = vec![0_u8; length];
        read_exact_buffered(reader, &mut discard).await?;
    }
    Ok(skipped)
}

async fn read_exact_buffered<R>(reader: &mut R, out: &mut [u8]) -> Result<(), ParseError>
where
    R: AsyncBufRead + Unpin,
{
    let mut filled = 0;
    while filled < out.len() {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Err(ParseError::Malformed("unexpected EOF"));
        }
        let take = (out.len() - filled).min(available.len());
        out[filled..filled + take].copy_from_slice(&available[..take]);
        reader.consume(take);
        filled += take;
    }
    Ok(())
}

async fn read_line<R>(reader: &mut R, limit: usize) -> Result<Option<Vec<u8>>, ParseError>
where
    R: AsyncBufRead + Unpin,
{
    let mut out = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if out.is_empty() {
                Ok(None)
            } else {
                Err(ParseError::Malformed("unterminated line"))
            };
        }

        if let Some(position) = available.iter().position(|&byte| byte == b'\n') {
            if out.len() + position > limit {
                return Err(ParseError::Malformed("line too long"));
            }
            out.extend_from_slice(&available[..position]);
            reader.consume(position + 1);
            return Ok(Some(out));
        }

        if out.len() + available.len() > limit {
            return Err(ParseError::Malformed("line too long"));
        }
        out.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

fn trim_line(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    String::from_utf8_lossy(line).into_owned()
}

#[cfg(test)]
mod tests {
    use tokio::io::BufReader;

    use super::*;

    async fn parse(input: &[u8]) -> Result<Request, ParseError> {
        let mut reader = BufReader::new(input);
        read_request(&mut reader).await
    }

    #[tokio::test]
    async fn parses_describe_with_headers() {
        let request = parse(
            b"DESCRIBE rtsp://192.168.0.2:7440/token123 RTSP/1.0\r\n\
              CSeq: 2\r\n\
              User-Agent: VLC/3.0\r\n\
              \r\n",
        )
        .await
        .expect("request");
        assert_eq!(request.method, "DESCRIBE");
        assert_eq!(request.uri, "rtsp://192.168.0.2:7440/token123");
        assert_eq!(request.cseq(), Some(2));
        assert_eq!(request.header("user-agent"), Some("VLC/3.0"));
    }

    #[tokio::test]
    async fn skips_leading_empty_lines() {
        let request = parse(b"\r\n\r\nOPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .await
            .expect("request");
        assert_eq!(request.method, "OPTIONS");
    }

    #[tokio::test]
    async fn reads_body() {
        let request = parse(b"SET_PARAMETER rtsp://x/y RTSP/1.0\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .expect("request");
        assert_eq!(request.body, b"hello");
    }

    #[tokio::test]
    async fn rejects_oversized_header() {
        let mut input = b"OPTIONS * RTSP/1.0\r\nX: ".to_vec();
        input.extend(std::iter::repeat_n(b'a', MAX_HEADER_BYTES + 10));
        input.extend_from_slice(b"\r\n\r\n");
        assert!(parse(&input).await.is_err());
    }

    #[tokio::test]
    async fn extracts_session_id() {
        let request =
            parse(b"PLAY rtsp://x/y RTSP/1.0\r\nSession: ABCDEF;timeout=60\r\nCSeq: 3\r\n\r\n")
                .await
                .expect("request");
        assert_eq!(request.session_id(), Some("ABCDEF"));
    }

    #[tokio::test]
    async fn closed_on_eof() {
        assert!(matches!(parse(b"").await, Err(ParseError::Closed)));
    }

    #[tokio::test]
    async fn rejects_non_rtsp_version() {
        assert!(parse(b"OPTIONS * HTTP/1.1\r\n\r\n").await.is_err());
    }

    #[tokio::test]
    async fn skips_interleaved_rtcp_before_request() {
        let mut input = vec![b'$', 1, 0, 4, 0x80, 0xC9, 0, 1];
        input.extend_from_slice(b"OPTIONS * RTSP/1.0\r\nCSeq: 7\r\n\r\n");
        let request = parse(&input).await.expect("request after RTCP");
        assert_eq!(request.method, "OPTIONS");
        assert_eq!(request.cseq(), Some(7));
    }

    #[tokio::test]
    async fn interleaved_data_reports_keepalive_before_request() {
        use crate::request::read_request_or_keepalive;

        let mut input = vec![b'$', 1, 0, 4, 0x80, 0xC9, 0, 1];
        input.extend_from_slice(b"OPTIONS * RTSP/1.0\r\nCSeq: 9\r\n\r\n");
        let mut reader = BufReader::new(input.as_slice());
        let first = read_request_or_keepalive(&mut reader)
            .await
            .expect("keepalive");
        assert!(first.is_none());
        let second = read_request_or_keepalive(&mut reader)
            .await
            .expect("request")
            .expect("request after keepalive");
        assert_eq!(second.cseq(), Some(9));
    }

    #[tokio::test]
    async fn rejects_conflicting_content_length() {
        let input =
            b"SET_PARAMETER rtsp://x/y RTSP/1.0\r\nContent-Length: 0\r\nContent-Length: 5\r\n\r\nhello";
        assert!(parse(input).await.is_err());
    }

    #[tokio::test]
    async fn interleaved_frames_are_bounded_per_read() {
        use crate::request::read_request_or_keepalive;

        let mut input = Vec::new();
        for _ in 0..10 {
            input.extend_from_slice(&[b'$', 1, 0, 1, 0]);
        }
        input.extend_from_slice(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n");

        let mut reader = BufReader::new(input.as_slice());
        let mut calls = 0_u32;
        loop {
            calls += 1;
            assert!(calls < 16, "request never arrived");
            if let Some(request) = read_request_or_keepalive(&mut reader).await.expect("read") {
                assert_eq!(request.method, "OPTIONS");
                break;
            }
        }
        assert!(
            calls >= 3,
            "expected the read to yield after a bounded batch, got {calls} call(s)"
        );
    }

    #[tokio::test]
    async fn rejects_unknown_protocol_version() {
        assert!(parse(b"OPTIONS * RTSP/2.0\r\n\r\n").await.is_err());
    }

    #[tokio::test]
    async fn rejects_invalid_header_names() {
        assert!(
            parse(b"OPTIONS * RTSP/1.0\r\n: value\r\n\r\n")
                .await
                .is_err()
        );
    }
}
