# WebcamToRTSP

[English](README.md) · **Português (Brasil)** · [Español](README.es.md)

Transforme qualquer webcam USB em um feed **RTSP/RTSPS** com URL protegida por
token:

```text
rtsps://192.0.2.10:7441/SEU_TOKEN?enableSrtp
```

Não há usuário/senha: o token na URL é a credencial. O aplicativo roda em
segundo plano (bandeja do sistema ou daemon), descobre webcams USB
automaticamente e publica vídeo H.264 e áudio do microfone por câmera.

## Estado atual

| Recurso | Windows | Linux |
| --- | --- | --- |
| Captura de vídeo nativa | Media Foundation | V4L2 |
| H.264 | OpenH264 (software, embutido) ou passthrough nativo | OpenH264 (software, embutido) ou passthrough nativo |
| RTSP / RTSPS | ✅ | ✅ |
| SRTP (SDES) | ✅ | ✅ |
| Múltiplos clientes | ✅ | ✅ |
| Hotplug USB | ✅ | ✅ |
| Bandeja do sistema | ✅ | ✅ (StatusNotifierItem) |
| Painel local | ✅ | ✅ |
| Controles de imagem/câmera | ✅ DirectShow | ✅ V4L2 |
| LED/torch | ⚠️ conforme o driver | ✅ quando exposto pelo driver |
| Microfone | ✅ PCMU 8 kHz | ✅ PCMU 8 kHz |
| Empacotamento | `.exe` | `.deb` + systemd |

Requisitos de mídia: **nada de FFmpeg ou GStreamer em tempo de execução**. O
encoder H.264 é carregado estaticamente; o áudio usa G.711 µ-law (PCMU), que
todo cliente RTSP entende.

> O LED é controlado pelo firmware/driver da câmera. Muitas webcams o mantêm
> aceso sempre que o sensor está ativo. O app expõe LED/torch somente quando o
> dispositivo realmente publica esse controle (comum no V4L2; raro no
> DirectShow do Windows).

## Instalação

Baixe a release mais recente em
[GitHub Releases](https://github.com/roalvesrj/WebcamToRTSP/releases/latest).
Os `.exe`/`.zip`, o `.deb` e o tar.gz de Linux são gerados pelo pipeline de CI
a cada merge na `main`; compilar a partir do código só é necessário para
desenvolvimento.

### Windows

1. Baixe `webcam2rtsp-windows-x86_64-setup.exe` e execute o instalador.
2. Abra o **WebcamToRTSP** pelo Menu Iniciar; o instalador pode adicionar a
   opção "Iniciar com o Windows".

O ícone aparece na bandeja; o menu mostra a URL de cada câmera e permite
copiá-la. `--headless` roda sem bandeja e `--no-dashboard` desliga o painel
local.

O `webcam2rtsp-windows-x86_64.zip` é a versão portátil (sem instalador). Para
ela, crie um atalho em `shell:startup` apontando para
`webcam2rtsp.exe run --background`.

### Linux (Ubuntu/Debian)

Instale o pacote Debian:

```bash
sudo dpkg -i webcam2rtsp_*.deb
systemctl --user daemon-reload
systemctl --user enable --now webcam2rtsp
```

Ou extraia `webcam2rtsp-linux-x86_64.tar.gz` e execute o binário:

```bash
./webcam2rtsp run --headless
```

Para a bandeja no Linux é necessário um host StatusNotifierItem (KDE, ou GNOME
com a extensão AppIndicator). Sem ele, use `--headless` e o painel local.

## Uso

### Listar câmeras e URLs

```bash
webcam2rtsp list
webcam2rtsp urls
```

### Assistir

```bash
ffplay -rtsp_transport tcp "rtsp://192.0.2.10:7440/SEU_TOKEN"
ffplay -rtsp_transport tcp -tls_verify 0 "rtsps://192.0.2.10:7441/SEU_TOKEN?enableSrtp"
```

VLC: *Mídia → Abrir fluxo de rede*. Para RTSPS self-signed, aceite o
certificado. O painel local oferece o `cert.pem` para instalação.

## Como funciona

```text
 USB webcam / microfone
    │  NV12 / YUYV / MJPEG / H.264 nativo + PCM
    ▼
 capture thread ──► OpenH264 ──► GOP cache ──► RTP H.264
    │                                          │
    └── controles (V4L2 / DirectShow)          ├─ RTSP  :7440 (TCP/UDP)
                                               ├─ RTSPS :7441 (TLS + SRTP)
 microphone ──► PCMU 8 kHz ──► RTP áudio       └─ RTCP  (SR)
```

- Uma thread de captura por câmera; o runtime tokio cuida de rede e do painel.
- Cada câmera recebe um token aleatório persistido; trocar o token invalida as
  URLs antigas.
- O cache de GOP permite que um cliente novo comece no keyframe mais recente.
- Reiniciar a captura mantém o mesmo stream lógico: clientes conectados
  continuam assistindo quando a câmera volta.
- O servidor aceita RTP por UDP ou intercalado no TCP. RTSPS usa TCP.
- SRTP usa SDES (`a=crypto` no SDP) com uma chave nova a cada DESCRIBE e uma
  chave distinta por trilha (vídeo e áudio não compartilham material de chave).
- `video.codec = "auto"` tenta o H.264 nativo da câmera (passthrough) e cai para
  o OpenH264 quando o dispositivo não oferece; `"copy"` exige o nativo e falha
  explicitamente quando ele não existe. Access units AVCC são convertidos para
  Annex-B automaticamente.
- Áudio é publicado como uma faixa `m=audio` separada (`PCMU/8000`). O
  microfone é escolhido pelo nome da câmera; `audio.device = "default"` usa a
  entrada padrão do sistema. Áudio vem habilitado por padrão, mas só é
  publicado quando a câmera tem um microfone correspondente.

## Configuração

Localização:

- Windows: `%APPDATA%\webcam2rtsp\config.toml`
- Linux: `${XDG_CONFIG_HOME:-~/.config}/webcam2rtsp/config.toml`
- Logs: `.../webcam2rtsp/logs/` (diretório `0700` no Linux, 14 arquivos
  diários mantidos, tokens são redigidos)
- Certificado: `.../webcam2rtsp/tls/`

Exemplo:

```toml
version = 1

[server]
bind = "0.0.0.0"
rtsp_port = 7440
rtsps_port = 7441
dashboard_port = 8787
# advertise = "192.0.2.10" # padrão: primeiro IPv4 local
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
# device = "default" # ou parte do nome de uma entrada (ex.: "USB Camera")
codec = "pcmu"
bitrate_kbps = 64
```

Ajustes são aplicados ao reiniciar o stream. O painel local permite alterar
controles sem editar o arquivo.

### Controles

O painel lista apenas o que o driver reporta: brilho, contraste, saturação,
matiz, nitidez, gama, balanço de branco (manual/auto), exposição (manual/auto),
ganho, foco, zoom, pan/tilt etc. No Windows os controles vêm de
`IAMVideoProcAmp`/`IAMCameraControl` (DirectShow); no Linux, de
`VIDIOC_QUERY_EXT_CTRL`.

## Segurança

O token é uma **capacidade**: qualquer pessoa com a URL pode assistir. Trate a
URL como senha.

- O painel HTTP escuta apenas em `127.0.0.1`, valida `Host`/`Origin` e não tem
  CORS aberto.
- `/api/state` expõe as URLs; não encaminhe a porta do painel no roteador.
- RTSPS usa certificado self-signed gerado na primeira execução; quando o IP
  anunciado muda, o certificado é regenerado (os SANs incluem esse IP).
- SRTP protege o transporte de mídia, mas a chave é negociada no SDP; use
  RTSPS para proteger a negociação.
- Tokens ficam no `config.toml` (`0600` no Linux) e são redigidos dos logs. O
  banner de inicialização mostra as URLs completas apenas quando o stdout é um
  terminal; com saída redirecionada (systemd/journal) o token aparece como
  `***` — consulte o painel local ou a bandeja.
- Não há autenticação por usuário/senha; revogar acesso = remover a câmera ou
  gerar um novo token.
- Firewall: libere as portas 7440/7441 apenas para a rede local.
- O app não tem "instância única" própria: o bind das portas impede uma segunda
  instância de subir.

## Empacotamento

As releases são geradas pelo pipeline ao fazer merge em `main` (`.deb`,
`webcam2rtsp-linux-x86_64.tar.gz` e `webcam2rtsp-windows-x86_64.zip`). Usuários
finais devem baixar esses artefatos em GitHub Releases; os passos abaixo
reproduzem o empacotamento localmente para mantenedores.

### Linux (.deb)

```bash
cargo install cargo-deb
cargo deb -p webcam2rtsp
sudo dpkg -i target/debian/webcam2rtsp_*.deb
systemctl --user daemon-reload
systemctl --user enable --now webcam2rtsp
```

A unidade systemd de usuário está em `packaging/webcam2rtsp.service`.
Adicione seu usuário aos grupos `video` e `audio` quando necessário:

```bash
sudo usermod -aG video,audio "$USER"
```

### Windows (.zip e setup)

O pipeline publica o zip portátil e o instalador Inno Setup. Para reproduzi-los
localmente, compile com `cargo build --release`, compacte
`target\release\webcam2rtsp.exe` com a documentação e as licenças e compile o
instalador:

```powershell
$version = (Select-String Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches.Groups[1].Value
iscc "/DAppVersion=$version" packaging\webcam2rtsp.iss
```

## Solução de problemas

- **404 ao abrir a URL**: token errado ou câmera desplugada.
- **Tela preta / sem frames**: verifique `webcam2rtsp list`; feche outros apps
  que estejam usando a câmera (a captura é exclusiva).
- **Sem áudio**: o microfone da câmera precisa aparecer em
  `webcam2rtsp list`/painel; use `audio.device = "default"` ou parte do nome do
  dispositivo. Áudio é PCMU 8 kHz mono.
- **RTSPS não conecta**: o certificado é self-signed; use `-tls_verify 0` no
  ffmpeg ou aceite o certificado no cliente.
- **Somente 30 fps no papel, mas menos na prática**: webcams reduzem o frame
  rate com pouca luz (exposição automática).
- **Linux sem bandeja**: instale um host StatusNotifierItem ou use
  `--headless` com o painel local.
- **As URLs mostram `127.0.0.1`**: o app não conseguiu descobrir o IP da LAN.
  Defina `server.advertise` no `config.toml` ou garanta que o serviço tenha
  acesso a `AF_NETLINK` (a unidade systemd já inclui). Para uso apenas local,
  defina `WEBCAM2RTSP_ALLOW_LOOPBACK_ADVERTISE=1`.
- **Tela preta com `codec = "auto"`/`"copy"`**: a câmera aceitou H.264 nativo
  mas não envia SPS/PPS no fluxo. Use `codec = "h264"` para forçar o encoder
  por software.
- **A porta já está em uso ao iniciar**: o daemon sai com erro (código != 0);
  encerre a outra instância. `systemctl --user status webcam2rtsp` mostra o
  motivo.

## Compilando a partir do código

Só é necessário para desenvolvimento; os artefatos de release são gerados pelo
pipeline.

Dependências de compilação no Debian/Ubuntu:

```bash
sudo apt install build-essential pkg-config libclang-dev libasound2-dev nasm
```

Compilar e executar:

```bash
cargo build --release
./target/release/webcam2rtsp run --headless
```

No Windows:

```powershell
cargo build --release
.\target\release\webcam2rtsp.exe run
```

## Desenvolvimento

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Todo push (em qualquer branch) e todo pull request rodam a CI (fmt, clippy,
testes em Linux e Windows e `cargo audit`). O merge para `main` dispara o
pipeline de release:

1. fmt, clippy e testes em Linux e Windows;
2. empacotamento (`.deb`, `.tar.gz` e `.zip`);
3. leitura da versão em `[workspace.package].version` (em `Cargo.toml`);
4. notas extraídas da seção `## [versão]` do `CHANGELOG.md`;
5. criação da release `vX.Y.Z` com os artefatos e `SHA256SUMS.txt`.

Se a tag já existir, a release não é recriada. Para publicar uma versão nova,
atualize a versão e o `CHANGELOG.md`, faça merge de `develop` em `main` e o
pipeline cuida do resto.

## Licença

MIT OR Apache-2.0 — veja `LICENSE` e `LICENSE-APACHE`. O OpenH264 é
distribuído sob BSD-2-Clause.
