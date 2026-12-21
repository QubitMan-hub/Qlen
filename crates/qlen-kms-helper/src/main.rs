//! `qlen-kms-helper` — isolated minimal Linux DRM/KMS DMA-BUF capture helper.
//!
//! Security boundary: `qlen-daemon` and the UI shell run completely unprivileged.
//! Only this tiny helper binary may hold `CAP_SYS_ADMIN` (optional, opt-in via
//! `sudo setcap cap_sys_admin+ep qlen-kms-helper`) to export direct DRM/KMS scanout
//! framebuffers (`drmModeGetFB2` + `drmPrimeHandleToFD`) as zero-copy DMA-BUF file
//! descriptors over Unix `SCM_RIGHTS` when PipeWire ScreenCast is unavailable.

use std::process::ExitCode;

use serde::Serialize;

#[derive(Debug, Serialize)]
struct KmsConnector {
    card: String,
    connector: String,
    status: String,
}

#[derive(Debug, Serialize)]
struct KmsProbeReport {
    os: &'static str,
    supported: bool,
    has_cap_sys_admin: bool,
    connectors: Vec<KmsConnector>,
    note: String,
}

#[derive(Debug, Serialize)]
pub struct KmsExportedFrameMeta {
    pub card: String,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub stride: u32,
    pub offset: u32,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--probe") | Some("probe") | None => {
            let report = probe_kms();
            match serde_json::to_string_pretty(&report) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("qlen-kms-helper: serialization error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("--capture-once") => {
            let card = find_flag_value(&args, "--card").unwrap_or("/dev/dri/card0");
            run_capture_once(card)
        }
        Some("--export-socket") => {
            let Some(sock_path) = args.get(1) else {
                eprintln!("qlen-kms-helper: --export-socket requires <unix_socket_path>");
                return ExitCode::from(2);
            };
            let card = find_flag_value(&args, "--card").unwrap_or("/dev/dri/card0");
            run_export_over_socket(card, sock_path)
        }
        Some("--version") | Some("-V") => {
            println!("qlen-kms-helper {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") => {
            println!(
                "qlen-kms-helper {}\n\nUsage:\n  qlen-kms-helper --probe                              Probe DRM/KMS connectors and CAP_SYS_ADMIN status\n  qlen-kms-helper --capture-once [--card /dev/dri/card0] Export one active scanout DMA-BUF and print metadata\n  qlen-kms-helper --export-socket <path> [--card ...]  Send active scanout DMA-BUF fd + JSON metadata via SCM_RIGHTS\n  qlen-kms-helper --version                            Print version",
                env!("CARGO_PKG_VERSION")
            );
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("qlen-kms-helper: unknown argument '{other}' (try --probe)");
            ExitCode::from(2)
        }
    }
}

fn find_flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|idx| args.get(idx + 1))
        .map(String::as_str)
}

fn run_capture_once(card: &str) -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        match linux_drm::export_active_scanout_dmabuf(card) {
            Ok((meta, _fd)) => match serde_json::to_string_pretty(&meta) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("qlen-kms-helper: JSON error: {err}");
                    ExitCode::FAILURE
                }
            },
            Err(err) => {
                eprintln!("qlen-kms-helper: {err}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = card;
        eprintln!("qlen-kms-helper: DRM/KMS DMA-BUF export is Linux-only");
        ExitCode::FAILURE
    }
}

fn run_export_over_socket(card: &str, sock_path: &str) -> ExitCode {
    #[cfg(target_os = "linux")]
    {
        match linux_drm::export_active_scanout_dmabuf(card)
            .and_then(|(meta, fd)| linux_drm::send_dmabuf_over_unix_socket(sock_path, &meta, &fd))
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("qlen-kms-helper: {err}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (card, sock_path);
        eprintln!("qlen-kms-helper: DRM/KMS SCM_RIGHTS export is Linux-only");
        ExitCode::FAILURE
    }
}

fn probe_kms() -> KmsProbeReport {
    #[cfg(target_os = "linux")]
    {
        let has_cap = linux_has_cap_sys_admin();
        let connectors = linux_list_connectors();
        let note = if has_cap {
            "CAP_SYS_ADMIN present; direct DRM/KMS DMA-BUF scanout export available".to_string()
        } else {
            "Unprivileged mode; grant optional `sudo setcap cap_sys_admin+ep qlen-kms-helper` for direct KMS fallback outside PipeWire".to_string()
        };
        KmsProbeReport {
            os: std::env::consts::OS,
            supported: true,
            has_cap_sys_admin: has_cap,
            connectors,
            note,
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        KmsProbeReport {
            os: std::env::consts::OS,
            supported: false,
            has_cap_sys_admin: false,
            connectors: Vec::new(),
            note: "DRM/KMS helper is Linux-only; Windows uses WGC and macOS uses ScreenCaptureKit"
                .to_string(),
        }
    }
}

/// Computes standard Linux `_IOWR(type, nr, size)` ioctl request number.
#[cfg(any(target_os = "linux", test))]
const fn linux_iowr(ty: u32, nr: u32, size: usize) -> u32 {
    (3u32 << 30) | (((size as u32) & 0x3FFF) << 16) | ((ty & 0xFF) << 8) | (nr & 0xFF)
}

#[cfg(target_os = "linux")]
mod linux_drm {
    use std::fs::OpenOptions;
    use std::mem::size_of;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::ptr;

    use super::{linux_iowr, KmsExportedFrameMeta};

    const DRM_IOCTL_BASE: u32 = b'd' as u32;
    const DRM_CLOEXEC: u32 = libc::O_CLOEXEC as u32;
    const DRM_RDWR: u32 = libc::O_RDWR as u32;
    const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeCardRes {
        fb_id_ptr: u64,
        crtc_id_ptr: u64,
        connector_id_ptr: u64,
        encoder_id_ptr: u64,
        count_fbs: u32,
        count_crtcs: u32,
        count_connectors: u32,
        count_encoders: u32,
        min_width: u32,
        max_width: u32,
        min_height: u32,
        max_height: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeModeInfo {
        clock: u32,
        hdisplay: u16,
        hsync_start: u16,
        hsync_end: u16,
        htotal: u16,
        hskew: u16,
        vdisplay: u16,
        vsync_start: u16,
        vsync_end: u16,
        vtotal: u16,
        vscan: u16,
        vrefresh: u32,
        flags: u32,
        ty: u32,
        name: [u8; 32],
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeCrtc {
        set_connectors_ptr: u64,
        count_connectors: u32,
        crtc_id: u32,
        fb_id: u32,
        x: u32,
        y: u32,
        gamma_size: u32,
        mode_valid: u32,
        mode: DrmModeModeInfo,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeFbCmd2 {
        fb_id: u32,
        width: u32,
        height: u32,
        pixel_format: u32,
        flags: u32,
        handles: [u32; 4],
        pitches: [u32; 4],
        offsets: [u32; 4],
        modifier: [u64; 4],
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmModeFbCmd {
        fb_id: u32,
        width: u32,
        height: u32,
        pitch: u32,
        bpp: u32,
        depth: u32,
        handle: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct DrmPrimeHandle {
        handle: u32,
        flags: u32,
        fd: i32,
    }

    const DRM_IOCTL_MODE_GETRESOURCES: libc::Ioctl =
        linux_iowr(DRM_IOCTL_BASE, 0xA0, size_of::<DrmModeCardRes>()) as libc::Ioctl;
    const DRM_IOCTL_MODE_GETCRTC: libc::Ioctl =
        linux_iowr(DRM_IOCTL_BASE, 0xA1, size_of::<DrmModeCrtc>()) as libc::Ioctl;
    const DRM_IOCTL_MODE_GETFB: libc::Ioctl =
        linux_iowr(DRM_IOCTL_BASE, 0xAD, size_of::<DrmModeFbCmd>()) as libc::Ioctl;
    const DRM_IOCTL_MODE_GETFB2: libc::Ioctl =
        linux_iowr(DRM_IOCTL_BASE, 0xCE, size_of::<DrmModeFbCmd2>()) as libc::Ioctl;
    const DRM_IOCTL_PRIME_HANDLE_TO_FD: libc::Ioctl =
        linux_iowr(DRM_IOCTL_BASE, 0x2D, size_of::<DrmPrimeHandle>()) as libc::Ioctl;

    /// Exports the active DRM/KMS scanout framebuffer on `card_path` (e.g. `/dev/dri/card0`)
    /// as a real zero-copy DMA-BUF file descriptor via `drmModeGetFB2` + `drmPrimeHandleToFD`.
    pub fn export_active_scanout_dmabuf(
        card_path: &str,
    ) -> Result<(KmsExportedFrameMeta, OwnedFd), String> {
        let card = OpenOptions::new()
            .read(true)
            .write(true)
            .open(card_path)
            .map_err(|e| format!("failed to open {card_path}: {e}"))?;
        let drm_fd = card.as_raw_fd();

        // 1. Query card resources to get active CRTC list
        let mut res = DrmModeCardRes::default();
        if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } != 0 {
            return Err(format!(
                "DRM_IOCTL_MODE_GETRESOURCES failed on {card_path}: {}",
                std::io::Error::last_os_error()
            ));
        }
        if res.count_crtcs == 0 {
            return Err(format!("no DRM CRTCs found on {card_path}"));
        }

        let mut crtc_ids = vec![0u32; res.count_crtcs as usize];
        let mut fb_ids = vec![0u32; res.count_fbs.max(1) as usize];
        let mut conn_ids = vec![0u32; res.count_connectors.max(1) as usize];
        let mut enc_ids = vec![0u32; res.count_encoders.max(1) as usize];
        res.crtc_id_ptr = crtc_ids.as_mut_ptr() as u64;
        res.fb_id_ptr = fb_ids.as_mut_ptr() as u64;
        res.connector_id_ptr = conn_ids.as_mut_ptr() as u64;
        res.encoder_id_ptr = enc_ids.as_mut_ptr() as u64;

        if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETRESOURCES, &mut res) } != 0 {
            return Err(format!(
                "DRM_IOCTL_MODE_GETRESOURCES(populate) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        // 2. Find the first active CRTC with a non-zero framebuffer ID
        let mut active_crtc: Option<(u32, u32)> = None;
        for &cid in &crtc_ids {
            let mut crtc = DrmModeCrtc {
                crtc_id: cid,
                ..Default::default()
            };
            if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETCRTC, &mut crtc) } == 0
                && crtc.fb_id != 0
                && crtc.mode_valid != 0
            {
                active_crtc = Some((cid, crtc.fb_id));
                break;
            }
        }
        let (crtc_id, fb_id) = active_crtc
            .ok_or_else(|| format!("no active scanout CRTC framebuffer found on {card_path}"))?;

        // 3. Query framebuffer metadata via DRM_IOCTL_MODE_GETFB2 (falls back to GETFB on older kernels)
        let mut fb2 = DrmModeFbCmd2 {
            fb_id,
            ..Default::default()
        };
        let (handle, width, height, fourcc, modifier, stride, offset) =
            if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETFB2, &mut fb2) } == 0
                && fb2.handles[0] != 0
            {
                (
                    fb2.handles[0],
                    fb2.width,
                    fb2.height,
                    fb2.pixel_format,
                    fb2.modifier[0],
                    fb2.pitches[0],
                    fb2.offsets[0],
                )
            } else {
                let mut fb1 = DrmModeFbCmd {
                    fb_id,
                    ..Default::default()
                };
                if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_MODE_GETFB, &mut fb1) } != 0
                    || fb1.handle == 0
                {
                    return Err(
                        "DRM_IOCTL_MODE_GETFB2/GETFB returned handle 0 (CAP_SYS_ADMIN required)"
                            .into(),
                    );
                }
                (
                    fb1.handle,
                    fb1.width,
                    fb1.height,
                    DRM_FORMAT_XRGB8888,
                    0u64,
                    fb1.pitch,
                    0u32,
                )
            };

        // 4. Export GEM handle as zero-copy DMA-BUF fd via DRM_IOCTL_PRIME_HANDLE_TO_FD
        let mut prime = DrmPrimeHandle {
            handle,
            flags: DRM_CLOEXEC | DRM_RDWR,
            fd: -1,
        };
        if unsafe { libc::ioctl(drm_fd, DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut prime) } != 0
            || prime.fd < 0
        {
            return Err(format!(
                "DRM_IOCTL_PRIME_HANDLE_TO_FD failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(prime.fd) };
        let meta = KmsExportedFrameMeta {
            card: card_path.to_string(),
            crtc_id,
            fb_id,
            width,
            height,
            fourcc,
            modifier,
            stride,
            offset,
        };
        Ok((meta, dmabuf_fd))
    }

    /// Sends JSON metadata + DMA-BUF fd atomically over a Unix domain socket via `SCM_RIGHTS`.
    pub fn send_dmabuf_over_unix_socket(
        sock_path: &str,
        meta: &KmsExportedFrameMeta,
        dmabuf_fd: &OwnedFd,
    ) -> Result<(), String> {
        let stream = UnixStream::connect(sock_path)
            .map_err(|e| format!("failed to connect to Unix socket {sock_path}: {e}"))?;
        let mut payload =
            serde_json::to_vec(meta).map_err(|e| format!("metadata serialize failed: {e}"))?;
        payload.push(b'\n');

        let mut iov = libc::iovec {
            iov_base: payload.as_mut_ptr().cast(),
            iov_len: payload.len(),
        };

        let cmsg_space = unsafe { libc::CMSG_SPACE(size_of::<libc::c_int>() as u32) as usize };
        // Use 8-byte aligned `u64` backing storage so `CMSG_FIRSTHDR` cast to `*mut cmsghdr`
        // never triggers alignment UB.
        let mut ctrl_buf = vec![0u64; cmsg_space.div_ceil(size_of::<u64>())];

        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;

        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err("CMSG_FIRSTHDR returned null".into());
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<libc::c_int>() as u32) as _;
            let raw_fd: libc::c_int = dmabuf_fd.as_raw_fd();
            ptr::copy_nonoverlapping(
                (&raw_fd as *const libc::c_int).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                size_of::<libc::c_int>(),
            );
        }

        let sent = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
        if sent < 0 {
            return Err(format!(
                "sendmsg(SCM_RIGHTS) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn linux_has_cap_sys_admin() -> bool {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return false;
    };
    parse_cap_eff_has_sys_admin(&status)
}

#[cfg(any(target_os = "linux", test))]
fn parse_cap_eff_has_sys_admin(proc_status: &str) -> bool {
    // CAP_SYS_ADMIN is bit 21 in Linux capability bitmasks.
    const CAP_SYS_ADMIN_BIT: u64 = 1 << 21;
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            if let Ok(mask) = u64::from_str_radix(rest.trim(), 16) {
                return (mask & CAP_SYS_ADMIN_BIT) != 0;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn linux_list_connectors() -> Vec<KmsConnector> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((card, connector)) = name.split_once('-') else {
            continue;
        };
        if !card.starts_with("card") {
            continue;
        }
        let status = std::fs::read_to_string(path.join("status"))
            .unwrap_or_else(|_| "unknown".into())
            .trim()
            .to_string();
        out.push(KmsConnector {
            card: card.to_string(),
            connector: connector.to_string(),
            status,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_cap_sys_admin_bit_correctly() {
        let unpriv = "Name:\tqlen-kms-helper\nCapEff:\t0000000000000000\n";
        assert!(!parse_cap_eff_has_sys_admin(unpriv));

        let cap_admin = "Name:\tqlen-kms-helper\nCapEff:\t0000000000200000\n";
        assert!(parse_cap_eff_has_sys_admin(cap_admin));
    }

    #[test]
    fn computes_standard_linux_drm_ioctl_numbers() {
        // DRM_IOCTL_PRIME_HANDLE_TO_FD = _IOWR('d', 0x2d, 12) = 0xC00C642D
        assert_eq!(linux_iowr(b'd' as u32, 0x2D, 12), 0xC00C_642D);
        // DRM_IOCTL_MODE_GETFB2 = _IOWR('d', 0xce, 104) = 0xC06864CE (64-bit padded struct size)
        assert_eq!(linux_iowr(b'd' as u32, 0xCE, 104), 0xC068_64CE);
    }

    #[test]
    fn probe_report_serializes_cleanly() {
        let report = probe_kms();
        let json = serde_json::to_string(&report).expect("serialize probe report");
        assert!(json.contains("\"os\""));
    }
}
