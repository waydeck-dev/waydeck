use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use openssl::ssl::{SslAcceptor, SslMethod, SslVerifyMode};
use openssl::x509::X509;
use tracing::{debug, info, warn};

use crate::crypto::hex_decode;
use crate::identity::ServerIdentity;
use crate::pairing::PairingManager;
use crate::rtsp::PendingLaunchParams;
use crate::MoonlightAppEntry;

pub struct HttpSharedState {
    pub hostname: String,
    pub http_port: u16,
    pub https_port: u16,
    pub rtsp_port: u16,
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub identity: Arc<ServerIdentity>,
    pub pairing: Arc<PairingManager>,
    pub apps: RwLock<Vec<MoonlightAppEntry>>,
    pub current_game_id: AtomicU32,
    pub pending_launch: Arc<Mutex<Option<PendingLaunchParams>>>,
    pub on_launch_app: Arc<dyn Fn(String) + Send + Sync>,
    pub on_cancel_session: Arc<dyn Fn() + Send + Sync>,
}

pub struct MoonlightHttpServers {
    running: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl MoonlightHttpServers {
    pub fn start(
        bind_ip: IpAddr,
        http_port: u16,
        https_port: u16,
        pin_admin_port: Option<u16>,
        shared: Arc<HttpSharedState>,
    ) -> Result<Self> {
        let running = Arc::new(AtomicBool::new(true));
        let mut threads = Vec::new();

        // 1. Plain HTTP server (47989): /serverinfo + /pair (phases 1-4)
        let http_addr = SocketAddr::new(bind_ip, http_port);
        let http_listener = TcpListener::bind(http_addr)
            .with_context(|| format!("failed to bind Moonlight HTTP on {http_addr}"))?;
        http_listener.set_nonblocking(true)?;
        {
            let run = Arc::clone(&running);
            let st = Arc::clone(&shared);
            threads.push(
                thread::Builder::new()
                    .name("moonlight-http".into())
                    .spawn(move || {
                        while run.load(Ordering::Relaxed) {
                            match http_listener.accept() {
                                Ok((stream, peer)) => {
                                    let st_c = Arc::clone(&st);
                                    thread::spawn(move || {
                                        handle_plain_http(stream, peer, st_c);
                                    });
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(10));
                                }
                                Err(e) => {
                                    warn!(error = %e, "Moonlight HTTP accept error");
                                    thread::sleep(Duration::from_millis(25));
                                }
                            }
                        }
                    })?,
            );
        }

        // 2. HTTPS mTLS server (47984): /serverinfo, /pair(phase 5), /applist, /appasset, /launch, /resume, /cancel, /unpair
        let https_addr = SocketAddr::new(bind_ip, https_port);
        let https_listener = TcpListener::bind(https_addr)
            .with_context(|| format!("failed to bind Moonlight HTTPS on {https_addr}"))?;
        https_listener.set_nonblocking(true)?;

        let mut acceptor_builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls())?;
        acceptor_builder.set_private_key(&shared.identity.pkey)?;
        acceptor_builder.set_certificate(&shared.identity.cert)?;
        // Accept self-signed Moonlight client certs and verify against our paired store in application layer.
        acceptor_builder.set_verify_callback(SslVerifyMode::PEER, |_preverify_ok, _ctx| true);
        let acceptor = Arc::new(acceptor_builder.build());

        {
            let run = Arc::clone(&running);
            let st = Arc::clone(&shared);
            let acc = Arc::clone(&acceptor);
            threads.push(
                thread::Builder::new()
                    .name("moonlight-https".into())
                    .spawn(move || {
                        while run.load(Ordering::Relaxed) {
                            match https_listener.accept() {
                                Ok((stream, peer)) => {
                                    let st_c = Arc::clone(&st);
                                    let acc_c = Arc::clone(&acc);
                                    thread::spawn(move || {
                                        handle_https(stream, peer, acc_c, st_c);
                                    });
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(10));
                                }
                                Err(e) => {
                                    warn!(error = %e, "Moonlight HTTPS accept error");
                                    thread::sleep(Duration::from_millis(25));
                                }
                            }
                        }
                    })?,
            );
        }

        // 3. Optional lightweight localhost PIN admin server (disabled when full Waydeck Web UI binds this port).
        if let Some(pin_port) = pin_admin_port {
            let pin_addr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), pin_port);
            match TcpListener::bind(pin_addr) {
                Ok(pin_listener) => {
                    pin_listener.set_nonblocking(true)?;
                    let run = Arc::clone(&running);
                    let st = Arc::clone(&shared);
                    info!(url = format!("http://{pin_addr}/"), "Moonlight PIN admin UI listening");
                    threads.push(
                        thread::Builder::new()
                            .name("moonlight-pin-admin".into())
                            .spawn(move || {
                                while run.load(Ordering::Relaxed) {
                                    match pin_listener.accept() {
                                        Ok((stream, _peer)) => {
                                            let st_c = Arc::clone(&st);
                                            thread::spawn(move || handle_pin_admin(stream, st_c));
                                        }
                                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                            thread::sleep(Duration::from_millis(20));
                                        }
                                        Err(_) => thread::sleep(Duration::from_millis(50)),
                                    }
                                }
                            })?,
                    );
                }
                Err(e) => {
                    warn!(error = %e, %pin_addr, "failed binding local PIN admin endpoint");
                }
            }
        }

        Ok(Self { running, threads })
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for MoonlightHttpServers {
    fn drop(&mut self) {
        self.shutdown();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn handle_plain_http(mut stream: TcpStream, peer: SocketAddr, shared: Arc<HttpSharedState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let local_ip = stream
        .local_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into());

    let Some(req) = read_http_request(&mut stream) else {
        return;
    };
    debug!(%peer, path = %req.path, "Moonlight HTTP request");

    let (status, content_type, body) = match req.path.as_str() {
        "/serverinfo" => (
            "200 OK",
            "application/xml",
            build_serverinfo_xml(&shared, &local_ip, false, None).into_bytes(),
        ),
        "/pair" => (
            "200 OK",
            "application/xml",
            shared.pairing.handle_http_pair(&req.query).into_bytes(),
        ),
        "/unpair" => {
            if let Some(uid) = req.query.get("uniqueid") {
                let _ = shared.identity.remove_paired_client(uid);
            }
            (
                "200 OK",
                "application/xml",
                b"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"></root>"
                    .to_vec(),
            )
        }
        _ => (
            "404 Not Found",
            "text/plain",
            b"Not Found".to_vec(),
        ),
    };
    let _ = write_http_response(&mut stream, status, content_type, &body);
}

fn handle_https(
    stream: TcpStream,
    peer: SocketAddr,
    acceptor: Arc<SslAcceptor>,
    shared: Arc<HttpSharedState>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let local_ip = stream
        .local_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into());

    let mut tls = match acceptor.accept(stream) {
        Ok(s) => s,
        Err(e) => {
            debug!(%peer, error = %e, "Moonlight HTTPS TLS handshake failed");
            return;
        }
    };

    let peer_cert: Option<X509> = tls.ssl().peer_certificate();
    let is_paired = peer_cert
        .as_ref()
        .map(|c| shared.identity.is_cert_paired(c))
        .unwrap_or(false);

    let Some(req) = read_http_request(&mut tls) else {
        return;
    };
    debug!(%peer, path = %req.path, is_paired, "Moonlight HTTPS request");

    let (status, content_type, body) = match req.path.as_str() {
        "/serverinfo" => (
            "200 OK",
            "application/xml",
            build_serverinfo_xml(&shared, &local_ip, true, peer_cert.as_ref()).into_bytes(),
        ),
        "/pair" => (
            "200 OK",
            "application/xml",
            shared
                .pairing
                .handle_https_pair_challenge(peer_cert.as_ref())
                .into_bytes(),
        ),
        "/unpair" => {
            if let Some(uid) = req.query.get("uniqueid") {
                let _ = shared.identity.remove_paired_client(uid);
            }
            (
                "200 OK",
                "application/xml",
                b"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"></root>"
                    .to_vec(),
            )
        }
        "/applist" => {
            if !is_paired {
                ("401 Unauthorized", "application/xml", unauthorized_xml())
            } else {
                (
                    "200 OK",
                    "application/xml",
                    build_applist_xml(&shared).into_bytes(),
                )
            }
        }
        "/appasset" => {
            let app_num = req.query.get("appid").and_then(|s| s.parse::<u32>().ok());
            let png = app_num.and_then(|id| {
                let apps = shared.apps.read().unwrap();
                apps.iter()
                    .find(|a| a.numeric_id == id)
                    .and_then(|a| a.box_art_png.clone())
            });
            if let Some(bytes) = png {
                ("200 OK", "image/png", bytes)
            } else {
                // Return 404 when no custom box art is available so Moonlight renders its
                // native fallback tile WITH the app title visible (instead of stretching a 1x1 pixel).
                ("404 Not Found", "text/plain", b"No box art".to_vec())
            }
        }
        "/launch" | "/resume" => {
            if !is_paired {
                ("401 Unauthorized", "application/xml", unauthorized_xml())
            } else {
                let xml = handle_launch_or_resume(&shared, &local_ip, &req.query, req.path == "/resume");
                ("200 OK", "application/xml", xml.into_bytes())
            }
        }
        "/cancel" => {
            if !is_paired {
                ("401 Unauthorized", "application/xml", unauthorized_xml())
            } else {
                shared.current_game_id.store(0, Ordering::Relaxed);
                *shared.pending_launch.lock().unwrap() = None;
                (shared.on_cancel_session)();
                (
                    "200 OK",
                    "application/xml",
                    b"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><cancel>1</cancel></root>".to_vec(),
                )
            }
        }
        _ => ("404 Not Found", "text/plain", b"Not Found".to_vec()),
    };

    let _ = write_http_response(&mut tls, status, content_type, &body);
    let _ = tls.shutdown();
}

fn handle_pin_admin(mut stream: TcpStream, shared: Arc<HttpSharedState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };

    if req.path == "/pin" {
        let pin = req
            .query
            .get("pin")
            .cloned()
            .or_else(|| {
                let body_str = String::from_utf8_lossy(&req.body);
                body_str
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("pin="))
                    .map(|s| s.trim().to_owned())
                    .or_else(|| Some(body_str.trim().to_owned()))
            })
            .unwrap_or_default();

        match shared.pairing.submit_pin(&pin) {
            Ok(()) => {
                let _ = write_http_response(
                    &mut stream,
                    "200 OK",
                    "text/plain",
                    b"PIN accepted\n",
                );
            }
            Err(e) => {
                let _ = write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    format!("Error: {e}\n").as_bytes(),
                );
            }
        }
        return;
    }

    let pending_html = match shared.pairing.pending_request() {
        Some(p) => format!(
            "<p><strong>Pending pairing request:</strong> {} ({})</p>",
            xml_escape(&p.client_name),
            xml_escape(&p.unique_id)
        ),
        None => "<p>No active pairing request yet. Click this host in Moonlight first, then enter the 4-digit PIN below.</p>".into(),
    };
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Waydeck Moonlight Pairing</title></head>\
         <body style=\"font-family:sans-serif;max-width:480px;margin:40px auto;padding:0 16px\">\
         <h2>Waydeck — Moonlight Pairing</h2>\
         {pending_html}\
         <form method=\"POST\" action=\"/pin\">\
         <input name=\"pin\" maxlength=\"4\" pattern=\"[0-9]{{4}}\" placeholder=\"1234\" autofocus required style=\"font-size:24px;width:120px;text-align:center\">\
         <button type=\"submit\" style=\"font-size:18px;margin-left:8px;padding:6px 16px\">Pair</button>\
         </form>\
         <p style=\"color:#666;margin-top:20px\">Paired clients: {}</p>\
         </body></html>",
        shared.identity.paired_count()
    );
    let _ = write_http_response(&mut stream, "200 OK", "text/html; charset=utf-8", html.as_bytes());
}

fn handle_launch_or_resume(
    shared: &HttpSharedState,
    local_ip: &str,
    query: &HashMap<String, String>,
    is_resume: bool,
) -> String {
    let app_num: u32 = query
        .get("appid")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| {
            let cur = shared.current_game_id.load(Ordering::Relaxed);
            if cur != 0 { cur } else { 1 }
        });

    let app_id = {
        let apps = shared.apps.read().unwrap();
        apps.iter()
            .find(|a| a.numeric_id == app_num)
            .or_else(|| apps.first())
            .map(|a| a.id.clone())
            .unwrap_or_else(|| "default".into())
    };

    let (mut width, mut height, mut fps) = (
        shared.default_width,
        shared.default_height,
        shared.default_fps,
    );
    if let Some(mode) = query.get("mode") {
        let parts: Vec<&str> = mode.split('x').collect();
        if parts.len() == 3 {
            if let Ok(w) = parts[0].parse::<u32>() {
                width = w;
            }
            if let Ok(h) = parts[1].parse::<u32>() {
                height = h;
            }
            if let Ok(f) = parts[2].parse::<u32>() {
                fps = f;
            }
        }
    }

    let mut rikey = [0u8; 16];
    if let Some(rikey_hex) = query.get("rikey")
        && let Ok(bytes) = hex_decode(rikey_hex)
        && bytes.len() == 16
    {
        rikey.copy_from_slice(&bytes);
    }
    let rikeyid: u32 = query
        .get("rikeyid")
        .and_then(|s| s.parse::<i64>().ok())
        .map(|v| v as u32)
        .unwrap_or(0);
    let hdr_mode = query.get("hdrMode").map(String::as_str) == Some("1");

    *shared.pending_launch.lock().unwrap() = Some(PendingLaunchParams {
        app_numeric_id: app_num,
        app_id: app_id.clone(),
        client_name: "Moonlight".into(),
        rikey,
        rikeyid,
        width,
        height,
        fps,
        hdr_mode,
    });
    shared.current_game_id.store(app_num, Ordering::Relaxed);

    if !is_resume {
        (shared.on_launch_app)(app_id.clone());
    }

    let rtsp_url = format!("rtsp://{local_ip}:{}", shared.rtsp_port);
    let tag = if is_resume { "resume" } else { "gamesession" };
    info!(
        app_num,
        app_id = %app_id,
        res = format!("{width}x{height}@{fps}"),
        rtsp_url = %rtsp_url,
        is_resume,
        "Moonlight session launch/resume accepted"
    );

    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <root status_code=\"200\">\
         <{tag}>1</{tag}>\
         <sessionUrl0>{rtsp_url}</sessionUrl0>\
         </root>"
    )
}

fn build_serverinfo_xml(
    shared: &HttpSharedState,
    local_ip: &str,
    is_https: bool,
    peer_cert: Option<&X509>,
) -> String {
    let pair_status = if is_https {
        if peer_cert
            .map(|c| shared.identity.is_cert_paired(c))
            .unwrap_or(false)
        {
            1
        } else {
            0
        }
    } else {
        0
    };
    let current_game = shared.current_game_id.load(Ordering::Relaxed);
    let state = if current_game != 0 {
        "SUNSHINE_SERVER_BUSY"
    } else {
        "SUNSHINE_SERVER_FREE"
    };
    // ServerCodecModeSupport bitmask:
    // H264(0x1) | HEVC(0x100) | HEVC_MAIN10(0x200) | AV1_MAIN8(0x10000) | AV1_MAIN10(0x20000)
    let codec_support: u32 = 0x0003_0301;

    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <root status_code=\"200\">\
         <hostname>{}</hostname>\
         <appversion>7.1.431.-1</appversion>\
         <GfeVersion>3.23.0.74</GfeVersion>\
         <uniqueid>{}</uniqueid>\
         <HttpsPort>{}</HttpsPort>\
         <ExternalPort>{}</ExternalPort>\
         <MaxLumaPixelsHEVC>1869449984</MaxLumaPixelsHEVC>\
         <mac>00:00:00:00:00:00</mac>\
         <LocalIP>{local_ip}</LocalIP>\
         <ServerCodecModeSupport>{codec_support}</ServerCodecModeSupport>\
         <PairStatus>{pair_status}</PairStatus>\
         <currentgame>{current_game}</currentgame>\
         <state>{state}</state>\
         <SupportedDisplayMode>\
           <DisplayMode><Width>{}</Width><Height>{}</Height><RefreshRate>{}</RefreshRate></DisplayMode>\
           <DisplayMode><Width>1920</Width><Height>1080</Height><RefreshRate>60</RefreshRate></DisplayMode>\
           <DisplayMode><Width>1920</Width><Height>1080</Height><RefreshRate>120</RefreshRate></DisplayMode>\
           <DisplayMode><Width>2560</Width><Height>1440</Height><RefreshRate>60</RefreshRate></DisplayMode>\
           <DisplayMode><Width>2560</Width><Height>1440</Height><RefreshRate>120</RefreshRate></DisplayMode>\
           <DisplayMode><Width>3840</Width><Height>2160</Height><RefreshRate>60</RefreshRate></DisplayMode>\
         </SupportedDisplayMode>\
         </root>",
        xml_escape(&shared.hostname),
        xml_escape(&shared.identity.unique_id),
        shared.https_port,
        shared.http_port,
        shared.default_width,
        shared.default_height,
        shared.default_fps,
    )
}

fn build_applist_xml(shared: &HttpSharedState) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\">");
    let apps = shared.apps.read().unwrap();
    for app in apps.iter() {
        xml.push_str(&format!(
            "<App><IsHdrSupported>1</IsHdrSupported><AppTitle>{}</AppTitle><ID>{}</ID></App>",
            xml_escape(&app.title),
            app.numeric_id
        ));
    }
    xml.push_str("</root>");
    xml
}

fn unauthorized_xml() -> Vec<u8> {
    b"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"401\" status_message=\"Unauthorized\"></root>".to_vec()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

struct ParsedHttpRequest {
    path: String,
    query: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request<R: Read>(reader: &mut R) -> Option<ParsedHttpRequest> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        match reader.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return None,
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_str.split("\r\n");
    let first = lines.next()?;
    let target = first.split_whitespace().nth(1)?;
    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q),
        None => (target.to_owned(), ""),
    };

    let mut query = HashMap::new();
    for pair in query_str.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(k.to_owned(), url_decode(v));
        }
    }

    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }

    let body_start = header_end + 4;
    let total_needed = body_start + content_len;
    while buf.len() < total_needed {
        match reader.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let body = buf[body_start..total_needed.min(buf.len())].to_vec();

    Some(ParsedHttpRequest { path, query, body })
}

fn write_http_response<W: Write>(
    writer: &mut W,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(header.as_bytes())?;
    writer.write_all(body)?;
    writer.flush()
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex_str, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
