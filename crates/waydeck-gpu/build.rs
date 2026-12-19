use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=csrc/vaapi_probe.c");

    // libva is already a hard runtime dependency of waydeck-server (FFmpeg VAAPI bridge).
    // We compile a tiny standalone probe here so device capabilities can be queried without
    // spawning `vainfo` or guessing from PCI IDs.
    let libva = pkg_config::Config::new()
        .probe("libva")
        .expect("required system library `libva` not found");
    let libva_drm = pkg_config::Config::new()
        .probe("libva-drm")
        .expect("required system library `libva-drm` not found");

    let mut build = cc::Build::new();
    build
        .file("csrc/vaapi_probe.c")
        .flag_if_supported("-std=gnu11")
        .flag_if_supported("-Wall")
        .flag_if_supported("-Wextra")
        .flag_if_supported("-Wno-unused-parameter");
    for inc in libva.include_paths.iter().chain(libva_drm.include_paths.iter()) {
        build.include(PathBuf::from(inc));
    }
    build.compile("waydeck_gpu_vaapi_probe");
}
