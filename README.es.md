# WebcamToRTSP

[English](README.md) · [Português (Brasil)](README.pt-BR.md) · **Español**

Convierte cualquier cámara web USB en un feed **RTSP/RTSPS** protegido por
token:

```text
rtsps://192.0.2.10:7441/TU_TOKEN?enableSrtp
```

No hay usuario ni contraseña: el token de la URL es la credencial. La aplicación
se ejecuta en segundo plano (bandeja del sistema o daemon), descubre cámaras web
USB automáticamente y publica vídeo H.264 y audio del micrófono por cámara.

## Estado actual

| Función | Windows | Linux |
| --- | --- | --- |
| Captura de vídeo nativa | Media Foundation | V4L2 |
| H.264 | OpenH264 (software, integrado) o passthrough nativo | OpenH264 (software, integrado) o passthrough nativo |
| RTSP / RTSPS | ✅ | ✅ |
| SRTP (SDES) | ✅ | ✅ |
| Múltiples clientes | ✅ | ✅ |
| Conexión en caliente USB | ✅ | ✅ |
| Bandeja del sistema | ✅ | ✅ (StatusNotifierItem) |
| Panel local | ✅ | ✅ |
| Controles de imagen/cámara | ✅ DirectShow | ✅ V4L2 |
| LED/torch | ⚠️ según el controlador | ✅ cuando el controlador lo expone |
| Micrófono | ✅ PCMU 8 kHz | ✅ PCMU 8 kHz |
| Empaquetado | `.exe` | `.deb` + systemd |

Requisitos de medios: **sin FFmpeg ni GStreamer en tiempo de ejecución**. El
codificador H.264 se enlaza estáticamente; el audio usa G.711 µ-law (PCMU), que
cualquier cliente RTSP entiende.

> El LED lo controla el firmware/controlador de la cámara. Muchas cámaras web lo
> mantienen encendido mientras el sensor está activo. La app expone LED/torch
> solo cuando el dispositivo publica realmente ese control (habitual en V4L2;
> raro en DirectShow de Windows).

## Instalación

Descarga el release más reciente desde
[GitHub Releases](https://github.com/roalvesrj/WebcamToRTSP/releases/latest).
Los `.exe`/`.zip`, el `.deb` y el tar.gz de Linux los genera el pipeline de CI
en cada merge a `main`; compilar desde el código solo es necesario para
desarrollo.

### Windows

1. Descarga `webcam2rtsp-windows-x86_64-setup.exe` y ejecuta el instalador.
2. Abre **WebcamToRTSP** desde el menú Inicio; el instalador puede añadir la
   opción "Iniciar con Windows".

El icono aparece en la bandeja; el menú muestra la URL de cada cámara y permite
copiarla. `--headless` se ejecuta sin bandeja y `--no-dashboard` desactiva el
panel local.

El `webcam2rtsp-windows-x86_64.zip` es la versión portátil (sin instalador).
Para ella, crea un acceso directo en `shell:startup` apuntando a
`webcam2rtsp.exe run --background`.

### Linux (Ubuntu/Debian)

Instala el paquete Debian:

```bash
sudo dpkg -i webcam2rtsp_*.deb
systemctl --user daemon-reload
systemctl --user enable --now webcam2rtsp
```

O extrae `webcam2rtsp-linux-x86_64.tar.gz` y ejecuta el binario:

```bash
./webcam2rtsp run --headless
```

La bandeja de Linux requiere un host StatusNotifierItem (KDE, o GNOME con la
extensión AppIndicator). Sin él, usa `--headless` y el panel local.

## Uso

### Listar cámaras y URLs

```bash
webcam2rtsp list
webcam2rtsp urls
```

### Ver

```bash
ffplay -rtsp_transport tcp "rtsp://192.0.2.10:7440/TU_TOKEN"
ffplay -rtsp_transport tcp -tls_verify 0 "rtsps://192.0.2.10:7441/TU_TOKEN?enableSrtp"
```

VLC: *Medios → Abrir transmisión de red*. Para RTSPS con certificado
autofirmado, acéptalo en el cliente. El panel local ofrece `cert.pem` para
instalarlo.

## Cómo funciona

```text
 Cámara web / micrófono USB
    │  NV12 / YUYV / MJPEG / H.264 nativo + PCM
    ▼
 hilo de captura ──► OpenH264 ──► caché GOP ──► RTP H.264
    │                                          │
    └── controles (V4L2 / DirectShow)          ├─ RTSP  :7440 (TCP/UDP)
                                               ├─ RTSPS :7441 (TLS + SRTP)
 micrófono ──► PCMU 8 kHz ──► RTP de audio     └─ RTCP  (SR)
```

- Un hilo de captura por cámara; el runtime de tokio se encarga de la red y del
  panel.
- Cada cámara recibe un token aleatorio persistido; cambiar el token invalida
  las URLs anteriores.
- La caché de GOP permite que un cliente nuevo empiece en el keyframe más
  reciente.
- Reiniciar la captura mantiene el mismo stream lógico: los clientes conectados
  siguen viendo cuando la cámara vuelve.
- El servidor acepta RTP por UDP o intercalado en TCP. RTSPS usa TCP.
- SRTP usa SDES (`a=crypto` en el SDP) con una clave nueva en cada DESCRIBE y
  una clave distinta por pista (vídeo y audio no comparten material de clave).
- `video.codec = "auto"` intenta el H.264 nativo de la cámara (passthrough) y
  recurre a OpenH264 cuando el dispositivo no lo ofrece; `"copy"` exige el
  nativo y falla explícitamente cuando no existe. Las unidades de acceso AVCC se
  convierten a Annex-B automáticamente.
- El audio se publica como una pista `m=audio` separada (`PCMU/8000`). El
  micrófono se elige por el nombre de la cámara; `audio.device = "default"` usa
  la entrada predeterminada del sistema. El audio viene habilitado por defecto,
  pero solo se publica cuando la cámara tiene un micrófono correspondiente.

## Configuración

Ubicación:

- Windows: `%APPDATA%\webcam2rtsp\config.toml`
- Linux: `${XDG_CONFIG_HOME:-~/.config}/webcam2rtsp/config.toml`
- Logs: `.../webcam2rtsp/logs/` (directorio `0700` en Linux, se conservan 14
  archivos diarios, los tokens se redactan)
- Certificado: `.../webcam2rtsp/tls/`

Ejemplo:

```toml
version = 1

[server]
bind = "0.0.0.0"
rtsp_port = 7440
rtsps_port = 7441
dashboard_port = 8787
# advertise = "192.0.2.10" # predeterminado: primera IPv4 local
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
# device = "default" # o parte del nombre de una entrada (p. ej. "USB Camera")
codec = "pcmu"
bitrate_kbps = 64
```

Los cambios se aplican al reiniciar el stream. El panel local permite cambiar
los controles sin editar el archivo.

### Controles

El panel lista solo lo que reporta el controlador: brillo, contraste, saturación,
matiz, nitidez, gamma, balance de blancos (manual/auto), exposición
(manual/auto), ganancia, enfoque, zoom, pan/tilt, etc.

En Windows los controles vienen de `IAMVideoProcAmp`/`IAMCameraControl`
(DirectShow); en Linux, de `VIDIOC_QUERY_EXT_CTRL`.

## Seguridad

El token es una **capacidad**: cualquiera que tenga la URL puede ver. Trata la
URL como una contraseña.

- El panel HTTP escucha solo en `127.0.0.1`, valida `Host`/`Origin` y no tiene
  CORS abierto.
- `/api/state` expone las URLs; no reenvíes el puerto del panel en el router.
- RTSPS usa un certificado autofirmado generado en la primera ejecución; cuando
  cambia la IP anunciada, el certificado se regenera (los SAN incluyen esa IP).
- SRTP protege el transporte de medios, pero la clave se negocia en el SDP; usa
  RTSPS para proteger la negociación.
- Los tokens están en `config.toml` (`0600` en Linux) y se redactan de los logs.
  El banner de inicio muestra las URLs completas solo cuando stdout es un
  terminal; con salida redirigida (systemd/journal) el token aparece como `***` —
  usa el panel local o la bandeja.
- No hay autenticación por usuario/contraseña; revocar el acceso significa
  eliminar la cámara o generar un token nuevo.
- Firewall: permite los puertos 7440/7441 solo desde la red local.
- La app no tiene un mecanismo propio de instancia única: el bind de los puertos
  impide que arranque una segunda instancia.

## Empaquetado

Las releases las genera el pipeline al actualizar `main` (`.deb`,
`webcam2rtsp-linux-x86_64.tar.gz` y `webcam2rtsp-windows-x86_64.zip`). Los
usuarios finales deben descargar esos artefactos desde GitHub Releases; los
pasos siguientes reproducen el empaquetado localmente para mantenedores.

### Linux (.deb)

```bash
cargo install cargo-deb
cargo deb -p webcam2rtsp
sudo dpkg -i target/debian/webcam2rtsp_*.deb
systemctl --user daemon-reload
systemctl --user enable --now webcam2rtsp
```

La unidad systemd de usuario está en `packaging/webcam2rtsp.service`. Añade tu
usuario a los grupos `video` y `audio` cuando sea necesario:

```bash
sudo usermod -aG video,audio "$USER"
```

### Windows (.zip y setup)

El pipeline publica el zip portátil y el instalador Inno Setup. Para
reproducirlos localmente, compila con `cargo build --release`, comprime
`target\release\webcam2rtsp.exe` con la documentación y las licencias y compila
el instalador:

```powershell
$version = (Select-String Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches.Groups[1].Value
iscc "/DAppVersion=$version" packaging\webcam2rtsp.iss
```

## Solución de problemas

- **404 al abrir la URL**: token incorrecto o cámara desconectada.
- **Pantalla negra / sin fotogramas**: revisa `webcam2rtsp list`; cierra otras
  apps que estén usando la cámara (la captura es exclusiva).
- **Sin audio**: el micrófono de la cámara debe aparecer en `webcam2rtsp
  list`/el panel; usa `audio.device = "default"` o parte del nombre del
  dispositivo. El audio es PCMU 8 kHz mono.
- **RTSPS no conecta**: el certificado es autofirmado; usa `-tls_verify 0` en
  ffmpeg o acepta el certificado en el cliente.
- **30 fps en el papel pero menos en la práctica**: las cámaras web reducen la
  tasa de fotogramas con poca luz (exposición automática).
- **Linux sin bandeja**: instala un host StatusNotifierItem o usa `--headless`
  con el panel local.
- **Las URLs muestran `127.0.0.1`**: la app no pudo descubrir la IP de la LAN.
  Define `server.advertise` en `config.toml` o asegúrate de que el servicio pueda
  acceder a `AF_NETLINK` (la unidad systemd ya lo incluye). Para uso solo local,
  define `WEBCAM2RTSP_ALLOW_LOOPBACK_ADVERTISE=1`.
- **Pantalla negra con `codec = "auto"`/`"copy"`**: la cámara aceptó H.264 nativo
  pero no envía SPS/PPS en el flujo. Usa `codec = "h264"` para forzar el
  codificador por software.
- **El puerto ya está en uso al iniciar**: el daemon sale con error (código != 0);
  detén la otra instancia. `systemctl --user status webcam2rtsp` muestra el
  motivo.

## Compilar desde el código

Solo es necesario para desarrollo; los artefactos de release los genera el
pipeline.

Dependencias de compilación en Debian/Ubuntu:

```bash
sudo apt install build-essential pkg-config libclang-dev libasound2-dev nasm
```

Compilar y ejecutar:

```bash
cargo build --release
./target/release/webcam2rtsp run --headless
```

En Windows:

```powershell
cargo build --release
.\target\release\webcam2rtsp.exe run
```

## Desarrollo

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Cada push (en cualquier rama) y cada pull request ejecutan la CI (fmt, clippy,
pruebas en Linux y Windows y `cargo audit`). El merge a `main` dispara el
pipeline de release:

1. fmt, clippy y pruebas en Linux y Windows;
2. empaquetado (`.deb`, `.tar.gz` y `.zip`);
3. lectura de la versión en `[workspace.package].version` (en `Cargo.toml`);
4. notas extraídas de la sección `## [versión]` de `CHANGELOG.md`;
5. creación del release `vX.Y.Z` con los artefactos y `SHA256SUMS.txt`.

Si la etiqueta ya existe, el release no se recrea. Para publicar una versión
nueva, actualiza la versión y el `CHANGELOG.md`, haz merge de `develop` en `main`
y el pipeline se encarga del resto.

## Licencia

MIT OR Apache-2.0 — consulta `LICENSE` y `LICENSE-APACHE`. OpenH264 se
distribuye bajo BSD-2-Clause.
