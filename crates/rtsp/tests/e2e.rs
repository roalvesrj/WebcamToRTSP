#![allow(clippy::expect_used, clippy::unwrap_used)]
//! End-to-end RTSP handshake and RTP delivery over TCP interleaved transport.

use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use webcam2rtsp_core::StreamToken;
use webcam2rtsp_rtsp::stream::H264_PAYLOAD_TYPE;
use webcam2rtsp_rtsp::{EncodedFrame, Server, ServerConfig, StreamSpec, VideoTrackInfo};

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn request(stream: &mut BufReader<TcpStream>, text: &str) -> Response {
    stream
        .get_mut()
        .write_all(text.as_bytes())
        .await
        .expect("write request");
    read_response(stream).await
}

async fn read_response(stream: &mut BufReader<TcpStream>) -> Response {
    let mut head = Vec::new();
    loop {
        let mut first = [0_u8; 1];
        stream
            .read_exact(&mut first)
            .await
            .expect("response header");
        if first[0] == b'$' {
            // Interleaved RTP/RTCP may be in flight; skip it while waiting for
            // the RTSP answer (RFC 2326 allows this).
            let mut rest = [0_u8; 3];
            stream
                .read_exact(&mut rest)
                .await
                .expect("interleaved header");
            let length = usize::from(u16::from_be_bytes([rest[1], rest[2]]));
            let mut discarded = vec![0_u8; length];
            stream
                .read_exact(&mut discarded)
                .await
                .expect("interleaved body");
            continue;
        }

        head.push(first[0]);
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).await.expect("response header");
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
            assert!(head.len() < 64 * 1024, "response headers too large");
        }
        break;
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    if length > 0 {
        stream.read_exact(&mut body).await.expect("response body");
    }
    Response {
        status,
        headers,
        body,
    }
}

fn spec(token: &str) -> StreamSpec {
    StreamSpec {
        token: StreamToken::parse(token).expect("token"),
        name: "Integration Camera".to_owned(),
        video: VideoTrackInfo {
            payload_type: H264_PAYLOAD_TYPE,
            sps: vec![0x67, 0x42, 0xc0, 0x1e, 0x11, 0x22],
            pps: vec![0x68, 0xce, 0x33],
            width: 640,
            height: 360,
            fps: 30,
        },
        audio: None,
    }
}

fn keyframe() -> EncodedFrame {
    let mut data = Vec::new();
    for nal in [
        vec![0x67, 0x42, 0xc0, 0x1e, 0x11, 0x22],
        vec![0x68, 0xce, 0x33],
        {
            let mut idr = vec![0x65];
            idr.extend(std::iter::repeat_n(0x55_u8, 1800));
            idr
        },
    ] {
        data.extend_from_slice(&[0, 0, 0, 1]);
        data.extend_from_slice(&nal);
    }
    EncodedFrame {
        data,
        pts_micros: 0,
        keyframe: true,
    }
}

fn p_frame(pts_micros: u64) -> EncodedFrame {
    let mut data = vec![0, 0, 0, 1, 0x41, 0x9a];
    data.extend(std::iter::repeat_n(0x33_u8, 40));
    EncodedFrame {
        data,
        pts_micros,
        keyframe: false,
    }
}

#[tokio::test]
async fn handshake_and_receive_interleaved_rtp() {
    const TOKEN: &str = "ExampleToken1234";

    let config = ServerConfig::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
    let server = std::sync::Arc::new(Server::bind(config).await.expect("bind"));
    let address = server.rtsp_addr();
    let handle = server.add_stream(spec(TOKEN)).expect("stream");

    let (stop_tx, stop_rx) = watch::channel(false);
    let server_task = tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        server
            .clone()
            .run(async move {
                let _ = stop_rx.changed().await;
            })
            .await
            .expect("server run");
    });

    let publisher = tokio::spawn(async move {
        handle.publish(keyframe());
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        let mut pts = 33_000_u64;
        loop {
            ticker.tick().await;
            handle.publish(p_frame(pts));
            pts += 33_000;
        }
    });

    let socket = TcpStream::connect(address).await.expect("connect");
    let mut client = BufReader::new(socket);

    let options = request(
        &mut client,
        "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: test\r\n\r\n",
    )
    .await;
    assert_eq!(options.status, 200);
    assert!(
        options
            .header("public")
            .is_some_and(|value| value.contains("DESCRIBE"))
    );

    let url = format!("rtsp://{address}/{TOKEN}");
    let describe = request(
        &mut client,
        &format!("DESCRIBE {url} RTSP/1.0\r\nCSeq: 2\r\nAccept: application/sdp\r\n\r\n"),
    )
    .await;
    assert_eq!(describe.status, 200);
    let sdp = String::from_utf8_lossy(&describe.body);
    assert!(sdp.contains("H264/90000"));
    assert!(sdp.contains("sprop-parameter-sets="));

    let setup = request(
        &mut client,
        &format!(
            "SETUP {url}/trackID=0 RTSP/1.0\r\nCSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(setup.status, 200);
    let session = setup.header("session").expect("session").to_owned();
    let session_id = session.split(';').next().expect("session id").to_owned();
    assert!(
        setup
            .header("transport")
            .is_some_and(|value| value.contains("interleaved=0-1"))
    );

    let play = request(
        &mut client,
        &format!(
            "PLAY {url} RTSP/1.0\r\nCSeq: 4\r\nSession: {session_id}\r\nRange: npt=0.000-\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(play.status, 200);
    let rtp_info = play.header("rtp-info").expect("RTP-Info");
    assert!(rtp_info.contains("trackID=0"));
    let expected_seq: u16 = rtp_info
        .split("seq=")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .and_then(|value| value.parse().ok())
        .expect("seq");

    // Read interleaved data until we have the first RTP packet.
    let packet = tokio::time::timeout(Duration::from_secs(5), read_interleaved(&mut client, 0))
        .await
        .expect("RTP timeout")
        .expect("RTP frame");
    assert_eq!(packet[0], 0x80);
    assert_eq!(packet[1] & 0x7f, H264_PAYLOAD_TYPE);
    assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), expected_seq);
    assert!(!packet[12..].is_empty());

    // The first NAL of the keyframe is SPS (7) or a FU-A of a big NAL; the
    // keyframe data must eventually carry the IDR NAL type.
    let mut saw_idr = false;
    for _ in 0..64 {
        let packet = tokio::time::timeout(Duration::from_secs(5), read_interleaved(&mut client, 0))
            .await
            .expect("RTP timeout")
            .expect("RTP frame");
        if packet.len() > 13 {
            let nal_type = packet[12] & 0x1f;
            let fu_a_idr = nal_type == 28 && (packet[13] & 0x1f) == 5;
            if nal_type == 5 || fu_a_idr {
                saw_idr = true;
                break;
            }
        }
    }
    assert!(saw_idr, "expected an IDR NAL in the first packets");

    let teardown = request(
        &mut client,
        &format!("TEARDOWN {url} RTSP/1.0\r\nCSeq: 5\r\nSession: {session_id}\r\n\r\n"),
    )
    .await;
    assert_eq!(teardown.status, 200);

    publisher.abort();
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn setup_udp_echoes_the_client_ports() {
    const TOKEN: &str = "udpToken123456";

    let config = ServerConfig::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
    let server = std::sync::Arc::new(Server::bind(config).await.expect("bind"));
    let address = server.rtsp_addr();
    let _handle = server.add_stream(spec(TOKEN)).expect("stream");

    let (stop_tx, stop_rx) = watch::channel(false);
    let server_task = tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        server
            .clone()
            .run(async move {
                let _ = stop_rx.changed().await;
            })
            .await
            .expect("server run");
    });

    let socket = TcpStream::connect(address).await.expect("connect");
    let mut client = BufReader::new(socket);
    let url = format!("rtsp://{address}/{TOKEN}");

    let setup = request(
        &mut client,
        &format!(
            "SETUP {url}/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;unicast;client_port=5000-5001\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(setup.status, 200);
    let transport = setup.header("transport").expect("Transport header");
    assert!(
        transport.contains("client_port=5000-5001"),
        "server must echo the client ports, got {transport}"
    );
    assert!(
        transport.contains("server_port="),
        "server must advertise its RTP/RTCP ports, got {transport}"
    );
    let session = setup.header("session").expect("session").to_owned();
    let session_id = session.split(';').next().expect("session id").to_owned();

    let teardown = request(
        &mut client,
        &format!("TEARDOWN {url} RTSP/1.0\r\nCSeq: 2\r\nSession: {session_id}\r\n\r\n"),
    )
    .await;
    assert_eq!(teardown.status, 200);

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn unknown_token_is_rejected() {
    let config = ServerConfig::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
    let server = std::sync::Arc::new(Server::bind(config).await.expect("bind"));
    let address = server.rtsp_addr();
    let _handle = server.add_stream(spec("validToken123")).expect("stream");

    let (stop_tx, stop_rx) = watch::channel(false);
    let server_task = tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        server
            .clone()
            .run(async move {
                let _ = stop_rx.changed().await;
            })
            .await
            .expect("server run");
    });

    let socket = TcpStream::connect(address).await.expect("connect");
    let mut client = BufReader::new(socket);
    let response = request(
        &mut client,
        &format!("DESCRIBE rtsp://{address}/notTheRightToken RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
    )
    .await;
    assert_eq!(response.status, 404);

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

#[tokio::test]
async fn audio_track_is_published_over_interleaved_tcp() {
    const TOKEN: &str = "audioToken123";

    let config = ServerConfig::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
    let server = std::sync::Arc::new(Server::bind(config).await.expect("bind"));
    let address = server.rtsp_addr();
    let mut stream_spec = spec(TOKEN);
    stream_spec.audio = Some(webcam2rtsp_rtsp::AudioTrackInfo::pcmu());
    let handle = server.add_stream(stream_spec).expect("stream");

    let (stop_tx, stop_rx) = watch::channel(false);
    let server_task = tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        server
            .clone()
            .run(async move {
                let _ = stop_rx.changed().await;
            })
            .await
            .expect("server run");
    });

    let audio_publisher = {
        let handle = handle.clone();
        tokio::spawn(async move {
            handle.publish(keyframe());
            let mut ticker = tokio::time::interval(Duration::from_millis(20));
            let mut pts = 0_u64;
            loop {
                ticker.tick().await;
                handle.publish_audio(webcam2rtsp_rtsp::AudioFrame {
                    data: vec![0xFF; 160],
                    pts_micros: pts,
                });
                pts += 20_000;
            }
        })
    };

    let socket = TcpStream::connect(address).await.expect("connect");
    let mut client = BufReader::new(socket);
    let url = format!("rtsp://{address}/{TOKEN}");

    let describe = request(
        &mut client,
        &format!("DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\n\r\n"),
    )
    .await;
    assert_eq!(describe.status, 200);
    let sdp = String::from_utf8_lossy(&describe.body);
    assert!(sdp.contains("m=audio 0 RTP/AVP 0"));
    assert!(sdp.contains("a=rtpmap:0 PCMU/8000"));

    let setup = request(
        &mut client,
        &format!(
            "SETUP {url}/trackID=1 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n"
        ),
    )
    .await;
    assert_eq!(setup.status, 200);
    let session_id = setup
        .header("session")
        .expect("session")
        .split(';')
        .next()
        .expect("id")
        .to_owned();

    let play = request(
        &mut client,
        &format!("PLAY {url} RTSP/1.0\r\nCSeq: 3\r\nSession: {session_id}\r\n\r\n"),
    )
    .await;
    assert_eq!(play.status, 200);
    assert!(
        play.header("rtp-info")
            .is_some_and(|value| value.contains("trackID=1"))
    );

    let packet = tokio::time::timeout(Duration::from_secs(5), read_interleaved(&mut client, 2))
        .await
        .expect("audio timeout")
        .expect("audio frame");
    assert_eq!(packet[0], 0x80);
    assert_eq!(packet[1] & 0x7f, 0);
    assert_eq!(packet.len(), 12 + 160);
    assert!(packet[12..].iter().all(|&byte| byte == 0xFF));

    audio_publisher.abort();
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), server_task).await;
}

async fn read_interleaved(
    client: &mut BufReader<TcpStream>,
    channel: u8,
) -> std::io::Result<Vec<u8>> {
    loop {
        let mut header = [0_u8; 4];
        client.read_exact(&mut header).await?;
        assert_eq!(header[0], b'$', "expected interleaved framing");
        let frame_channel = header[1];
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let mut payload = vec![0_u8; length];
        client.read_exact(&mut payload).await?;
        if frame_channel == channel {
            return Ok(payload);
        }
    }
}
