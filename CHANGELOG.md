# Change Log

## [0.2.1] - 2026-11-29

### Added
- **Windows installer**: releases now ship `webcam2rtsp-windows-x86_64-setup.exe` (Inno Setup). It installs per user, creates Start Menu shortcuts and offers optional desktop and "Start with Windows" entries; the portable zip remains available
- Installer UI localized in English, Brazilian Portuguese and Spanish

### Changed
- Windows installation instructions now use the setup executable, mirroring the Linux `.deb`

[0.2.1]: https://github.com/roalvesrj/WebcamToRTSP/releases/tag/v0.2.1

## [0.2.0] - 2026-11-29

### Added
- **Native H.264 passthrough**: `video.codec = "auto"` now negotiates H.264 from Media Foundation and V4L2, falling back to OpenH264 when the camera does not offer it; `"copy"` requires the native stream and fails explicitly otherwise. AVCC access units are converted to Annex-B, and SPS/PPS are kept in-band on every keyframe
- **Per-track SRTP keys**: video and audio sections now advertise independent `a=crypto` material instead of sharing one master key
- **Release pipeline**: a push to `main` runs fmt/clippy/tests on Linux and Windows, packages a `.deb`, a Linux binary tarball and a Windows `.zip`, extracts the release notes from this changelog and creates the `vX.Y.Z` GitHub release with checksums. An existing tag is left untouched
- **CI for pull requests and non-main branches**: formatting, clippy with `-D warnings`, tests on both platforms and `cargo audit`
- **Diagnostics**: `cert` honours `--config`; the startup banner redacts capability tokens when stdout is not a terminal; daily logs keep 14 files
- **Tests**: property tests for the RTSP parser and the H.264 splitter, a platform-independent fake `VideoSource` exercising the capture pipeline, and a UDP SETUP end-to-end test
- **Localized documentation**: English README as the default, with `README.pt-BR.md` and `README.es.md`, a language switcher, and all three files shipped in the `.deb`, Linux tarball and Windows zip

### Fixed
- **Stack overflow in the Annex-B splitter**: an access unit made of empty NAL units (about 900 KB of start codes) recursed once per unit and aborted the whole process. The iterator is now a loop and a regression test covers it
- **Fatal errors exited with status 0**: a daemon failure now propagates a non-zero exit code, so systemd `Restart=on-failure` actually restarts the service
- **systemd address discovery**: `RestrictAddressFamilies` now includes `AF_NETLINK` (required by `local-ip-address`/`neli`). A wildcard bind that resolves to loopback fails with an actionable message instead of publishing `127.0.0.1`
- **RTCP over UDP** is sent to the client RTCP port (`client_port[1]`) instead of the RTP port, and SETUP echoes `client_port`
- **Duplicate frames at PLAY start**: the GOP snapshot is taken before subscribing, so a frame cannot appear in both the cache and the live receiver
- **Truncated RTP over TCP**: the interleaved writer applies backpressure with a timeout instead of silently dropping packets in the middle of an access unit
- **PAUSE leaked the viewer counter**: the dashboard now reports zero clients after a pause, and session headers honour the configured timeout
- **V4L2**: control writes run on a dedicated thread, the capture worker is joined on drop, and `IntegerMenu` values use the driver-defined integer instead of the item index
- **Configuration permissions**: an existing `0644` `config.toml` is tightened to `0600` on load; atomic writes never reuse a stale temporary file and never follow a symlink
- **Dashboard robustness**: bounded line reads, JSON content type required for every POST, and the existing `Host`/`Origin`/`Sec-Fetch-Site` checks preserved
- **AVCC misdetection**: buffers whose length prefix starts with `00 00 01` are no longer classified as Annex-B

### Security
- Per-IP connection limit, bounded pre-authentication keepalives and an absolute connection lifetime
- `TCP_NODELAY` on RTSP sockets; secret writes use `create_new`, forced `0600` and a directory fsync
- Capability tokens are redacted from piped startup output and from the RTSP request log

### Changed
- `audio.codec` only accepts `pcmu` (the silent `opus` alias was removed)
- Camera ids use the full 64-bit identity digest; existing configuration keys are preserved because cameras are matched by identity
- `slugify` is shared by the camera, V4L2 and DirectShow control naming instead of three copies
- `core` no longer depends on `tracing`; the unused `resolve_in_data_dir` helper was removed

### Internal
- 119 tests on Windows and 123 on Linux (platform-specific tests included)
- Metadata, licensing (`LICENSE` + `LICENSE-APACHE`) and the systemd `Documentation` URL now point to the real repository

[0.2.0]: https://github.com/roalvesrj/WebcamToRTSP/releases/tag/v0.2.0
