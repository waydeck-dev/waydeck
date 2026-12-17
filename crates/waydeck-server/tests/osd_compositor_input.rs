//! Compositor-level integration test for the stream OSD pointer routing.
//!
//! Starts an isolated headless Wayland compositor with the OSD enabled, injects Moonlight-style
//! pointer events through the public input channel, and verifies the floating toolbar opens,
//! emits config actions, and collapses when the user clicks elsewhere.

use std::time::{Duration, Instant};

use waydeck_proto::InputEvent;
use waydeck_server::compositor::{CompositorConfig, HeadlessCompositorHandle};
use waydeck_server::osd::{OsdAction, Panel};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 832;

fn absolute(x: f32, y: f32) -> InputEvent {
    let x_norm = ((x / (WIDTH as f32 - 1.0)) * 65535.0).round().clamp(0.0, 65535.0) as u16;
    let y_norm = ((y / (HEIGHT as f32 - 1.0)) * 65535.0).round().clamp(0.0, 65535.0) as u16;
    InputEvent::MouseMoveAbsolute { x_norm, y_norm }
}

fn click(comp: &HeadlessCompositorHandle, x: f32, y: f32) {
    comp.inject_input(absolute(x, y));
    comp.inject_input(InputEvent::MouseButton {
        button_mask: 1,
        changed_button: 0,
        pressed: true,
    });
    comp.inject_input(InputEvent::MouseButton {
        button_mask: 0,
        changed_button: 0,
        pressed: false,
    });
}

fn wait_until(mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn osd_toolbar_opens_acts_and_collapses_via_compositor_input() {
    let drm = "/dev/dri/renderD128";
    if !std::path::Path::new(drm).exists() {
        eprintln!("skip: {drm} not present");
        return;
    }
    let comp = HeadlessCompositorHandle::start(CompositorConfig {
        socket_name: Some(format!("waydeck-osd-test-{}", std::process::id())),
        drm_device: drm.into(),
        vulkan_device_index: None,
        width: WIDTH,
        height: HEIGHT,
        fps_num: 60,
        fps_den: 1,
        enable_xwayland: false,
        enable_osd: true,
    })
    .expect("start isolated compositor");
    let osd = comp.osd().expect("OSD must be enabled by config");

    // 1. Click the visible half of the docked button at the right screen edge.
    click(&comp, WIDTH as f32 - 8.0, HEIGHT as f32 * 0.5);
    assert!(
        wait_until(|| osd.lock().unwrap().panel == Panel::Main),
        "main panel must open after clicking the docked button"
    );

    // 2. Click the "画质优先" strategy chip -> emits a config action for the session loop.
    let chip = {
        let guard = osd.lock().unwrap();
        let layout = guard.layout();
        layout
            .main_panel
            .as_ref()
            .expect("main panel layout")
            .strategy_chips
            .iter()
            .find(|c| c.value == "quality")
            .expect("quality chip")
            .rect
    };
    click(&comp, chip.x + chip.w * 0.5, chip.y + chip.h * 0.5);
    assert!(
        wait_until(|| osd
            .lock()
            .unwrap()
            .take_commands()
            .contains(&OsdAction::SetStrategy("quality"))),
        "clicking a strategy chip must queue SetStrategy"
    );

    // 3. Enable the compact top-center HUD from the toolbar.
    let hud_btn = {
        let guard = osd.lock().unwrap();
        guard.layout().main_panel.as_ref().expect("panel").hud_btn
    };
    click(
        &comp,
        hud_btn.x + hud_btn.w * 0.5,
        hud_btn.y + hud_btn.h * 0.5,
    );
    assert!(
        wait_until(|| osd.lock().unwrap().hud_enabled),
        "clicking the HUD toggle must enable the compact stats overlay"
    );

    // 4. Open the virtual keyboard submenu, then click outside to collapse everything.
    let kb = {
        let guard = osd.lock().unwrap();
        guard.layout().main_panel.as_ref().expect("panel").keyboard_btn
    };
    click(&comp, kb.x + kb.w * 0.5, kb.y + kb.h * 0.5);
    assert!(
        wait_until(|| osd.lock().unwrap().panel == Panel::Keyboard),
        "virtual keyboard submenu must open"
    );
    click(&comp, 60.0, 60.0);
    assert!(
        wait_until(|| osd.lock().unwrap().panel == Panel::Closed),
        "clicking outside must collapse the submenu"
    );
    assert!(
        !osd.lock().unwrap().revealed,
        "docked button must retract after collapsing"
    );
    assert!(
        osd.lock().unwrap().layout().hud.is_some(),
        "enabled HUD must appear once the main drawer is closed"
    );
}
