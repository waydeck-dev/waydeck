use std::env;
use std::path::PathBuf;
use std::process::Command;

fn compile_shader(src: &str, out_name: &str, defines: &[&str]) {
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR set by cargo"));
    let out_path = out_dir.join(out_name);
    println!("cargo:rerun-if-changed={src}");

    let mut cmd = Command::new("glslc");
    cmd.arg("-O")
        .arg("--target-env=vulkan1.3")
        .arg("-fshader-stage=compute");
    for d in defines {
        cmd.arg(format!("-D{d}"));
    }
    cmd.arg(src).arg("-o").arg(&out_path);

    let status = cmd
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke glslc for {src}: {e}"));
    assert!(
        status.success(),
        "glslc failed compiling {src} -> {}",
        out_path.display()
    );
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_vk_bridge.h");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_vk_bridge.c");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_vaapi_bridge.h");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_vaapi_bridge.c");
    println!("cargo:rerun-if-changed=csrc/pipewire_opus_bridge.h");
    println!("cargo:rerun-if-changed=csrc/pipewire_opus_bridge.c");
    println!("cargo:rerun-if-changed=csrc/pipewire_video_bridge.h");
    println!("cargo:rerun-if-changed=csrc/pipewire_video_bridge.c");

    // 1. Compile GLSL compute shaders to SPIR-V (both NV12 8-bit and P010 10-bit variants).
    compile_shader("shaders/test_pattern_nv12.comp", "test_pattern_nv12.spv", &[]);
    compile_shader(
        "shaders/test_pattern_nv12.comp",
        "test_pattern_p010.spv",
        &["FMT_P010=1"],
    );
    compile_shader("shaders/bgra_to_nv12.comp", "bgra_to_nv12.spv", &[]);
    compile_shader(
        "shaders/bgra_to_nv12.comp",
        "bgra_to_p010.spv",
        &["FMT_P010=1"],
    );
    compile_shader(
        "shaders/bgra_to_nv12.comp",
        "linear_to_nv12.spv",
        &["LINEAR_SRC=1"],
    );
    compile_shader(
        "shaders/bgra_to_nv12.comp",
        "linear_to_p010.spv",
        &["FMT_P010=1", "LINEAR_SRC=1"],
    );

    // 2. Discover native system libraries via pkg-config.
    let libs = [
        "libavcodec",
        "libavutil",
        "libva",
        "libva-drm",
        "libdrm",
        "libpipewire-0.3",
        "opus",
    ];
    let mut include_paths = Vec::new();
    for lib_name in libs {
        let lib = pkg_config::Config::new()
            .probe(lib_name)
            .unwrap_or_else(|e| panic!("required system library `{lib_name}` not found: {e}"));
        include_paths.extend(lib.include_paths);
    }

    // 3. Compile lean C bridges against exact host FFmpeg n9.1, Vulkan 1.4, VAAPI, PipeWire 1.6, Opus 1.6.
    let mut build = cc::Build::new();
    build
        .file("csrc/ffmpeg_vk_bridge.c")
        .file("csrc/ffmpeg_vaapi_bridge.c")
        .file("csrc/pipewire_opus_bridge.c")
        .file("csrc/pipewire_video_bridge.c")
        .include("csrc")
        .flag_if_supported("-std=gnu11")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-deprecated-declarations");
    for inc in include_paths {
        build.include(inc);
    }
    build.compile("waydeck_native_bridges");
}
