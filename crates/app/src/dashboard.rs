//! Loopback HTTP dashboard.
//!
//! The dashboard is intentionally bound to `127.0.0.1`: it exposes stream
//! capability URLs and camera controls, so it must never be reachable from the
//! LAN. It is written by hand over tokio to avoid pulling a web framework into
//! the binary.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, warn};

use crate::daemon::{AppState, CameraView, Command, ServerView};

/// Maximum request line size accepted by the dashboard.
const MAX_REQUEST_LINE: usize = 8 * 1024;
/// Maximum size of a single header line.
const MAX_HEADER_LINE: usize = 16 * 1024;
/// Maximum request body size accepted by the dashboard.
const MAX_BODY: usize = 8 * 1024;

/// Starts the dashboard. The port must be free.
///
/// # Errors
///
/// Returns an error when the loopback address cannot be bound.
pub fn spawn(state: Arc<AppState>, port: u16) -> std::io::Result<()> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    listener.set_nonblocking(true)?;
    let listener = TcpListener::from_std(listener)?;
    let permits = Arc::new(tokio::sync::Semaphore::new(32));
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                        continue;
                    };
                    let state = Arc::clone(&state);
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(error) = handle(stream, state, port).await {
                            debug!(%error, "dashboard request failed");
                        }
                    });
                }
                Err(error) => {
                    warn!(%error, "dashboard accept failed");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn handle(mut stream: TcpStream, state: Arc<AppState>, port: u16) -> std::io::Result<()> {
    let request =
        match tokio::time::timeout(Duration::from_secs(10), read_request(&mut stream)).await {
            Ok(Ok(Some(request))) => request,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(error)) => {
                let _ = write_response(&mut stream, 400, "text/plain", b"bad request").await;
                return Err(error);
            }
            Err(_) => return Ok(()),
        };

    let host = request.header("host").unwrap_or_default();
    let allowed_a = format!("127.0.0.1:{port}");
    let allowed_b = format!("localhost:{port}");
    if host.is_empty()
        || (!host.eq_ignore_ascii_case(&allowed_a) && !host.eq_ignore_ascii_case(&allowed_b))
    {
        let _ = write_response(&mut stream, 403, "text/plain", b"forbidden").await;
        return Ok(());
    }

    if request
        .header("sec-fetch-site")
        .is_some_and(|value| value.eq_ignore_ascii_case("cross-site"))
    {
        let _ = write_response(&mut stream, 403, "text/plain", b"forbidden").await;
        return Ok(());
    }

    if let Some(origin) = request.header("origin") {
        let allowed = format!("http://127.0.0.1:{port}");
        let allowed_localhost = format!("http://localhost:{port}");
        if origin != allowed && origin != allowed_localhost {
            let _ = write_response(&mut stream, 403, "text/plain", b"forbidden").await;
            return Ok(());
        }
    }

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/") => {
            write_response(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                PAGE.as_bytes(),
            )
            .await
        }
        ("GET", "/api/state") => {
            #[derive(Serialize)]
            struct Response<'a> {
                server: &'a ServerView,
                cameras: &'a [CameraView],
            }
            let views = state
                .views
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let body = serde_json::to_vec(&Response {
                server: &state.server,
                cameras: &views,
            })
            .unwrap_or_default();
            write_response(&mut stream, 200, "application/json", &body).await
        }
        ("GET", "/cert.pem") => match certificate_pem() {
            Ok(body) => write_response(&mut stream, 200, "application/x-pem-file", &body).await,
            Err(error) => {
                let message = format!("certificate unavailable: {error}");
                write_response(&mut stream, 404, "text/plain", message.as_bytes()).await
            }
        },
        ("POST", path) if path.starts_with("/api/controls/") => {
            if !content_type_is_json(&request) {
                return write_response(&mut stream, 415, "text/plain", b"json required").await;
            }
            let Some(rest) = path.strip_prefix("/api/controls/") else {
                return write_response(&mut stream, 404, "text/plain", b"not found").await;
            };
            let mut parts = rest.split('/');
            let (Some(camera), Some(control)) = (parts.next(), parts.next()) else {
                return write_response(&mut stream, 404, "text/plain", b"not found").await;
            };
            let Some(value) = parse_control_value(&request.body) else {
                return write_response(&mut stream, 400, "text/plain", b"invalid value").await;
            };
            let command = Command::SetControl {
                camera: percent_decode(camera),
                control: percent_decode(control),
                value,
            };
            let _ = state.commands.send(command);
            write_response(&mut stream, 202, "application/json", b"{\"ok\":true}").await
        }
        ("POST", "/api/rescan") => {
            if !content_type_is_json(&request) {
                return write_response(&mut stream, 415, "text/plain", b"json required").await;
            }
            let _ = state.commands.send(Command::Rescan);
            write_response(&mut stream, 202, "application/json", b"{\"ok\":true}").await
        }
        ("POST", path) if path == "/api/restart" || path.starts_with("/api/restart/") => {
            if !content_type_is_json(&request) {
                return write_response(&mut stream, 415, "text/plain", b"json required").await;
            }
            let camera = path
                .strip_prefix("/api/restart/")
                .filter(|value| !value.is_empty())
                .map(percent_decode);
            let _ = state.commands.send(Command::Restart { camera });
            write_response(&mut stream, 202, "application/json", b"{\"ok\":true}").await
        }
        _ => write_response(&mut stream, 404, "text/plain", b"not found").await,
    }
}

fn certificate_pem() -> std::io::Result<Vec<u8>> {
    let path = webcam2rtsp_core::paths::tls_dir()
        .map_err(|error| std::io::Error::other(error.to_string()))?
        .join("cert.pem");
    std::fs::read(path)
}

fn content_type_is_json(request: &HttpRequest) -> bool {
    request
        .header("content-type")
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"))
}

fn parse_control_value(body: &[u8]) -> Option<webcam2rtsp_core::ControlValue> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let value = value.get("value")?;
    if let Some(boolean) = value.as_bool() {
        Some(webcam2rtsp_core::ControlValue::Boolean(boolean))
    } else {
        value.as_i64().map(webcam2rtsp_core::ControlValue::Integer)
    }
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream);
    let Some(request_line) = read_line_bounded(&mut reader, MAX_REQUEST_LINE).await? else {
        return Ok(None);
    };

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") || method.is_empty() || !path.starts_with('/') {
        return Err(std::io::Error::other("invalid request line"));
    }

    let mut headers = Vec::new();
    let mut header_bytes = request_line.len();
    loop {
        let Some(line) = read_line_bounded(&mut reader, MAX_HEADER_LINE).await? else {
            break;
        };
        if line.is_empty() {
            break;
        }
        header_bytes += line.len();
        if header_bytes > 16 * 1024 || headers.len() > 64 {
            return Err(std::io::Error::other("headers too large"));
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return Err(std::io::Error::other("body too large"));
    }
    let mut body = vec![0_u8; length];
    if length > 0 {
        reader.read_exact(&mut body).await?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

/// Reads one CRLF-terminated line without allowing the buffer to grow past
/// `limit` bytes. `BufRead::read_line` would keep allocating until a newline
/// arrives, which is a local denial of service on a loopback listener.
async fn read_line_bounded<R>(reader: &mut R, limit: usize) -> std::io::Result<Option<String>>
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
                Err(std::io::Error::other("unterminated line"))
            };
        }
        if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
            if out.len() + position > limit {
                return Err(std::io::Error::other("line too long"));
            }
            out.extend_from_slice(&available[..position]);
            reader.consume(position + 1);
            // Drop the CR of a CRLF pair, matching the RTSP parser.
            let line = out.strip_suffix(b"\r").unwrap_or(&out);
            return Ok(Some(String::from_utf8_lossy(line).into_owned()));
        }
        if out.len() + available.len() > limit {
            return Err(std::io::Error::other("line too long"));
        }
        out.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let write = async {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            415 => "Unsupported Media Type",
            _ => "OK",
        };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\n\
             Content-Type: {content_type}\r\n\
             Content-Length: {}\r\n\
             Cache-Control: no-store\r\n\
             Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:\r\n\
             X-Frame-Options: DENY\r\n\
             X-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.shutdown().await
    };

    match tokio::time::timeout(Duration::from_secs(10), write).await {
        Ok(result) => result,
        Err(_) => Err(std::io::Error::other("dashboard write timed out")),
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const PAGE: &str = r##"<!doctype html>
<html lang="pt-BR">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>WebcamToRTSP</title>
<style>
  :root {
    color-scheme: dark;
    --bg: #0b1017;
    --panel: #131a24;
    --panel-2: #182231;
    --line: #243044;
    --text: #e6edf7;
    --muted: #8b9ab0;
    --accent: #5aa9ff;
    --good: #45d483;
    --bad: #ff6b6b;
    --warn: #f0b429;
    --mono: ui-monospace, SFMono-Regular, "Cascadia Code", Consolas, monospace;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; padding: 32px 20px 64px;
    background: radial-gradient(1200px 600px at 20% -10%, #142033 0%, var(--bg) 55%);
    color: var(--text);
    font: 15px/1.5 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
  }
  main { max-width: 1080px; margin: 0 auto; }
  header { display: flex; flex-wrap: wrap; gap: 16px; align-items: center; justify-content: space-between; margin-bottom: 24px; }
  h1 { font-size: 24px; letter-spacing: -0.02em; margin: 0; }
  h1 span { color: var(--accent); }
  .server { color: var(--muted); font-size: 13px; font-family: var(--mono); }
  .toolbar { display: flex; gap: 8px; }
  button {
    font: inherit; color: var(--text); background: var(--panel-2);
    border: 1px solid var(--line); border-radius: 8px; padding: 7px 12px; cursor: pointer;
  }
  button:hover { border-color: var(--accent); }
  button:focus-visible, input:focus-visible, select:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(340px, 1fr)); gap: 16px; }
  article { background: linear-gradient(180deg, var(--panel) 0%, #101720 100%); border: 1px solid var(--line); border-radius: 14px; padding: 18px; }
  .top { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
  h2 { font-size: 17px; margin: 0; overflow-wrap: anywhere; }
  .pill { font-size: 12px; padding: 3px 9px; border-radius: 999px; border: 1px solid var(--line); color: var(--muted); white-space: nowrap; }
  .pill.on { color: #06210f; background: var(--good); border-color: transparent; font-weight: 600; }
  .pill.off { color: var(--bad); border-color: #5a2b2b; }
  .url { margin-top: 14px; }
  .url label { display: block; font-size: 12px; color: var(--muted); margin-bottom: 6px; }
  .row { display: flex; gap: 8px; }
  .row code {
    flex: 1; min-width: 0; background: #0a111a; border: 1px solid var(--line); border-radius: 8px;
    padding: 8px 10px; font-family: var(--mono); font-size: 12px; overflow-x: auto; white-space: nowrap;
  }
  .meta { display: flex; flex-wrap: wrap; gap: 12px; margin-top: 12px; color: var(--muted); font-size: 13px; }
  .error { margin-top: 12px; padding: 9px 11px; border-radius: 8px; background: #2a1414; border: 1px solid #5a2b2b; color: #ffb3b3; font-size: 13px; }
  details { margin-top: 14px; border-top: 1px solid var(--line); padding-top: 10px; }
  summary { cursor: pointer; color: var(--muted); font-size: 13px; }
  .control { display: grid; grid-template-columns: 1fr auto; gap: 6px 12px; align-items: center; margin-top: 12px; }
  .control label { font-size: 13px; }
  .control output { font-family: var(--mono); font-size: 12px; color: var(--muted); }
  .control input[type="range"] { grid-column: 1 / -1; width: 100%; accent-color: var(--accent); }
  .control select, .control input[type="checkbox"] { justify-self: end; }
  .control select { font: inherit; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 6px; padding: 4px 6px; }
  .empty { border: 1px dashed var(--line); border-radius: 14px; padding: 28px; color: var(--muted); text-align: center; }
  .sr-only {
    position: absolute; width: 1px; height: 1px; padding: 0; margin: -1px;
    overflow: hidden; clip: rect(0 0 0 0); white-space: nowrap; border: 0;
  }
  footer { max-width: 1080px; margin: 28px auto 0; color: var(--muted); font-size: 12px; }
  footer a { color: var(--accent); }
  @media (prefers-reduced-motion: no-preference) { article { transition: border-color .15s; } article:hover { border-color: #2f4260; } }
</style>
</head>
<body>
<main>
  <header>
    <div>
      <h1>Webcam<span>To</span>RTSP</h1>
      <div class="server" id="server">carregando…</div>
    </div>
    <div class="toolbar">
      <button id="rescan" type="button">Procurar câmeras</button>
      <button id="restart" type="button">Reiniciar streams</button>
    </div>
  </header>
  <p id="status" class="sr-only" role="status" aria-live="polite"></p>
  <div class="grid" id="cameras"></div>
  <div class="empty" id="empty" hidden>Nenhuma câmera configurada. Conecte uma webcam USB.</div>
</main>
<footer>
  Painel local em 127.0.0.1. As URLs são capacidades: quem tiver o link pode assistir.
  <span id="cert-wrap" hidden>· <a href="/cert.pem">Baixar certificado</a> (RTSPS self-signed)</span>
</footer>
<script>
const $ = (selector) => document.querySelector(selector);
let last = null;

function element(tag, attributes = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attributes)) {
    if (key === "class") node.className = value;
    else if (key === "text") node.textContent = value;
    else if (key === "dataset") Object.assign(node.dataset, value);
    else node.setAttribute(key, value);
  }
  for (const child of children) {
    if (child === null || child === undefined) continue;
    node.append(child.nodeType ? child : document.createTextNode(String(child)));
  }
  return node;
}

async function copyText(text, button) {
  try {
    await navigator.clipboard.writeText(text);
    const old = button.textContent;
    button.textContent = "Copiado";
    setTimeout(() => { button.textContent = old; }, 1200);
  } catch {
    const area = element("textarea", { style: "position:fixed;opacity:0" });
    area.value = text;
    document.body.append(area);
    area.select();
    document.execCommand("copy");
    area.remove();
  }
}

function urlRow(label, url) {
  const button = element("button", { type: "button", text: "Copiar" });
  button.addEventListener("click", () => copyText(url, button));
  return element("div", { class: "url" },
    element("label", { text: label }),
    element("div", { class: "row" }, element("code", { text: url }), button)
  );
}

function controlWidget(camera, control) {
  const wrapper = element("div", { class: "control" });
  const label = element("label", { text: control.label, for: `c-${camera.id}-${control.id}` });
  wrapper.append(label);

  if (control.kind.type === "integer") {
    const { min, max, step, default: fallback } = control.kind;
    const output = element("output", { text: String(fallback) });
    const input = element("input", {
      type: "range", id: `c-${camera.id}-${control.id}`,
      min: String(min), max: String(max), step: String(step || 1), value: String(fallback)
    });
    input.addEventListener("input", () => { output.textContent = input.value; });
    input.addEventListener("change", () => setControl(camera.id, control.id, Number(input.value)));
    wrapper.append(output, input);
    return wrapper;
  }

  if (control.kind.type === "boolean") {
    const input = element("input", { type: "checkbox", id: `c-${camera.id}-${control.id}` });
    input.checked = Boolean(control.kind.default);
    input.addEventListener("change", () => setControl(camera.id, control.id, input.checked));
    wrapper.append(input);
    return wrapper;
  }

  if (control.kind.type === "menu") {
    const select = element("select", { id: `c-${camera.id}-${control.id}` });
    for (const entry of control.kind.entries) {
      const option = element("option", { value: String(entry.value), text: entry.label });
      if (entry.value === control.kind.default) option.selected = true;
      select.append(option);
    }
    select.addEventListener("change", () => setControl(camera.id, control.id, Number(select.value)));
    wrapper.append(select);
    return wrapper;
  }

  return null;
}

async function setControl(camera, control, value) {
  try {
    await fetch(`/api/controls/${encodeURIComponent(camera)}/${encodeURIComponent(control)}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ value })
    });
  } catch (error) {
    console.warn("control failed", error);
  }
}

function cameraCard(camera) {
  const state = camera.online
    ? element("span", { class: "pill on", text: "ao vivo" })
    : element("span", { class: "pill off", text: "offline" });

  const top = element("div", { class: "top" }, element("h2", { text: camera.name }), state);
  const card = element("article", {}, top);

  if (camera.rtsps) card.append(urlRow("RTSPS (token na URL)", camera.rtsps));
  card.append(urlRow("RTSP", camera.rtsp));

  card.append(element("div", { class: "meta" },
    element("span", { text: `${camera.width}×${camera.height} @ ${camera.fps} fps` }),
    element("span", { text: camera.backend }),
    element("span", { text: `${camera.viewers} cliente(s)` })
  ));

  if (camera.error) card.append(element("div", { class: "error", text: camera.error }));
  if (camera.control_error) card.append(element("div", { class: "error", text: camera.control_error }));

  if (camera.controls.length > 0) {
    const details = element("details", {});
    details.append(element("summary", { text: `Controles da câmera (${camera.controls.length})` }));
    for (const control of camera.controls) {
      if (control.read_only || control.inactive) continue;
      const widget = controlWidget(camera, control);
      if (widget) details.append(widget);
    }
    card.append(details);
  }

  return card;
}

function render(payload) {
  const server = payload.server;
  const rtsps = server.tls ? ` · RTSPS :${server.rtsps_port}${server.srtp ? " (SRTP)" : ""}` : "";
  $("#server").textContent = `${server.advertise} · RTSP :${server.rtsp_port}${rtsps}`;
  $("#cert-wrap").hidden = !server.tls;

  const container = $("#cameras");
  container.replaceChildren(...payload.cameras.map(cameraCard));
  $("#empty").hidden = payload.cameras.length > 0;

  // Only announce changes: a live region rewritten every two seconds makes
  // screen readers repeat the whole page.
  const online = payload.cameras.filter((camera) => camera.online).length;
  const status = `${online} de ${payload.cameras.length} câmera(s) ao vivo`;
  const statusNode = $("#status");
  if (statusNode.textContent !== status) statusNode.textContent = status;
}

async function postJson(path) {
  return fetch(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}"
  });
}

async function refresh() {
  try {
    const response = await fetch("/api/state", { cache: "no-store" });
    if (!response.ok) return;
    last = await response.json();
    render(last);
  } catch (error) {
    console.warn("state unavailable", error);
  }
}

$("#rescan").addEventListener("click", async () => {
  await postJson("/api/rescan");
  setTimeout(refresh, 600);
});
$("#restart").addEventListener("click", async () => {
  await postJson("/api/restart");
  setTimeout(refresh, 600);
});

refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(percent_decode("a%2Fb"), "a/b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("%€"), "%€");
    }

    #[test]
    fn parses_control_payloads() {
        assert_eq!(
            parse_control_value(br#"{"value":42}"#),
            Some(webcam2rtsp_core::ControlValue::Integer(42))
        );
        assert_eq!(
            parse_control_value(br#"{"value":true}"#),
            Some(webcam2rtsp_core::ControlValue::Boolean(true))
        );
        assert_eq!(parse_control_value(br#"{"value":"x"}"#), None);
    }

    #[tokio::test]
    async fn bounded_line_rejects_oversized_input() {
        let data = "a".repeat(64);
        let mut reader = BufReader::new(data.as_bytes());
        assert!(read_line_bounded(&mut reader, 8).await.is_err());
    }

    #[tokio::test]
    async fn bounded_line_returns_none_at_eof() {
        let mut reader = BufReader::new(&b""[..]);
        assert!(
            read_line_bounded(&mut reader, 8)
                .await
                .expect("read")
                .is_none()
        );
    }

    #[tokio::test]
    async fn bounded_line_strips_the_newline() {
        let mut reader = BufReader::new(&b"GET / HTTP/1.1\r\n"[..]);
        let line = read_line_bounded(&mut reader, 64)
            .await
            .expect("read")
            .expect("line");
        assert_eq!(line, "GET / HTTP/1.1");
    }

    #[tokio::test]
    async fn blank_crlf_line_becomes_empty() {
        let mut reader = BufReader::new(&b"\r\n"[..]);
        let line = read_line_bounded(&mut reader, 8)
            .await
            .expect("read")
            .expect("line");
        assert!(line.is_empty());
    }
}
