use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpStream, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use openssl::x509::{X509NameBuilder, X509};
use waydeck_compat_moonlight::crypto::{
    aes_cbc_decrypt, aes_ecb_decrypt, aes_ecb_encrypt, hex_decode, hex_encode, rsa_sign_sha256,
    rsa_verify_sha256, sha256, x509_signature_bytes,
};
use waydeck_compat_moonlight::{
    MoonlightAppEntry, MoonlightConfig, MoonlightEvent, MoonlightPorts, MoonlightServer,
};

fn unique_test_dir(tag: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("waydeck-ml-test-{tag}-{nanos}"))
}

fn generate_test_client_cert() -> (X509, PKey<openssl::pkey::Private>) {
    let rsa = Rsa::generate(2048).unwrap();
    let pkey = PKey::from_rsa(rsa).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "Moonlight Test Client").unwrap();
    let name = name.build();
    let mut b = X509::builder().unwrap();
    b.set_version(2).unwrap();
    let mut serial = BigNum::new().unwrap();
    serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
    let s = serial.to_asn1_integer().unwrap();
    b.set_serial_number(&s).unwrap();
    b.set_subject_name(&name).unwrap();
    b.set_issuer_name(&name).unwrap();
    b.set_pubkey(&pkey).unwrap();
    let nb = Asn1Time::days_from_now(0).unwrap();
    let na = Asn1Time::days_from_now(365).unwrap();
    b.set_not_before(&nb).unwrap();
    b.set_not_after(&na).unwrap();
    b.sign(&pkey, MessageDigest::sha256()).unwrap();
    (b.build(), pkey)
}

fn http_get(port: u16, path_and_query: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let req = format!("GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    resp.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or(resp)
}

fn https_get(
    port: u16,
    path_and_query: &str,
    client_cert: &X509,
    client_key: &PKey<openssl::pkey::Private>,
) -> String {
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    builder.set_certificate(client_cert).unwrap();
    builder.set_private_key(client_key).unwrap();
    let connector = builder.build();
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut tls = connector.connect("127.0.0.1", tcp).unwrap();
    let req = format!("GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    tls.read_to_string(&mut resp).unwrap();
    resp.split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or(resp)
}

fn xml_tag<'a>(xml: &'a str, tag: &str) -> &'a str {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open).unwrap() + open.len();
    let end = xml[start..].find(&close).unwrap() + start;
    &xml[start..end]
}

fn rtsp_exchange(port: u16, raw_req: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(raw_req.as_bytes()).unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    resp
}

#[test]
fn full_moonlight_pairing_rtsp_video_and_audio_e2e() {
    let state_dir = unique_test_dir("e2e");
    // Use an ephemeral high port family to avoid colliding with any running daemon.
    let ports = MoonlightPorts::from_http_port(51989);
    let server = MoonlightServer::start(MoonlightConfig {
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        ports,
        hostname: "WaydeckTest".into(),
        state_dir: Some(state_dir.clone()),
        default_width: 1280,
        default_height: 720,
        default_fps: 60,
        default_bitrate_kbps: 20_000,
        apps: vec![MoonlightAppEntry {
            numeric_id: 1,
            id: "test-pattern".into(),
            title: "Waydeck Test Pattern".into(),
            box_art_png: None,
        }],
        enable_mdns: false,
        enable_builtin_pin_admin: true,
        auto_pin: Some("4242".into()),
        pacing_fraction: 0.0,
        max_pacing_us: 0,
    })
    .unwrap();

    // 1. HTTP /serverinfo
    let si = http_get(ports.http, "/serverinfo");
    assert!(si.contains("<hostname>WaydeckTest</hostname>"));
    assert!(si.contains("<appversion>7.1.431.-1</appversion>"));

    // 2. 5-phase Moonlight pairing
    let (client_cert, client_key) = generate_test_client_cert();
    let client_cert_pem = client_cert.to_pem().unwrap();
    let salt = [0x11u8; 16];
    let pin = "4242";
    let mut km = Vec::new();
    km.extend_from_slice(&salt);
    km.extend_from_slice(pin.as_bytes());
    let aes_key: [u8; 16] = sha256(&km)[..16].try_into().unwrap();

    // Phase 1: getservercert
    let p1 = http_get(
        ports.http,
        &format!(
            "/pair?uniqueid=TESTCLIENT1&devicename=test&phrase=getservercert&salt={}&clientcert={}",
            hex_encode(&salt),
            hex_encode(&client_cert_pem),
        ),
    );
    assert_eq!(xml_tag(&p1, "paired"), "1");
    let server_cert_pem = hex_decode(xml_tag(&p1, "plaincert")).unwrap();
    let server_cert = X509::from_pem(&server_cert_pem).unwrap();

    // Phase 2: clientchallenge
    let client_challenge = [0x22u8; 16];
    let enc_challenge = aes_ecb_encrypt(&aes_key, &client_challenge).unwrap();
    let p2 = http_get(
        ports.http,
        &format!(
            "/pair?uniqueid=TESTCLIENT1&clientchallenge={}",
            hex_encode(&enc_challenge)
        ),
    );
    assert_eq!(xml_tag(&p2, "paired"), "1");
    let dec_resp = aes_ecb_decrypt(&aes_key, &hex_decode(xml_tag(&p2, "challengeresponse")).unwrap()).unwrap();
    let server_resp_hash = &dec_resp[0..32];
    let server_challenge = &dec_resp[32..48];

    // Phase 3: serverchallengeresp
    let client_secret = [0x33u8; 16];
    let mut c_hash_in = Vec::new();
    c_hash_in.extend_from_slice(server_challenge);
    c_hash_in.extend_from_slice(&x509_signature_bytes(&client_cert));
    c_hash_in.extend_from_slice(&client_secret);
    let c_hash = sha256(&c_hash_in);
    let enc_c_hash = aes_ecb_encrypt(&aes_key, &c_hash).unwrap();
    let p3 = http_get(
        ports.http,
        &format!(
            "/pair?uniqueid=TESTCLIENT1&serverchallengeresp={}",
            hex_encode(&enc_c_hash)
        ),
    );
    assert_eq!(xml_tag(&p3, "paired"), "1");
    let pairing_secret = hex_decode(xml_tag(&p3, "pairingsecret")).unwrap();
    let server_secret = &pairing_secret[0..16];
    let server_sig = &pairing_secret[16..];
    assert!(rsa_verify_sha256(&server_cert.public_key().unwrap(), server_secret, server_sig).unwrap());

    let mut verify_in = Vec::new();
    verify_in.extend_from_slice(&client_challenge);
    verify_in.extend_from_slice(&x509_signature_bytes(&server_cert));
    verify_in.extend_from_slice(server_secret);
    assert_eq!(&sha256(&verify_in)[..], server_resp_hash);

    // Phase 4: clientpairingsecret
    let client_sig = rsa_sign_sha256(&client_key, &client_secret).unwrap();
    let mut cps = Vec::new();
    cps.extend_from_slice(&client_secret);
    cps.extend_from_slice(&client_sig);
    let p4 = http_get(
        ports.http,
        &format!("/pair?uniqueid=TESTCLIENT1&clientpairingsecret={}", hex_encode(&cps)),
    );
    assert_eq!(xml_tag(&p4, "paired"), "1");

    // Phase 5: HTTPS pairchallenge + /applist + /launch
    let p5 = https_get(ports.https, "/pair?phrase=pairchallenge", &client_cert, &client_key);
    assert_eq!(xml_tag(&p5, "paired"), "1");

    let applist = https_get(ports.https, "/applist", &client_cert, &client_key);
    assert!(applist.contains("<AppTitle>Waydeck Test Pattern</AppTitle>"));

    // Hot-reload /applist without restarting MoonlightServer
    server.update_apps(vec![
        waydeck_compat_moonlight::MoonlightAppEntry {
            numeric_id: 1,
            id: "test-pattern".into(),
            title: "Waydeck Test Pattern".into(),
            box_art_png: None,
        },
        waydeck_compat_moonlight::MoonlightAppEntry {
            numeric_id: 42,
            id: "kde-desktop".into(),
            title: "KDE Plasma Desktop".into(),
            box_art_png: None,
        },
    ]);
    let applist_hot = https_get(ports.https, "/applist", &client_cert, &client_key);
    assert!(applist_hot.contains("<AppTitle>KDE Plasma Desktop</AppTitle>"));
    assert!(applist_hot.contains("<ID>42</ID>"));

    let rikey = [0xAAu8; 16];
    let rikeyid = 0x1234_5678u32;
    let launch = https_get(
        ports.https,
        &format!(
            "/launch?appid=1&mode=1280x720x60&rikey={}&rikeyid={}",
            hex_encode(&rikey),
            rikeyid
        ),
        &client_cert,
        &client_key,
    );
    assert_eq!(xml_tag(&launch, "gamesession"), "1");
    assert!(launch.contains(&format!(":{}", ports.rtsp)));

    // 3. Full RTSP handshake (1 TCP connection per request)
    let r_opt = rtsp_exchange(
        ports.rtsp,
        &format!("OPTIONS rtsp://127.0.0.1:{} RTSP/1.0\r\nCSeq: 1\r\n\r\n", ports.rtsp),
    );
    assert!(r_opt.starts_with("RTSP/1.0 200 OK"));

    let r_desc = rtsp_exchange(
        ports.rtsp,
        &format!("DESCRIBE rtsp://127.0.0.1:{} RTSP/1.0\r\nCSeq: 2\r\n\r\n", ports.rtsp),
    );
    assert!(r_desc.contains("x-ss-general.encryptionSupported:1"));

    let r_setup_a = rtsp_exchange(
        ports.rtsp,
        "SETUP streamid=audio/0/0 RTSP/1.0\r\nCSeq: 3\r\n\r\n",
    );
    assert!(r_setup_a.contains(&format!("server_port={}", ports.audio)));

    let r_setup_v = rtsp_exchange(
        ports.rtsp,
        "SETUP streamid=video/0/0 RTSP/1.0\r\nCSeq: 4\r\n\r\n",
    );
    assert!(r_setup_v.contains(&format!("server_port={}", ports.video)));

    let r_setup_c = rtsp_exchange(
        ports.rtsp,
        "SETUP streamid=control/13/0 RTSP/1.0\r\nCSeq: 5\r\n\r\n",
    );
    assert!(r_setup_c.contains(&format!("server_port={}", ports.control)));

    let sdp = "a=x-nv-video[0].clientViewportWd:1280 \r\n\
               a=x-nv-video[0].clientViewportHt:720 \r\n\
               a=x-nv-video[0].maxFPS:60 \r\n\
               a=x-nv-vqos[0].bitStreamFormat:1 \r\n\
               a=x-nv-video[0].packetSize:1024 \r\n\
               a=x-nv-vqos[0].fec.repairPercent:20 \r\n\
               a=x-nv-general.featureFlags:39 \r\n";
    let r_ann = rtsp_exchange(
        ports.rtsp,
        &format!(
            "ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 6\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        ),
    );
    assert!(r_ann.starts_with("RTSP/1.0 200 OK"));

    let r_play = rtsp_exchange(ports.rtsp, "PLAY / RTSP/1.0\r\nCSeq: 7\r\n\r\n");
    assert!(r_play.starts_with("RTSP/1.0 200 OK"));

    let events = server.poll_events();
    assert!(events.iter().any(|e| matches!(e, MoonlightEvent::LaunchApp { app_id } if app_id == "test-pattern")));
    assert!(events.iter().any(|e| matches!(e, MoonlightEvent::SessionStarted(s) if s.width == 1280 && s.height == 720)));

    // 4. Video RTP + NV_VIDEO_PACKET + RS-FEC roundtrip check
    let vid_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    vid_rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    vid_rx.send_to(b"PING", ("127.0.0.1", ports.video)).unwrap();
    std::thread::sleep(Duration::from_millis(40));

    let fake_hevc = vec![0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0xAA, 0xBB, 0xCC, 0xDD];
    let send_res = server.send_video_frame(&fake_hevc, true, 1_000_000, 800).unwrap();
    assert_eq!(send_res.fec_k, 1);
    assert!(send_res.fec_m >= 1);

    let mut pkt_buf = [0u8; 2048];
    let (n, _) = vid_rx.recv_from(&mut pkt_buf).unwrap();
    assert!(n >= 16 + 16 + 8 + fake_hevc.len());
    assert_eq!(pkt_buf[0], 0x90); // V=2 + Extension
    assert_eq!(pkt_buf[32], 0x01); // 8-byte frame header marker
    assert_eq!(pkt_buf[35], 2); // IDR frame type
    assert_eq!(&pkt_buf[40..40 + fake_hevc.len()], &fake_hevc[..]);

    // 5. Audio RTP + AES-128-CBC roundtrip check
    let aud_rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    aud_rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    aud_rx.send_to(b"PING", ("127.0.0.1", ports.audio)).unwrap();
    std::thread::sleep(Duration::from_millis(40));

    let fake_opus = b"OPUS_FRAME_5MS_TEST_DATA";
    server.send_audio_opus(fake_opus, 240).unwrap();
    let (an, _) = aud_rx.recv_from(&mut pkt_buf).unwrap();
    assert!(an > 12);
    assert_eq!(pkt_buf[0], 0x80);
    assert_eq!(pkt_buf[1], 97);
    let rtp_seq = u16::from_be_bytes([pkt_buf[2], pkt_buf[3]]);
    let mut iv = [0u8; 16];
    iv[0..4].copy_from_slice(&rikeyid.wrapping_add(rtp_seq as u32).to_be_bytes());
    let decrypted = aes_cbc_decrypt(&rikey, &iv, &pkt_buf[12..an]).unwrap();
    assert_eq!(&decrypted, fake_opus);

    server.shutdown();
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn moonlight_hdr_info_payload_layout() {
    use waydeck_compat_moonlight::control::encode_hdr_info_payload;
    use waydeck_proto::HdrMetadata;

    let meta = HdrMetadata::default_bt2020_1000nit();
    let enabled_bytes = encode_hdr_info_payload(true, meta);
    assert_eq!(enabled_bytes.len(), 27);
    assert_eq!(enabled_bytes[0], 1);
    // R primary: (35400, 14600)
    assert_eq!(u16::from_le_bytes([enabled_bytes[1], enabled_bytes[2]]), 35400);
    assert_eq!(u16::from_le_bytes([enabled_bytes[3], enabled_bytes[4]]), 14600);
    // G primary: (8500, 39850)
    assert_eq!(u16::from_le_bytes([enabled_bytes[5], enabled_bytes[6]]), 8500);
    assert_eq!(u16::from_le_bytes([enabled_bytes[7], enabled_bytes[8]]), 39850);
    // B primary: (6550, 2300)
    assert_eq!(u16::from_le_bytes([enabled_bytes[9], enabled_bytes[10]]), 6550);
    assert_eq!(u16::from_le_bytes([enabled_bytes[11], enabled_bytes[12]]), 2300);
    // D65 white point: (15635, 16450)
    assert_eq!(u16::from_le_bytes([enabled_bytes[13], enabled_bytes[14]]), 15635);
    assert_eq!(u16::from_le_bytes([enabled_bytes[15], enabled_bytes[16]]), 16450);
    // Mastering luminance + CLL/FALL
    assert_eq!(u16::from_le_bytes([enabled_bytes[17], enabled_bytes[18]]), 1000);
    assert_eq!(u16::from_le_bytes([enabled_bytes[19], enabled_bytes[20]]), 50);
    assert_eq!(u16::from_le_bytes([enabled_bytes[21], enabled_bytes[22]]), 1000);
    assert_eq!(u16::from_le_bytes([enabled_bytes[23], enabled_bytes[24]]), 400);
    assert_eq!(u16::from_le_bytes([enabled_bytes[25], enabled_bytes[26]]), 400);

    let disabled_bytes = encode_hdr_info_payload(false, meta);
    assert_eq!(disabled_bytes, [0u8; 27]);
}
