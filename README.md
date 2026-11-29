# WebcamToRTSP

**English** · [Português (Brasil)](README.pt-BR.md) · [Español](README.es.md)

Turn any USB webcam into a **token-protected RTSP/RTSPS** feed:

```text
rtsps://192.0.2.10:7441/YOUR_TOKEN?enableSrtp
```

There is no username or password: the token in the URL is the credential. The
application runs in the background (system tray or daemon), discovers USB
webcams automatically and publishes H.264 video and microphone audio for each
camera.

## Current status

| Feature | Windows | Linux |
| --- | --- | --- |
| Native video capture | Media Foundation | V4L2 |
| H.264 | OpenH264 (software, bundled) or native passthrough | OpenH264 (software, bundled) or native passthrough |
| RTSP / RTSPS | ✅ | ✅ |
| SRTP (SDES) | ✅ | ✅ |
| Multiple clients | ✅ | ✅ |
| USB hotplug | ✅ | ✅ |
| System tray | ✅ | ✅ (StatusNotifierItem) |
| Local dashboard | ✅ | ✅ |
| Image/camera controls | ✅ DirectShow | ✅ V4L2 |
| LED/torch | ⚠️ driver dependent | ✅ when exposed by the driver |
| Microphone | ✅ PCMU 8 kHz | ✅ PCMU 8 kHz |
| Packaging | `.exe` | `.deb` + systemd |

Media requirements: **no FFmpeg or GStreamer at runtime**. The H.264 encoder is
statically linked; audio uses G.711 µ-law (PCMU), which every RTSP client
understands.

> The LED is controlled by the camera firmware/driver. Many webcams keep it on
> whenever the sensor is active. The app exposes LED/torch only when the device
> actually publishes that control (common on V4L2, rare on Windows DirectShow).

## Install

Download the latest release from
[GitHub Releases](https://github.com/roalvesrj/WebcamToRTSP/releases/latest).
The `.exe`/`.zip`, `.deb` and Linux tarball are produced by the CI pipeline on
every merge into `main`; building from source is only needed for development.

### Windows

1. Download `webcam2rtsp-windows-x86_64-setup.exe` and run the installer.
2. Launch **WebcamToRTSP** from the Start Menu; the installer can add a
   "Start with Windows" entry.

The icon appears in the tray; the menu shows each camera URL and lets you copy
it. `--headless` runs without the tray and `--no-dashboard` disables the local
dashboard.

The `webcam2rtsp-windows-x86_64.zip` is the portable build (no installer). For
it, create a shortcut in `shell:startup` pointing to
`webcam2rtsp.exe run --background`.

### Linux (Ubuntu/Debian)

Install the Debian package:

```bash
sudo dpkg -i webcam2rtsp_*.deb
systemctl --user daemon-reload
systemctl --user enable --now webcam2rtsp
```

Or extract `webcam2rtsp-linux-x86_64.tar.gz` and run the binary directly:

```bash
./webcam2rtsp run --headless
```

The Linux tray requires a StatusNotifierItem host (KDE, or GNOME with the
AppIndicator extension). Without one, use `--headless` and the local dashboard.

## Usage

### List cameras and URLs

```bash
webcam2rtsp list
webcam2rtsp urls
```

### Watch

```bash
ffplay -rtsp_transport tcp "rtsp://192.0.2.10:7440/YOUR_TOKEN"
ffplay -rtsp_transport tcp -tls_verify 0 "rtsps://192.0.2.10:7441/YOUR_TOKEN?enableSrtp"
```

VLC: *Media → Open Network Stream*. For a self-signed RTSPS certificate, accept
it in the client. The local dashboard offers `cert.pem` for installation.

## How it works

```text
 USB webcam / microphone
    │  NV12 / YUYV / MJPEG / native H.264 + PCM
    ▼
 capture thread ──► OpenH264 ──► GOP cache ──► RTP H.264
    │                                          │
    └── controls (V4L2 / DirectShow)           ├─ RTSP  :7440 (TCP/UDP)
                                               ├─ RTSPS :7441 (TLS + SRTP)
 microphone ──► PCMU 8 kHz ──► RTP audio       └─ RTCP  (SR)
```

- One capture thread per camera; the tokio runtime handles networking and the
  dashboard.
- Each camera gets a random persisted token; rotating the token invalidates the
  old URLs.
- The GOP cache lets a new client start at the most recent keyframe.
- Restarting capture keeps the same logical stream: connected clients keep
  watching when the camera comes back.
- The server accepts RTP over UDP or interleaved over TCP. RTSPS uses TCP.
- SRTP uses SDES (`a=crypto` in the SDP) with a new key on every DESCRIBE and a
  distinct key per track (video and audio do not share key material).
- `video.codec = "auto"` tries the camera's native H.264 (passthrough) and falls
  back to OpenH264 when the device does not offer it; `"copy"` requires the
  native stream and fails explicitly when it is unavailable. AVCC access units
  are converted to Annex-B automatically.
- Audio is published as a separate `m=audio` track (`PCMU/8000`). The
  microphone is matched by the camera name; `audio.device = "default"` uses the
  system default input. Audio is enabled by default but is only published when
  the camera has a matching microphone.

## Configuration

Locations:

- Windows: `%APPDATA%\webcam2rtsp\config.toml`
- Linux: `${XDG_CONFIG_HOME:-~/.config}/webcam2rtsp/config.toml`
- Logs: `.../webcam2rtsp/logs/` (`0700` directory on Linux, 14 daily files
  kept, tokens are redacted)
- Certificate: `.../webcam2rtsp/tls/`

Example:

```toml
version = 1

[server]
bind = "0.0.0.0"
rtsp_port = 7440
rtsps_port = 7441
dashboard_port = 8787
# advertise = "192.0.2.10" # default: first local IPv4
srtp = true
tls = true

[cameras."example-camera-0123456789abcdef"]
name = "USB Camera"
identity = "replace-with-device-identity"
enabled = true
token = "ExampleToken1234"

[cameras."example-camera-0123456789abcdef".video]
width = 1280
height = 720
fps = 30
bitrate_kbps = 2500
gop_seconds = 2
codec = "auto"

[cameras."example-camera-0123456789abcdef".audio]
enabled = true
# device = "default" # or part of an input device name (e.g. "USB Camera")
codec = "pcmu"
bitrate_kbps = 64
```

Changes are applied when the stream restarts. The local dashboard lets you
change controls without editing the file.

### Controls

The dashboard lists only what the driver reports: brightness, contrast,
saturation, hue, sharpness, gamma, white balance (manual/auto), exposure
(manual/auto), gain, focus, zoom, pan/tilt and so on.

On Windows the controls come from `IAMVideoProcAmp`/`IAMCameraControl`
(DirectShow); on Linux, from `VIDIOC_QUERY_EXT_CTRL`.

## Security

The token is a **capability**: anyone with the URL can watch. Treat the URL as
a password.

- The HTTP dashboard listens only on `127.0.0.1`, validates `Host`/`Origin` and
  does not enable CORS.
- `/api/state` exposes the URLs; do not forward the dashboard port on your
  router.
- RTSPS uses a self-signed certificate generated on first run; when the
  advertised IP changes the certificate is regenerated (the SANs include that
  IP).
- SRTP protects the media transport, but the key is negotiated in the SDP; use
  RTSPS to protect the negotiation.
- Tokens live in `config.toml` (`0600` on Linux) and are redacted from the logs.
  The startup banner shows full URLs only when stdout is a terminal; with
  redirected output (systemd/journal) the token appears as `***` — use the local
  dashboard or the tray instead.
- There is no username/password authentication; revoking access means removing
  the camera or generating a new token.
- Firewall: allow ports 7440/7441 only from the local network.
- The app has no single-instance mechanism of its own: the port bind prevents a
  second instance from starting.

## Packaging

Releases are produced by the pipeline when `main` is updated (`.deb`,
`webcam2rtsp-linux-x86_64.tar.gz` and `webcam2rtsp-windows-x86_64.zip`). End
users should download those artifacts from GitHub Releases; the steps below
reproduce the packaging locally for maintainers.

### Linux (.deb)

```bash
cargo install cargo-deb
cargo deb -p webcam2rtsp
sudo dpkg -i target/debian/webcam2rtsp_*.deb
systemctl --user daemon-reload
systemctl --user enable --now webcam2rtsp
```

The user systemd unit is in `packaging/webcam2rtsp.service`. Add your user to
the `video` and `audio` groups when needed:

```bash
sudo usermod -aG video,audio "$USER"
```

### Windows (.zip and setup)

The pipeline publishes the portable zip and the Inno Setup installer. To
reproduce them locally, build with `cargo build --release`, zip
`target\release\webcam2rtsp.exe` with the documentation and license files, and
compile the installer:

```powershell
$version = (Select-String Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches.Groups[1].Value
iscc "/DAppVersion=$version" packaging\webcam2rtsp.iss
```

## Troubleshooting

- **404 when opening the URL**: wrong token or the camera is unplugged.
- **Black screen / no frames**: check `webcam2rtsp list`; close other apps using
  the camera (capture is exclusive).
- **No audio**: the camera microphone must appear in `webcam2rtsp list`/the
  dashboard; use `audio.device = "default"` or part of the device name. Audio is
  PCMU 8 kHz mono.
- **RTSPS does not connect**: the certificate is self-signed; use
  `-tls_verify 0` in ffmpeg or accept the certificate in the client.
- **30 fps on paper but lower in practice**: webcams reduce the frame rate in
  low light (automatic exposure).
- **No tray on Linux**: install a StatusNotifierItem host or use `--headless`
  with the local dashboard.
- **URLs show `127.0.0.1`**: the app could not discover the LAN IP. Set
  `server.advertise` in `config.toml` or make sure the service can access
  `AF_NETLINK` (the systemd unit already includes it). For local-only use, set
  `WEBCAM2RTSP_ALLOW_LOOPBACK_ADVERTISE=1`.
- **Black screen with `codec = "auto"`/`"copy"`**: the camera accepted native
  H.264 but does not send SPS/PPS in-band. Use `codec = "h264"` to force the
  software encoder.
- **Port already in use on startup**: the daemon exits with an error (non-zero
  code); stop the other instance. `systemctl --user status webcam2rtsp` shows the
  reason.

## Building from source

Only needed for development; the release artifacts are built by the pipeline.

Linux build dependencies:

```bash
sudo apt install build-essential pkg-config libclang-dev libasound2-dev nasm
```

Build and run:

```bash
cargo build --release
./target/release/webcam2rtsp run --headless
```

On Windows:

```powershell
cargo build --release
.\target\release\webcam2rtsp.exe run
```

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Every push (on any branch) and every pull request runs CI (fmt, clippy, tests
on Linux and Windows and `cargo audit`). Merging into `main` triggers the
release pipeline:

1. fmt, clippy and tests on Linux and Windows;
2. packaging (`.deb`, `.tar.gz` and `.zip`);
3. version read from `[workspace.package].version` (in `Cargo.toml`);
4. release notes extracted from the `## [version]` section of `CHANGELOG.md`;
5. creation of the `vX.Y.Z` release with the artifacts and `SHA256SUMS.txt`.

If the tag already exists the release is not recreated. To publish a new
version, update the version and `CHANGELOG.md`, merge `develop` into `main`, and
the pipeline does the rest.

## License

MIT OR Apache-2.0 — see `LICENSE` and `LICENSE-APACHE`. OpenH264 is distributed
under BSD-2-Clause.
