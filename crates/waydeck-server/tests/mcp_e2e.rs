use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use waydeck_server::apps::{is_executable_available, AppCatalog};
use waydeck_server::mcp::debug_session::DebugEngineConfig;
use waydeck_server::plugins::PluginCatalog;
use waydeck_server::web::{TuningConfig, WebCommand, WebMcpConfig, WebSnapshot, WebUiServer};

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "waydeck-mcp-e2e-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn default_test_snapshot() -> WebSnapshot {
    WebSnapshot {
        hostname: "test-host".into(),
        mode: "compositor".into(),
        transport: "moonlight".into(),
        gpu_name: "Test GPU".into(),
        encoder_name: "hevc_vulkan".into(),
        active_gpu: None,
        wayland_display: Some("wayland-live".into()),
        web_port: 0,
        active_session: None,
        active_app_id: None,
        frames_sent: 0,
        idr_count: 0,
        fps: 0.0,
        compute_us: 0,
        encode_us: 0,
        bitrate_kbps: 80_000,
        fec_m: 1,
        active_fec_pct: 20,
        config: TuningConfig {
            bitrate_kbps: 80_000,
            max_bitrate_kbps: 150_000,
            rate_control_strategy: "balanced".into(),
            resolution_preset: "native".into(),
            pacing_fraction: 0.25,
            max_pacing_us: 2500,
            fec_percentage: 20,
            min_required_fec_packets: 2,
            default_width: 2560,
            default_height: 1664,
            default_fps: 60,
            force_fixed_pacing: false,
            macos_keymap: false,
        },
        history: VecDeque::new(),
    }
}

fn http_request(
    port: u16,
    method: &str,
    path: &str,
    token: Option<&str>,
    session_id: Option<&str>,
    body: Option<&str>,
) -> (u16, Option<String>, String) {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let payload = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(sid) = session_id {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let hdr_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = hdr_text.split("\r\n");
    let status_code: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut out_sid = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("mcp-session-id")
        {
            out_sid = Some(v.trim().to_owned());
        }
    }
    let body_str = String::from_utf8_lossy(&raw[header_end + 4..]).into_owned();
    (status_code, out_sid, body_str)
}

fn mcp_post(
    port: u16,
    token: Option<&str>,
    session_id: Option<&str>,
    payload: &Value,
) -> (u16, Option<String>, Option<Value>) {
    let body_text = payload.to_string();
    let (status, sid, resp_body) =
        http_request(port, "POST", "/mcp", token, session_id, Some(&body_text));
    let parsed = if resp_body.trim().is_empty() {
        None
    } else {
        Some(serde_json::from_str(&resp_body).expect("valid JSON response"))
    };
    (status, sid, parsed)
}

#[test]
fn mcp_http_stream_config_auth_and_app_management_e2e() {
    let work = make_temp_dir("http-crud");
    let apps_path = work.join("apps.toml");
    std::fs::write(
        &apps_path,
        r#"
[[apps]]
id = "shell-demo"
title = "Shell Demo"
category = "Tool"
command = "sh"
args = ["-c", "echo ok"]
"#,
    )
    .unwrap();

    let catalog = AppCatalog::load(Some(&apps_path)).unwrap();
    let plugins = PluginCatalog::load_from_dirs(vec![work.join("plugins")]);
    let server = WebUiServer::start(
        "127.0.0.1:0".parse().unwrap(),
        default_test_snapshot(),
        catalog,
        plugins,
        None,
        WebMcpConfig {
            enabled: true,
            auth_token: Some("test-secret-42".into()),
            debug_cfg: DebugEngineConfig::default(),
            config_path: None,
        },
    )
    .unwrap();
    let port = server.local_addr().port();

    // 1. Auth enforcement & HTTP method semantics
    let (st_unauth, _, _) = mcp_post(
        port,
        None,
        None,
        &json!({"jsonrpc":"2.0","id":1,"method":"ping"}),
    );
    assert_eq!(st_unauth, 401);

    let (st_get, _, _) = http_request(port, "GET", "/mcp", Some("test-secret-42"), None, None);
    assert_eq!(st_get, 405);

    // 2. Initialize & session ID negotiation
    let (st_init, sid, init_body) = mcp_post(
        port,
        Some("test-secret-42"),
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "e2e-agent", "version": "0.1" }
            }
        }),
    );
    assert_eq!(st_init, 200);
    let sid = sid.expect("Mcp-Session-Id header");
    assert_eq!(
        init_body.unwrap()["result"]["serverInfo"]["name"],
        "waydeck-core"
    );

    let (st_notif, _, notif_body) = mcp_post(
        port,
        Some("test-secret-42"),
        Some(&sid),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
    assert_eq!(st_notif, 202);
    assert!(notif_body.is_none());

    // 3. Set streaming parameters via MCP and verify WebCommand::UpdateConfig is dispatched
    let (st_cfg, _, cfg_resp) = mcp_post(
        port,
        Some("test-secret-42"),
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "set_stream_config",
                "arguments": {
                    "bitrate_kbps": 35000,
                    "max_bitrate_kbps": 120000,
                    "rate_control_strategy": "quality",
                    "resolution_preset": "1080p",
                    "pacing_fraction": 0.3,
                    "max_pacing_us": 4000,
                    "fec_percentage": 18,
                    "min_required_fec_packets": 3,
                    "default_width": 1920,
                    "default_height": 1080,
                    "default_fps": 120,
                    "force_fixed_pacing": true
                }
            }
        }),
    );
    assert_eq!(st_cfg, 200);
    let cfg_body = cfg_resp.unwrap();
    assert_eq!(cfg_body["result"]["isError"], false);
    assert_eq!(
        cfg_body["result"]["structuredContent"]["config"]["bitrate_kbps"],
        35000
    );
    assert_eq!(
        cfg_body["result"]["structuredContent"]["config"]["resolution_preset"],
        "1080p"
    );
    assert_eq!(
        cfg_body["result"]["structuredContent"]["config"]["default_fps"],
        120
    );
    let cmds = server.poll_commands();
    assert!(cmds.iter().any(|c| matches!(c, WebCommand::UpdateConfig(_))));

    // 4. Upsert, inspect, launch, stop, and delete app via MCP
    let (_, _, upsert_resp) = mcp_post(
        port,
        Some("test-secret-42"),
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "upsert_app",
                "arguments": {
                    "id": "my-game",
                    "title": "My Game",
                    "category": "Game",
                    "command": "sh",
                    "args": ["-c", "sleep 1"],
                    "env": { "PROTON_LOG": "1" },
                    "working_dir": "/tmp",
                    "description": "Test game entry"
                }
            }
        }),
    );
    assert_eq!(upsert_resp.unwrap()["result"]["isError"], false);

    let (_, _, launch_resp) = mcp_post(
        port,
        Some("test-secret-42"),
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "launch_app",
                "arguments": { "app_id": "my-game" }
            }
        }),
    );
    assert_eq!(launch_resp.unwrap()["result"]["isError"], false);

    let (_, _, stop_resp) = mcp_post(
        port,
        Some("test-secret-42"),
        Some(&sid),
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "stop_app", "arguments": {} }
        }),
    );
    assert_eq!(stop_resp.unwrap()["result"]["isError"], false);

    let cmds = server.poll_commands();
    assert!(cmds.iter().any(|c| matches!(c, WebCommand::SyncApps(_))));
    assert!(cmds
        .iter()
        .any(|c| matches!(c, WebCommand::LaunchApp { app_id } if app_id == "my-game")));
    assert!(cmds.iter().any(|c| matches!(c, WebCommand::StopApp)));

    // Verify persisted apps.toml on disk contains our app + env
    let saved_toml = std::fs::read_to_string(&apps_path).unwrap();
    assert!(saved_toml.contains("id = \"my-game\""));
    assert!(saved_toml.contains("PROTON_LOG = \"1\""));

    // 5. Delete MCP session
    let (st_del, _, _) = http_request(
        port,
        "DELETE",
        "/mcp",
        Some("test-secret-42"),
        Some(&sid),
        None,
    );
    assert_eq!(st_del, 200);

    server.shutdown();
    let _ = std::fs::remove_dir_all(work);
}


#[test]
fn mcp_isolated_wayland_test_app_launch_real_gui_and_failure_diagnosis() {
    let work = make_temp_dir("wayland-debug");
    let apps_path = work.join("apps.toml");
    std::fs::write(
        &apps_path,
        r#"
[[apps]]
id = "placeholder"
title = "Placeholder"
command = "sh"
"#,
    )
    .unwrap();

    let catalog = AppCatalog::load(Some(&apps_path)).unwrap();
    let plugins = PluginCatalog::load_from_dirs(vec![work.join("plugins")]);
    let server = WebUiServer::start(
        "127.0.0.1:0".parse().unwrap(),
        default_test_snapshot(),
        catalog,
        plugins,
        None,
        WebMcpConfig::default(),
    )
    .unwrap();
    let port = server.local_addr().port();

    // 1. Test crashing app diagnosis
    let (_, _, crash_resp) = mcp_post(
        port,
        None,
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "test_app_launch",
                "arguments": {
                    "command": "sh",
                    "args": ["-c", "echo 'fatal shader init error' >&2; exit 42"],
                    "isolated_dbus": false,
                    "enable_xwayland": false,
                    "timeout_secs": 5,
                    "capture_screenshot": false
                }
            }
        }),
    );
    let crash_sc = &crash_resp.unwrap()["result"]["structuredContent"];
    assert_eq!(crash_sc["verdict"], "crashed");
    assert_eq!(crash_sc["passed"], false);
    assert_eq!(crash_sc["process"]["exit_code"], 42);
    assert!(
        crash_sc["log_tail"]
            .as_str()
            .unwrap()
            .contains("fatal shader init error"),
        "expected stderr captured in log_tail: {crash_sc}"
    );

    // 2. Test missing binary diagnosis
    let (_, _, missing_resp) = mcp_post(
        port,
        None,
        None,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "test_app_launch",
                "arguments": {
                    "command": "definitely_nonexistent_waydeck_binary_xyz_999"
                }
            }
        }),
    );
    let missing_sc = &missing_resp.unwrap()["result"]["structuredContent"];
    assert_eq!(missing_sc["verdict"], "spawn_failed");
    assert_eq!(missing_sc["passed"], false);

    let has_render_node = waydeck_gpu::discover_devices()
        .iter()
        .any(|d| d.drm_node.is_some());

    // 3. Configure real Wayland GPU app (`vkcube --wsi wayland`) via MCP `upsert_app`,
    //    then test it in a completely isolated Wayland session with screenshot capture!
    if is_executable_available("vkcube") && has_render_node {
        let (_, _, up_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "upsert_app",
                    "arguments": {
                        "id": "vkcube-wayland",
                        "title": "Vulkan Cube (Wayland)",
                        "category": "Diagnostic",
                        "command": "vkcube",
                        "args": ["--wsi", "wayland"],
                        "isolated_dbus": false
                    }
                }
            }),
        );
        assert_eq!(up_resp.unwrap()["result"]["isError"], false);

        let (_, _, test_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "test_app_launch",
                    "arguments": {
                        "app_id": "vkcube-wayland",
                        "width": 640,
                        "height": 480,
                        "enable_xwayland": false,
                        "timeout_secs": 10,
                        "settle_ms": 500,
                        "capture_screenshot": true,
                        "include_screenshot_image": true
                    }
                }
            }),
        );
        let test_body = test_resp.unwrap();
        let sc = &test_body["result"]["structuredContent"];
        assert_eq!(sc["verdict"], "passed", "vkcube test report: {sc}");
        assert_eq!(sc["passed"], true);
        assert!(sc["compositor"]["total_commits"].as_u64().unwrap() >= 1);
        assert!(!sc["compositor"]["windows"].as_array().unwrap().is_empty());
        assert_eq!(sc["compositor"]["windows"][0]["protocol"], "wayland");
        assert!(sc["timings"]["time_to_first_window_ms"].is_u64());
        assert!(sc["timings"]["time_to_first_frame_ms"].is_u64());

        // Verify real PNG screenshot was captured and attached as MCP image content!
        if let Some(shot_path) = sc["screenshot_path"].as_str() {
            let png_bytes = std::fs::read(shot_path).expect("screenshot file should exist");
            assert!(png_bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]));
            let content = test_body["result"]["content"].as_array().unwrap();
            assert!(
                content.iter().any(|c| c["type"] == "image" && c["mimeType"] == "image/png"),
                "expected inline MCP image block"
            );
            let _ = std::fs::remove_file(shot_path);
        }

        // Verify isolated Wayland socket was cleaned up after teardown!
        let dbg_sock = sc["isolation"]["wayland_display"].as_str().unwrap();
        let dbg_rt = sc["isolation"]["xdg_runtime_dir"].as_str().unwrap();
        assert!(
            !Path::new(dbg_rt).join(dbg_sock).exists(),
            "isolated Wayland socket should be cleaned up on teardown"
        );
    }

    // 4. Test interactive debug session + real Wayland keyboard input (`Escape` exits vkcube!)
    if is_executable_available("vkcube") && has_render_node {
        let (_, _, start_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "start_debug_session",
                    "arguments": {
                        "app_id": "vkcube-wayland",
                        "width": 640,
                        "height": 480,
                        "enable_xwayland": false,
                        "ttl_secs": 30,
                        "initial_wait_ms": 2000,
                        "capture_screenshot": false
                    }
                }
            }),
        );
        let start_sc = &start_resp.unwrap()["result"]["structuredContent"];
        let dbg_sid = start_sc["session_id"].as_str().unwrap().to_owned();
        assert_eq!(start_sc["process"]["alive"], true, "start_sc={start_sc}");
        assert!(start_sc["compositor"]["total_commits"].as_u64().unwrap() >= 1);

        // Send Escape key into the isolated Wayland seat -> vkcube exits cleanly!
        let (_, _, input_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "send_debug_input",
                    "arguments": {
                        "session_id": dbg_sid,
                        "actions": [
                            { "type": "mouse_move", "x": 320, "y": 240 },
                            { "type": "key_press", "key": "escape", "hold_ms": 40 }
                        ]
                    }
                }
            }),
        );
        assert_eq!(input_resp.unwrap()["result"]["isError"], false);

        std::thread::sleep(Duration::from_millis(350));

        let (_, _, inspect_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "inspect_debug_session",
                    "arguments": {
                        "session_id": dbg_sid,
                        "capture_screenshot": false
                    }
                }
            }),
        );
        let insp_sc = &inspect_resp.unwrap()["result"]["structuredContent"];
        assert_eq!(
            insp_sc["process"]["exited"], true,
            "vkcube should exit cleanly upon Escape key injection: {insp_sc}"
        );

        let (_, _, stop_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {
                    "name": "stop_debug_session",
                    "arguments": { "session_id": dbg_sid }
                }
            }),
        );
        assert_eq!(stop_resp.unwrap()["result"]["structuredContent"]["ok"], true);
    }

    // 5. Test real XWayland app (`glxgears`) inside isolated Wayland + XWayland session
    //    when host `/tmp/.X11-unix` is root-owned (mode 1777) so Xwayland can bind sockets.
    let x11_unix_ready = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/tmp/.X11-unix")
            .map(|m| m.uid() == 0 && (m.mode() & 0o1777) == 0o1777)
            .unwrap_or(false)
    };
    if is_executable_available("glxgears")
        && Path::new("/usr/bin/Xwayland").exists()
        && has_render_node
        && x11_unix_ready
    {
        let (_, _, x11_resp) = mcp_post(
            port,
            None,
            None,
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "test_app_launch",
                    "arguments": {
                        "command": "glxgears",
                        "width": 640,
                        "height": 480,
                        "enable_xwayland": true,
                        "isolated_dbus": false,
                        "timeout_secs": 10,
                        "settle_ms": 400,
                        "capture_screenshot": true
                    }
                }
            }),
        );
        let x11_body = x11_resp.unwrap();
        let sc = &x11_body["result"]["structuredContent"];
        assert_eq!(sc["verdict"], "passed", "glxgears XWayland report: {sc}");
        assert_eq!(sc["passed"], true);
        assert!(sc["isolation"]["x11_display"].is_string());
        assert!(sc["compositor"]["total_commits"].as_u64().unwrap() >= 1);
        assert!(
            sc["compositor"]["windows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["protocol"] == "x11"),
            "expected mapped x11 window: {sc}"
        );
        if let Some(shot_path) = sc["screenshot_path"].as_str() {
            let _ = std::fs::remove_file(shot_path);
        }
    }

    server.shutdown();
    let _ = std::fs::remove_dir_all(work);
}


#[test]
fn mcp_plugin_crud_and_launch_test_via_stdio_standalone() {
    let bin = env!("CARGO_BIN_EXE_waydeck-core");
    let work = make_temp_dir("plugin-mcp");
    let apps_path = work.join("apps.toml");
    std::fs::write(&apps_path, "apps = []\n").unwrap();

    let mut child = Command::new(bin)
        .args([
            "mcp",
            "--standalone",
            "--apps-config",
            apps_path.to_str().unwrap(),
        ])
        .env("XDG_DATA_HOME", work.join("data"))
        .env("XDG_STATE_HOME", work.join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut send_and_recv = |req: Value| -> Value {
            writeln!(stdin, "{req}").unwrap();
            stdin.flush().unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str(&line).expect("valid JSON-RPC response")
        };

        // 1. Create a local user plugin via MCP `create_plugin`
        let create = send_and_recv(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "create_plugin",
                "arguments": {
                    "id": "demo-plugin",
                    "name": "Demo Plugin",
                    "kind": "tool",
                    "category": "Tool",
                    "entrypoint": "start.sh",
                    "entrypoint_script": "#!/bin/sh\necho plugin-started >&2\nexit 7\n",
                    "requires": ["sh"],
                    "isolated_dbus": false
                }
            }
        }));
        assert_eq!(create["result"]["isError"], false, "create={create}");
        assert_eq!(create["result"]["structuredContent"]["available"], true);

        // 2. Configure the plugin via MCP `configure_plugin`
        let cfg = send_and_recv(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "configure_plugin",
                "arguments": {
                    "id": "demo-plugin",
                    "name": "Demo Plugin v2",
                    "version": "0.2.0",
                    "env": { "PLUGIN_MODE": "debug" },
                    "entrypoint_script": "#!/bin/sh\necho \"mode=$PLUGIN_MODE\" >&2\nexit 9\n"
                }
            }
        }));
        assert_eq!(cfg["result"]["isError"], false, "cfg={cfg}");
        assert_eq!(cfg["result"]["structuredContent"]["version"], "0.2.0");

        // 3. Test launching the plugin in an isolated Wayland session via `test_app_launch`
        let test_res = send_and_recv(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "test_app_launch",
                "arguments": {
                    "app_id": "demo-plugin",
                    "enable_xwayland": false,
                    "timeout_secs": 5,
                    "capture_screenshot": false
                }
            }
        }));
        let sc = &test_res["result"]["structuredContent"];
        assert_eq!(sc["target"]["source"], "plugin", "test_res={test_res}");
        assert_eq!(sc["process"]["exit_code"], 9);
        assert!(sc["log_tail"].as_str().unwrap().contains("mode=debug"));

        // 4. Uninstall plugin via MCP `uninstall_plugin`
        let uninst = send_and_recv(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "uninstall_plugin",
                "arguments": { "id": "demo-plugin" }
            }
        }));
        assert_eq!(uninst["result"]["isError"], false, "uninst={uninst}");
    }

    assert!(child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(work);
}


#[test]
fn mcp_stdio_subcommand_proxies_to_live_http_and_standalone_fallback() {
    let bin = env!("CARGO_BIN_EXE_waydeck-core");
    let work = make_temp_dir("stdio");
    let apps_path = work.join("apps.toml");
    std::fs::write(
        &apps_path,
        r#"
[[apps]]
id = "stdio-app"
title = "Stdio App"
command = "sh"
"#,
    )
    .unwrap();

    // 1. Live proxy mode against WebUiServer
    let catalog = AppCatalog::load(Some(&apps_path)).unwrap();
    let plugins = PluginCatalog::load_from_dirs(vec![work.join("plugins")]);
    let server = WebUiServer::start(
        "127.0.0.1:0".parse().unwrap(),
        default_test_snapshot(),
        catalog,
        plugins,
        None,
        WebMcpConfig::default(),
    )
    .unwrap();
    let port = server.local_addr().port();

    let mut child = Command::new(bin)
        .args([
            "mcp",
            "--server-url",
            &format!("http://127.0.0.1:{port}"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);

        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name":"stdio-test","version":"1"} }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let init: Value = serde_json::from_str(&line).expect("pure JSON-RPC on stdout");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "waydeck-core");

        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "set_stream_config",
                    "arguments": { "bitrate_kbps": 22000, "resolution_preset": "720p" }
                }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(&line).expect("pure JSON-RPC response");
        assert_eq!(resp["id"], 2);
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(resp["result"]["structuredContent"]["live_daemon"], true);
        assert_eq!(
            resp["result"]["structuredContent"]["config"]["bitrate_kbps"],
            22000
        );
    }
    let status = child.wait().unwrap();
    assert!(status.success());

    let cmds = server.poll_commands();
    assert!(cmds.iter().any(|c| matches!(c, WebCommand::UpdateConfig(_))));
    server.shutdown();

    // 2. Standalone stdio mode (no daemon running)
    let mut standalone = Command::new(bin)
        .args([
            "mcp",
            "--standalone",
            "--apps-config",
            apps_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = standalone.stdin.take().unwrap();
        let stdout = standalone.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": { "name": "list_apps", "arguments": {} }
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(&line).expect("pure JSON-RPC in standalone mode");
        assert_eq!(resp["id"], 10);
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(
            resp["result"]["structuredContent"]["apps"][0]["id"],
            "stdio-app"
        );
    }
    assert!(standalone.wait().unwrap().success());

    let _ = std::fs::remove_dir_all(work);
}

#[test]
fn mcp_web_api_config_persistence_and_self_test() {
    let work = make_temp_dir("web-api");
    let apps_path = work.join("apps.toml");
    std::fs::write(&apps_path, "").unwrap();
    let mcp_cfg_path = work.join("mcp.toml");
    let catalog = AppCatalog::load(Some(&apps_path)).unwrap();
    let plugins = PluginCatalog::load_from_dirs(vec![work.join("plugins")]);

    let server = WebUiServer::start(
        "127.0.0.1:0".parse().unwrap(),
        default_test_snapshot(),
        catalog,
        plugins,
        None,
        WebMcpConfig {
            enabled: true,
            auth_token: None,
            debug_cfg: DebugEngineConfig::default(),
            config_path: Some(mcp_cfg_path.clone()),
        },
    )
    .unwrap();
    let port = server.local_addr().port();

    // GET /api/mcp
    let (st, _, body) = http_request(port, "GET", "/api/mcp", None, None, None);
    assert_eq!(st, 200);
    let info: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(info["enabled"], true);
    assert_eq!(info["auth_enabled"], false);
    assert!(info["tool_count"].as_u64().unwrap() >= 20);

    // POST /api/mcp/test
    let (st, _, body) = http_request(port, "POST", "/api/mcp/test", None, None, Some("{}"));
    assert_eq!(st, 200);
    let test_res: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(test_res["ok"], true);
    assert!(test_res["tool_count"].as_u64().unwrap() >= 20);

    // POST /api/mcp/config: set token + disable xwayland + verify persistence
    let cfg_body = json!({
        "enabled": true,
        "auth_token": "live-token-999",
        "default_enable_xwayland": false
    })
    .to_string();
    let (st, _, body) = http_request(port, "POST", "/api/mcp/config", None, None, Some(&cfg_body));
    assert_eq!(st, 200);
    let updated: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(updated["auth_enabled"], true);
    assert_eq!(updated["auth_token"], "live-token-999");
    assert_eq!(updated["debug_engine"]["default_enable_xwayland"], false);
    assert!(mcp_cfg_path.exists());

    // Live auth check on /mcp immediately enforces the new token
    let (st_unauth, _, _) = mcp_post(
        port,
        None,
        None,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    );
    assert_eq!(st_unauth, 401);

    let (st_auth, _, _) = mcp_post(
        port,
        Some("live-token-999"),
        None,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    assert_eq!(st_auth, 200);

    // Disable MCP endpoint live
    let dis_body = json!({ "enabled": false }).to_string();
    let (st, _, _) = http_request(port, "POST", "/api/mcp/config", None, None, Some(&dis_body));
    assert_eq!(st, 200);
    let (st_dis, _, _) = mcp_post(
        port,
        Some("live-token-999"),
        None,
        &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
    );
    assert_eq!(st_dis, 404);

    server.shutdown();
    let _ = std::fs::remove_dir_all(work);
}
