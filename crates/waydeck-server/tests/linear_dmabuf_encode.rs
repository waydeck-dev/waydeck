use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use waydeck_proto::{PixelFormat, VideoCodec};
use waydeck_server::compositor::SurfaceColorSpace;
use waydeck_server::encode::{DmabufDescriptor, EncoderBackend, EncoderConfig, VideoEncoder};

const UDMABUF_CREATE: libc::c_ulong = 0x4018_7542;

#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

/// 验证关键回归：XWayland/Wine 在分辨率切换后会提交紧凑行距（1564*4 = 6256 字节，
/// 不满足 RADV 线性图像 64/256 字节对齐要求）的 LINEAR DMA-BUF。必须走存储缓冲路径，
/// 用真实 stride/offset 读取原始像素，否则要么 vkCreateImage 失败，要么画面出现彩色横纹。
#[test]
#[ignore = "requires /dev/udmabuf and a Vulkan Video encoder (AMD RADV)"]
fn encode_linear_udmabuf_1564x720() {
    if !std::path::Path::new("/dev/udmabuf").exists() {
        eprintln!("skip: no /dev/udmabuf");
        return;
    }
    let width = 1564u32;
    let height = 720u32;
    let stride = width * 4;
    let page = 4096u64;
    let size = ((stride * height) as u64).div_ceil(page) * page;

    let name = CString::new("waydeck-linear-test").unwrap();
    let mfd_flags = libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING;
    let memfd = unsafe { libc::syscall(libc::SYS_memfd_create, name.as_ptr(), mfd_flags) } as i32;
    assert!(memfd >= 0, "memfd_create failed: {}", std::io::Error::last_os_error());
    let memfd = unsafe { OwnedFd::from_raw_fd(memfd) };
    assert_eq!(unsafe { libc::ftruncate(memfd.as_raw_fd(), size as i64) }, 0);
    let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    let rc = unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, seals) };
    assert_eq!(rc, 0, "F_ADD_SEALS failed: {}", std::io::Error::last_os_error());

    // 填充已知纯色（内存字节 B=50, G=100, R=200, X=255），用于人工/解码验证无横纹错位。
    unsafe {
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            size as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            memfd.as_raw_fd(),
            0,
        );
        assert_ne!(ptr, libc::MAP_FAILED);
        let bytes = std::slice::from_raw_parts_mut(ptr as *mut u8, size as usize);
        for px in bytes.chunks_exact_mut(4) {
            px.copy_from_slice(&[50, 100, 200, 255]);
        }
        libc::munmap(ptr, size as usize);
    }

    let udmabuf_path = CString::new("/dev/udmabuf").unwrap();
    let udmabuf_fd = unsafe { libc::open(udmabuf_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(udmabuf_fd >= 0, "open /dev/udmabuf failed: {}", std::io::Error::last_os_error());
    let create = UdmabufCreate {
        memfd: memfd.as_raw_fd() as u32,
        flags: 0,
        offset: 0,
        size,
    };
    let dmabuf_fd = unsafe { libc::ioctl(udmabuf_fd, UDMABUF_CREATE as _, &create) };
    if dmabuf_fd < 0 {
        eprintln!("skip: UDMABUF_CREATE failed: {}", std::io::Error::last_os_error());
        unsafe { libc::close(udmabuf_fd) };
        return;
    }
    let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(dmabuf_fd) };

    let drm = waydeck_gpu::default_drm_device();
    let cfg = EncoderConfig {
        backend: EncoderBackend::Vulkan,
        pipeline: waydeck_gpu::resolve_pipeline_pair(&drm, None)
            .expect("single GPU pipeline for selected render node"),
        width,
        height,
        fps_num: 120,
        fps_den: 1,
        bitrate_kbps: 4_000,
        codec: VideoCodec::Hevc,
        pixel_format: PixelFormat::P010Bt2020,
    };
    let mut enc = VideoEncoder::new(cfg).expect("init encoder");
    let desc = DmabufDescriptor {
        width,
        height,
        drm_fourcc: 0x3432_5258, // DRM_FORMAT_XRGB8888
        drm_modifier: 0,
        num_planes: 1,
        fds: [dmabuf_fd.as_raw_fd(), -1, -1, -1],
        offsets: [0; 4],
        strides: [stride, 0, 0, 0],
        sync_fd: None,
        color_space: SurfaceColorSpace::Sdr,
    };
    let packet = enc
        .encode_dmabuf(0, &desc, 1_000_000, true)
        .expect("linear DMA-BUF encode must succeed")
        .expect("keyframe packet");
    eprintln!(
        "linear dmabuf packet: {} bytes key={} encode_us={}",
        packet.data.len(),
        packet.is_keyframe,
        packet.encode_us
    );
    assert!(!packet.data.is_empty());
    unsafe { libc::close(udmabuf_fd) };
}
