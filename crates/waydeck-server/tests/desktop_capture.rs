//! Manual end-to-end smoke test for the desktop capture pipeline.
//!
//! Requires a live graphical session with xdg-desktop-portal ScreenCast and a previously
//! granted restore token in `WAYDECK_DESKTOP_TEST_CONFIG` (default `/tmp/waydeck-desktop-test`,
//! e.g. created by running `waydeck-desktop --config-dir /tmp/waydeck-desktop-test` once).
//! Run with:
//!   WAYDECK_DESKTOP_TEST_CONFIG=/tmp/waydeck-desktop-test \
//!     cargo test -p waydeck-server --test desktop_capture -- --ignored --nocapture

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use waydeck_proto::{PixelFormat, VideoCodec};
use waydeck_server::capture::{DesktopCaptureConfig, DesktopCaptureHandle};
use waydeck_server::compositor::CapturedFrame;
use waydeck_server::encode::{EncoderBackend, EncoderConfig, VideoEncoder};

#[test]
#[ignore = "requires a live Wayland session + xdg-desktop-portal ScreenCast grant"]
fn desktop_capture_acquires_and_encodes_a_frame() {
    let config_dir = std::env::var("WAYDECK_DESKTOP_TEST_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp/waydeck-desktop-test"));
    let pipeline = waydeck_gpu::resolve_gpu(
        &waydeck_gpu::discover_devices(),
        &waydeck_gpu::GpuConfig::default(),
    )
    .expect("resolve GPU pipeline")
    .pipeline_gpu()
    .expect("single GPU pipeline");
    let handle = Arc::new(DesktopCaptureHandle::new(DesktopCaptureConfig {
        config_dir: config_dir.clone(),
        pipeline: pipeline.clone(),
    }));
    handle.spawn_start();

    let deadline = Instant::now() + Duration::from_secs(15);
    while !handle.is_active() {
        if let Some(err) = handle.last_error() {
            panic!("desktop capture failed to start: {err}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for portal capture to become active"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let mut enc = VideoEncoder::new(EncoderConfig {
        backend: EncoderBackend::Vulkan,
        pipeline,
        width: 1280,
        height: 720,
        fps_num: 60,
        fps_den: 1,
        bitrate_kbps: 20_000,
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::Nv12LimitedBt709,
    })
    .expect("create Vulkan encoder");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frame = None;
    while Instant::now() < deadline {
        match handle.tick_and_capture().expect("tick_and_capture") {
            Some(f) => {
                frame = Some(f);
                break;
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
    let captured = frame.expect("no desktop frame captured within 10s");
    println!(
        "captured frame: color_space={:?} committed_us={}",
        captured.color_space(),
        captured.committed_us()
    );

    let dump_ppm = |width: u32, height: u32, stride: u32, bytes: &[u8]| {
        let mut out = format!("P6\n{width} {height}\n255\n").into_bytes();
        for y in 0..height as usize {
            for x in 0..width as usize {
                let off = y * stride as usize + x * 4;
                if off + 2 < bytes.len() {
                    // DRM_FORMAT_XRGB8888 is B,G,R,X in memory.
                    out.push(bytes[off + 2]);
                    out.push(bytes[off + 1]);
                    out.push(bytes[off]);
                }
            }
        }
        if let Ok(path) = std::env::var("WAYDECK_DESKTOP_TEST_DUMP_PPM") {
            std::fs::write(&path, out).expect("write PPM dump");
            println!("wrote frame dump to {path}");
        }
    };

    let encoded = match &captured {
        CapturedFrame::Dmabuf {
            width,
            height,
            drm_fourcc,
            drm_modifier,
            fds,
            offsets,
            strides,
            ..
        } => {
            println!(
                "dmabuf frame: {width}x{height} fourcc=0x{drm_fourcc:08x} modifier=0x{drm_modifier:x}"
            );
            if std::env::var_os("WAYDECK_DESKTOP_TEST_DUMP_PPM").is_some() {
                use std::os::fd::AsRawFd;
                let len = strides[0] as usize * *height as usize + offsets[0] as usize;
                let ptr = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        fds[0].as_raw_fd(),
                        0,
                    )
                };
                if ptr != libc::MAP_FAILED {
                    let bytes =
                        unsafe { std::slice::from_raw_parts(ptr as *const u8, len) }.to_vec();
                    unsafe { libc::munmap(ptr, len) };
                    let off = offsets[0] as usize;
                    dump_ppm(*width, *height, strides[0], &bytes[off..]);
                } else {
                    println!("mmap of dmabuf failed; skipping PPM dump");
                }
            }
            let desc = captured.as_dmabuf_descriptor().expect("dmabuf descriptor");
            let res = enc
                .encode_dmabuf(0, &desc, captured.committed_us(), true)
                .expect("encode dmabuf");
            handle.release_frame();
            res
        }
        CapturedFrame::Shm {
            pixels,
            width,
            height,
            stride,
            drm_fourcc,
            ..
        } => {
            println!(
                "shm frame: {width}x{height} stride={stride} fourcc=0x{drm_fourcc:08x} bytes={}",
                pixels.len()
            );
            dump_ppm(*width, *height, *stride, pixels);
            let res = enc
                .encode_shm(
                    0,
                    pixels,
                    *width,
                    *height,
                    *stride,
                    *drm_fourcc,
                    captured.committed_us(),
                    true,
                )
                .expect("encode shm");
            handle.release_frame();
            res
        }
    };
    let encoded = encoded.expect("encoder returned no packet");
    println!(
        "encoded frame: {} bytes keyframe={}",
        encoded.data.len(),
        encoded.is_keyframe
    );
    assert!(encoded.data.len() > 64, "encoded frame suspiciously small");
    assert!(
        encoded.data.starts_with(&[0, 0, 0, 1]) || encoded.data.starts_with(&[0, 0, 1]),
        "encoded frame missing Annex-B start code"
    );
    if let Ok(path) = std::env::var("WAYDECK_DESKTOP_TEST_DUMP_HEVC") {
        std::fs::write(&path, &encoded.data).expect("write HEVC dump");
        println!("wrote encoded bitstream to {path}");
    }

    handle.shutdown();
}
