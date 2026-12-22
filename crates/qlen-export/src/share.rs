use std::path::{Path, PathBuf};
use std::process::Command;

use qlen_core::{sidecar_path_for_clip, ClipSidecar};
use serde::{Deserialize, Serialize};

use crate::trim::lossless_trim_mp4;
use crate::{plan_export, ExportError, ExportPlan, ExportPreset, ExportResult};

/// Extended 10-second Share targets matching DESIGN.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareTarget {
    Discord10Mb,
    Discord50Mb,
    Discord500Mb,
    Original,
    YouTube,
    Vertical916,
    GifLoop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareRequest {
    pub input_path: PathBuf,
    pub target: ShareTarget,
    pub trim_start_ms: Option<u64>,
    pub trim_end_ms: Option<u64>,
    pub sdr_tonemap_for_web: bool,
    pub copy_to_clipboard: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareOutcome {
    pub output_path: PathBuf,
    pub copied_to_clipboard: bool,
    pub chapters_copied: Option<String>,
    pub summary: String,
    pub output_bytes: u64,
}

fn configure_silent_command(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

fn unique_sibling_path(parent: &Path, stem: &str, suffix: &str, ext: &str) -> PathBuf {
    let first = parent.join(format!("{stem}{suffix}.{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000u32 {
        let cand = parent.join(format!("{stem}{suffix}_{n}.{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    parent.join(format!("{stem}{suffix}_{}.{ext}", std::process::id()))
}

fn paste_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd+V"
    } else {
        "Ctrl+V"
    }
}

fn write_derived_sidecar(
    out_path: &Path,
    base: Option<&ClipSidecar>,
    duration_ms: u64,
    override_dims: Option<(u32, u32)>,
) {
    let out_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.mp4")
        .to_string();
    let mut sc = base.cloned().unwrap_or_else(|| {
        ClipSidecar::new(
            out_name.clone(),
            0,
            duration_ms,
            1920,
            1080,
            60,
            1,
            qlen_core::VideoCodec::H264,
            qlen_core::CaptureModeKind::Display,
            None,
        )
    });
    sc.clip_file = out_name;
    if duration_ms > 0 {
        sc.duration_ms = duration_ms;
    }
    if let Some((w, h)) = override_dims {
        sc.width = w;
        sc.height = h;
    }
    let _ = sc.save_atomic(&sidecar_path_for_clip(out_path));
}

/// Executes a 1-click Share workflow (lossless-first, clipboard copy with valid Win32 owner HWND
/// & retry loop, YouTube upload launch + rebased `0:00` chapters from `<clip>.qlen.json` markers).
pub fn execute_share(req: &ShareRequest) -> ExportResult<ShareOutcome> {
    if !req.input_path.exists() {
        return Err(ExportError::Failed(format!(
            "clip not found: {}",
            req.input_path.display()
        )));
    }

    let parent = req.input_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = req
        .input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");

    // Step 1: If user trimmed, produce an instant lossless stream-copy trim first (0 quality loss).
    let (trimmed_opt, trimmed_duration_ms) = match (req.trim_start_ms, req.trim_end_ms) {
        (Some(s), Some(e)) if e > s => {
            let trimmed = unique_sibling_path(parent, stem, "_trim", "mp4");
            let rep = lossless_trim_mp4(&req.input_path, &trimmed, s, e)?;
            (Some(trimmed), Some(rep.duration_ms))
        }
        _ => (None, None),
    };
    let working_path = trimmed_opt.as_deref().unwrap_or(&req.input_path);
    let working_bytes = std::fs::metadata(working_path)
        .map(|m| m.len())
        .unwrap_or(0);

    let mut sidecar = ClipSidecar::load(&sidecar_path_for_clip(&req.input_path)).ok();
    if let (Some(sc), Some(s), Some(e)) = (sidecar.as_mut(), req.trim_start_ms, req.trim_end_ms) {
        if e > s {
            // Rebase sidecar duration and Alt+M chapters accurately to the trimmed sub-clip!
            sc.duration_ms = trimmed_duration_ms.unwrap_or(e.saturating_sub(s));
            sc.markers.retain(|m| m.t_ms >= s && m.t_ms <= e);
            for m in &mut sc.markers {
                m.t_ms = m.t_ms.saturating_sub(s);
            }
        }
    }
    if let Some(ref trimmed_path) = trimmed_opt {
        write_derived_sidecar(
            trimmed_path,
            sidecar.as_ref(),
            trimmed_duration_ms.unwrap_or(0),
            None,
        );
    }

    let duration_ms_for_sidecar = trimmed_duration_ms
        .or_else(|| sidecar.as_ref().map(|sc| sc.duration_ms))
        .unwrap_or(0);
    let duration_secs = trimmed_duration_ms
        .map(|ms| (ms as f64 / 1000.0).max(0.5))
        .or_else(|| {
            sidecar
                .as_ref()
                .filter(|sc| sc.duration_ms > 0)
                .map(|sc| (sc.duration_ms as f64 / 1000.0).max(0.5))
        })
        .unwrap_or(30.0);
    let source_height = sidecar.as_ref().map(|sc| sc.height).unwrap_or(1080);
    let paste = paste_shortcut();

    match req.target {
        ShareTarget::Original => {
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(working_path).is_ok()
            } else {
                false
            };
            let mb = working_bytes as f64 / (1024.0 * 1024.0);
            let summary = if copied {
                format!("Copied original {mb:.1} MB clip (lossless). Press {paste}.")
            } else {
                format!("Prepared original {mb:.1} MB clip (clipboard unavailable).")
            };
            Ok(ShareOutcome {
                output_path: working_path.to_path_buf(),
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary,
                output_bytes: working_bytes,
            })
        }
        ShareTarget::YouTube => {
            let chapters = sidecar
                .as_ref()
                .filter(|sc| !sc.markers.is_empty())
                .map(ClipSidecar::to_youtube_chapters);
            let chapters_copied_ok = if let Some(ref ch) = chapters {
                copy_text_to_clipboard(ch).is_ok()
            } else {
                false
            };
            let _ = reveal_in_file_manager(working_path);
            let _ = open_url("https://www.youtube.com/upload");
            let marker_count = sidecar.as_ref().map(|s| s.markers.len()).unwrap_or(0);
            Ok(ShareOutcome {
                output_path: working_path.to_path_buf(),
                copied_to_clipboard: chapters_copied_ok,
                chapters_copied: chapters,
                summary: if marker_count > 0 && chapters_copied_ok {
                    format!(
                        "Opened YouTube upload with {marker_count} chapters copied to clipboard."
                    )
                } else if marker_count > 0 {
                    format!(
                        "Opened YouTube upload ({marker_count} chapters prepared; clipboard busy)."
                    )
                } else {
                    "Opened YouTube upload and highlighted lossless clip in folder.".to_string()
                },
                output_bytes: working_bytes,
            })
        }
        ShareTarget::Discord10Mb | ShareTarget::Discord50Mb | ShareTarget::Discord500Mb => {
            let preset = match req.target {
                ShareTarget::Discord10Mb => ExportPreset::Discord10Mb,
                ShareTarget::Discord50Mb => ExportPreset::Discord50Mb,
                _ => ExportPreset::Discord500Mb,
            };
            let plan = plan_export(preset, working_bytes, duration_secs, source_height)?;
            let needs_hdr_tonemap = req.sdr_tonemap_for_web && input_is_hdr_pq(working_path);
            let final_path = match plan {
                ExportPlan::LosslessStreamCopy if !needs_hdr_tonemap => working_path.to_path_buf(),
                ExportPlan::LosslessStreamCopy => {
                    // Under size cap, but source is HDR and web SDR tone-mapping was requested.
                    let out = unique_sibling_path(parent, stem, "_discord", "mp4");
                    transcode_optional_ffmpeg(working_path, &out, 10_000, 160, None, true, false)?;
                    write_derived_sidecar(&out, sidecar.as_ref(), duration_ms_for_sidecar, None);
                    out
                }
                ExportPlan::HardwareTranscode {
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    target_height,
                } => {
                    let out = unique_sibling_path(parent, stem, "_discord", "mp4");
                    transcode_optional_ffmpeg(
                        working_path,
                        &out,
                        video_bitrate_kbps,
                        audio_bitrate_kbps,
                        target_height,
                        req.sdr_tonemap_for_web,
                        false,
                    )?;
                    let dims = target_height.map(|h| {
                        let w = sidecar
                            .as_ref()
                            .filter(|sc| sc.height > 0)
                            .map(|sc| ((sc.width as u64 * h as u64) / sc.height as u64) as u32 & !1)
                            .unwrap_or((h * 16 / 9) & !1);
                        (w.max(16), h)
                    });
                    write_derived_sidecar(&out, sidecar.as_ref(), duration_ms_for_sidecar, dims);
                    out
                }
            };
            let final_bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&final_path).is_ok()
            } else {
                false
            };
            let mb = final_bytes as f64 / (1024.0 * 1024.0);
            let summary = if copied {
                format!("Copied {mb:.1} MB clip ({preset:?}). Press {paste}.")
            } else {
                format!("Saved {mb:.1} MB clip ({preset:?}, clipboard unavailable).")
            };
            Ok(ShareOutcome {
                output_path: final_path,
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary,
                output_bytes: final_bytes,
            })
        }
        ShareTarget::Vertical916 => {
            let out = unique_sibling_path(parent, stem, "_9x16", "mp4");
            transcode_optional_ffmpeg(
                working_path,
                &out,
                8_000,
                128,
                None,
                req.sdr_tonemap_for_web,
                true,
            )?;
            write_derived_sidecar(
                &out,
                sidecar.as_ref(),
                duration_ms_for_sidecar,
                Some((1080, 1920)),
            );
            let final_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&out).is_ok()
            } else {
                false
            };
            let mb = final_bytes as f64 / (1024.0 * 1024.0);
            let summary = if copied {
                format!("Exported 9:16 vertical clip ({mb:.1} MB) and copied. Press {paste}.")
            } else {
                format!("Exported 9:16 vertical clip ({mb:.1} MB).")
            };
            Ok(ShareOutcome {
                output_path: out,
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary,
                output_bytes: final_bytes,
            })
        }
        ShareTarget::GifLoop => {
            let out = unique_sibling_path(parent, stem, "", "gif");
            export_gif_optional_ffmpeg(working_path, &out)?;
            let final_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&out).is_ok()
            } else {
                false
            };
            let mb = final_bytes as f64 / (1024.0 * 1024.0);
            let summary = if copied {
                format!("Exported {mb:.1} MB GIF loop and copied. Press {paste}.")
            } else {
                format!("Exported {mb:.1} MB GIF loop.")
            };
            Ok(ShareOutcome {
                output_path: out,
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary,
                output_bytes: final_bytes,
            })
        }
    }
}

/// Detects HDR10 PQ / BT.2020 directly from ISO BMFF `colr` (`nclx`) boxes with zero external tools.
fn input_is_hdr_pq(input: &Path) -> bool {
    if let Ok(mut file) = std::fs::File::open(input) {
        use std::io::Read;
        // Scan first 512 KiB (covers fast-start `moov` and fMP4 init `moov`).
        let mut buf = vec![0u8; 512 * 1024];
        if let Ok(n) = file.read(&mut buf) {
            let slice = &buf[..n];
            // ISO BMFF `colr` box payload: `nclx` + u16 primaries (9=BT.2020) + u16 transfer (16=PQ, 18=HLG)
            for w in slice.windows(15) {
                if &w[0..4] == b"colr" && &w[4..8] == b"nclx" {
                    let primaries = u16::from_be_bytes([w[8], w[9]]);
                    let transfer = u16::from_be_bytes([w[10], w[11]]);
                    if primaries == 9 || transfer == 16 || transfer == 18 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn transcode_optional_ffmpeg(
    input: &Path,
    output: &Path,
    video_kbps: u32,
    audio_kbps: u32,
    target_height: Option<u32>,
    sdr_tonemap: bool,
    vertical_9x16: bool,
) -> ExportResult<()> {
    let is_hdr = sdr_tonemap && input_is_hdr_pq(input);

    // On Windows, run zero-FFmpeg native Media Foundation transcode first (works on every Windows
    // 10/11 PC with zero external installs). For HDR10 PQ -> SDR tone-map, try FFmpeg first if
    // present, falling back to native MF automatically.
    #[cfg(target_os = "windows")]
    let native_err: Option<ExportError> = if !is_hdr {
        match crate::win_transcode::transcode_mp4_native(
            input,
            output,
            video_kbps,
            audio_kbps,
            target_height,
            vertical_9x16,
        ) {
            Ok(()) => return Ok(()),
            Err(e) => Some(e),
        }
    } else {
        None
    };
    #[cfg(not(target_os = "windows"))]
    let native_err: Option<ExportError> = None;
    let mut filters = Vec::new();
    if vertical_9x16 {
        filters.push("crop=ih*9/16:ih,scale=1080:1920".to_string());
    } else if let Some(h) = target_height {
        filters.push(format!("scale=-2:{h}"));
    }
    if is_hdr {
        // Real Hable HDR10 PQ -> Rec.709 SDR tone-mapping chain.
        filters.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                .to_string(),
        );
    } else if sdr_tonemap {
        filters.push("format=yuv420p".to_string());
    }

    let run_ffmpeg = |vf: &[String]| -> ExportResult<std::process::Output> {
        let mut cmd = Command::new("ffmpeg");
        configure_silent_command(&mut cmd);
        cmd.arg("-y").arg("-i").arg(input);
        if !vf.is_empty() {
            cmd.arg("-vf").arg(vf.join(","));
        }
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-b:v",
            &format!("{video_kbps}k"),
            "-maxrate",
            &format!("{video_kbps}k"),
            "-bufsize",
            &format!("{}k", video_kbps * 2),
            "-c:a",
            "aac",
            "-b:a",
            &format!("{audio_kbps}k"),
            "-movflags",
            "+faststart",
        ])
        .arg(output);
        cmd.output().map_err(|_| {
            if let Some(ref ne) = native_err {
                ExportError::Failed(format!(
                    "Native transcode failed ({ne}) and FFmpeg is not on PATH."
                ))
            } else {
                ExportError::Failed(
                    "Re-encoding requires FFmpeg on PATH (Windows: run `winget install Gyan.FFmpeg`). Lossless Trim and Original Share work with zero external tools."
                        .to_string(),
                )
            }
        })
    };

    let out = run_ffmpeg(&filters)?;
    if out.status.success() {
        return Ok(());
    }

    // If zscale/tonemap filter was unavailable in this FFmpeg build, retry cleanly with basic yuv420p.
    if is_hdr {
        let mut fallback = Vec::new();
        if vertical_9x16 {
            fallback.push("crop=ih*9/16:ih,scale=1080:1920".to_string());
        } else if let Some(h) = target_height {
            fallback.push(format!("scale=-2:{h}"));
        }
        fallback.push("format=yuv420p".to_string());
        let retry = run_ffmpeg(&fallback)?;
        if retry.status.success() {
            return Ok(());
        }
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    let last_line = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("unknown error");
    Err(ExportError::Failed(format!(
        "ffmpeg transcode failed: {last_line}"
    )))
}

fn export_gif_optional_ffmpeg(input: &Path, output: &Path) -> ExportResult<()> {
    // On Windows, run zero-FFmpeg native Media Foundation + pure-Rust GIF89a encoder first!
    #[cfg(target_os = "windows")]
    let native_err: Option<ExportError> =
        match crate::win_transcode::export_gif_native(input, output) {
            Ok(()) => return Ok(()),
            Err(e) => Some(e),
        };
    #[cfg(not(target_os = "windows"))]
    let native_err: Option<ExportError> = None;

    let mut cmd = Command::new("ffmpeg");
    configure_silent_command(&mut cmd);
    let out = cmd
        .arg("-y")
        .arg("-i")
        .arg(input)
        .args([
            "-vf",
            "fps=15,scale=640:-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
            "-loop",
            "0",
        ])
        .arg(output)
        .output()
        .map_err(|_| {
            if let Some(ref ne) = native_err {
                ExportError::Failed(format!(
                    "Native GIF export failed ({ne}) and FFmpeg is not on PATH."
                ))
            } else {
                ExportError::Failed(
                    "GIF export requires FFmpeg on PATH (Windows: run `winget install Gyan.FFmpeg`)."
                        .to_string(),
                )
            }
        })?;
    if !out.status.success() {
        return Err(ExportError::Failed(
            "ffmpeg GIF export exited non-zero".into(),
        ));
    }
    Ok(())
}

/// Normalizes Windows verbatim paths (`\\?\C:\...` and `\\?\UNC\server\share\...`) for
/// Shell/Explorer invocation without mangling UNC network shares.
pub fn normalize_windows_shell_path(raw: &str) -> String {
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = raw.strip_prefix(r"\\?\") {
        local.to_string()
    } else {
        raw.to_string()
    }
}

/// Reveals a file in the native OS file manager (`explorer /select,`, `open -R`, `xdg-open`).
pub fn reveal_in_file_manager(path: &Path) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let clean = normalize_windows_shell_path(&path.to_string_lossy());
        // Pass `/select,"<path>"` via `raw_arg` so paths with spaces (e.g. OneDrive folders)
        // highlight the exact clip in Explorer instead of opening Documents.
        let mut cmd = Command::new("explorer.exe");
        cmd.raw_arg(format!("/select,\"{clean}\""));
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(parent) = path.parent() {
            let _ = Command::new("xdg-open").arg(parent).spawn();
        }
    }
    Ok(())
}

/// Opens a URL in the user's default browser without flashing a console window.
pub fn open_url(url: &str) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("cmd");
        configure_silent_command(&mut cmd);
        let _ = cmd.args(["/C", "start", "", url]).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
    Ok(())
}

/// Copies a file path to the OS clipboard as a native file drop (`CF_HDROP` on Windows)
/// with a valid Win32 clipboard owner window and retry loop for transient clipboard locks.
pub fn copy_file_to_clipboard(path: &Path) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        win_clipboard::copy_file_hdrop(path)
    }
    #[cfg(target_os = "macos")]
    {
        mac_clipboard::copy_file_url(path)
    }
    #[cfg(target_os = "linux")]
    {
        linux_clipboard::copy_file_uri(path)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Err(ExportError::Failed(
            "file clipboard copy is not supported on this OS".into(),
        ))
    }
}

/// Copies UTF-8 text (e.g. YouTube `0:00` chapters) to the OS clipboard with retry loop.
pub fn copy_text_to_clipboard(text: &str) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        win_clipboard::copy_unicode_text(text)
    }
    #[cfg(target_os = "macos")]
    {
        mac_clipboard::copy_utf8_text(text)
    }
    #[cfg(target_os = "linux")]
    {
        linux_clipboard::copy_utf8_text(text)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = text;
        Err(ExportError::Failed(
            "text clipboard copy is not supported on this OS".into(),
        ))
    }
}

#[cfg(target_os = "macos")]
mod mac_clipboard {
    use std::ffi::{c_char, CString};
    use std::path::Path;

    use crate::{ExportError, ExportResult};

    extern "C" {
        fn qlen_mac_copy_file_to_pasteboard(path_utf8: *const c_char) -> bool;
        fn qlen_mac_copy_text_to_pasteboard(text_utf8: *const c_char) -> bool;
    }

    pub fn copy_file_url(path: &Path) -> ExportResult<()> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let c_path = CString::new(abs.to_string_lossy().as_bytes())
            .map_err(|_| ExportError::Failed("clip path contains NUL byte".into()))?;
        let ok = unsafe { qlen_mac_copy_file_to_pasteboard(c_path.as_ptr()) };
        if ok {
            Ok(())
        } else {
            Err(ExportError::Failed(
                "NSPasteboard writeObjects(fileURL) failed".into(),
            ))
        }
    }

    pub fn copy_utf8_text(text: &str) -> ExportResult<()> {
        let c_text = CString::new(text.as_bytes())
            .map_err(|_| ExportError::Failed("clipboard text contains NUL byte".into()))?;
        let ok = unsafe { qlen_mac_copy_text_to_pasteboard(c_text.as_ptr()) };
        if ok {
            Ok(())
        } else {
            Err(ExportError::Failed("NSPasteboard setString failed".into()))
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_clipboard {
    use std::io::Write;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use crate::{ExportError, ExportResult};

    fn percent_encode_file_uri(path: &Path) -> String {
        let raw = path.to_string_lossy();
        let mut out = String::from("file://");
        for b in raw.as_bytes() {
            match *b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                    out.push(*b as char);
                }
                byte => {
                    use std::fmt::Write as _;
                    let _ = write!(&mut out, "%{byte:02X}");
                }
            }
        }
        out.push_str("\r\n");
        out
    }

    fn pipe_to_cmd(program: &str, args: &[&str], payload: &[u8]) -> Result<(), String> {
        // Redirect BOTH stdout and stderr to null: wl-copy and xclip fork a background clipboard
        // owner that inherits open pipes, so `wait_with_output()` would hang indefinitely!
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("{program} not available: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(payload)
                .map_err(|e| format!("{program} stdin write failed: {e}"))?;
        }
        let status = child
            .wait()
            .map_err(|e| format!("{program} wait failed: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{program} exited with {status}"))
        }
    }

    pub fn copy_file_uri(path: &Path) -> ExportResult<()> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let uri_list = percent_encode_file_uri(&abs);
        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();

        if is_wayland
            && pipe_to_cmd("wl-copy", &["-t", "text/uri-list"], uri_list.as_bytes()).is_ok()
        {
            return Ok(());
        }
        if pipe_to_cmd(
            "xclip",
            &["-selection", "clipboard", "-t", "text/uri-list", "-i"],
            uri_list.as_bytes(),
        )
        .is_ok()
        {
            return Ok(());
        }
        if !is_wayland
            && pipe_to_cmd("wl-copy", &["-t", "text/uri-list"], uri_list.as_bytes()).is_ok()
        {
            return Ok(());
        }

        Err(ExportError::Failed(
            "Could not copy clip file to clipboard (install wl-clipboard on Wayland or xclip on X11)."
                .into(),
        ))
    }

    pub fn copy_utf8_text(text: &str) -> ExportResult<()> {
        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        if is_wayland && pipe_to_cmd("wl-copy", &[], text.as_bytes()).is_ok() {
            return Ok(());
        }
        if pipe_to_cmd("xclip", &["-selection", "clipboard", "-i"], text.as_bytes()).is_ok() {
            return Ok(());
        }
        if pipe_to_cmd("xsel", &["--clipboard", "--input"], text.as_bytes()).is_ok() {
            return Ok(());
        }
        if !is_wayland && pipe_to_cmd("wl-copy", &[], text.as_bytes()).is_ok() {
            return Ok(());
        }
        Err(ExportError::Failed(
            "Could not copy text to clipboard (install wl-clipboard on Wayland or xclip/xsel on X11)."
                .into(),
        ))
    }
}

#[cfg(target_os = "windows")]
mod win_clipboard {
    use std::mem::size_of;
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::DROPFILES;
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

    use crate::{ExportError, ExportResult};

    fn with_open_clipboard<F: FnOnce() -> ExportResult<()>>(f: F) -> ExportResult<()> {
        // Per Win32 docs, `EmptyClipboard()` requires a valid non-null owner HWND passed to `OpenClipboard`.
        let class_name: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let owner: Option<HWND> = unsafe {
            CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .ok()
        };

        let mut last_res = Err(ExportError::Failed(
            "failed to open OS clipboard after 5 retries".into(),
        ));
        for attempt in 0..5u32 {
            if unsafe { OpenClipboard(owner).is_ok() } {
                let _ = unsafe { EmptyClipboard() };
                last_res = f();
                let _ = unsafe { CloseClipboard() };
                break;
            }
            thread::sleep(Duration::from_millis(40 * u64::from(attempt + 1)));
        }

        if let Some(hwnd) = owner {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        last_res
    }

    pub fn copy_file_hdrop(path: &Path) -> ExportResult<()> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path_str = super::normalize_windows_shell_path(&abs.to_string_lossy());
        let mut wide: Vec<u16> = path_str.encode_utf16().collect();
        wide.push(0); // null-terminate path
        wide.push(0); // double-null terminate DROPFILES list

        let total_bytes = size_of::<DROPFILES>() + wide.len() * 2;
        with_open_clipboard(|| unsafe {
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, total_bytes)
                .map_err(|e| ExportError::Failed(format!("GlobalAlloc(HDROP): {e}")))?;
            let ptr = GlobalLock(hmem).cast::<u8>();
            if ptr.is_null() {
                return Err(ExportError::Failed("GlobalLock returned null".into()));
            }
            let df = DROPFILES {
                pFiles: size_of::<DROPFILES>() as u32,
                pt: Default::default(),
                fNC: false.into(),
                fWide: true.into(),
            };
            std::ptr::write(ptr.cast::<DROPFILES>(), df);
            std::ptr::copy_nonoverlapping(
                wide.as_ptr().cast::<u8>(),
                ptr.add(size_of::<DROPFILES>()),
                wide.len() * 2,
            );
            let _ = GlobalUnlock(hmem);
            SetClipboardData(u32::from(CF_HDROP.0), Some(HANDLE(hmem.0)))
                .map_err(|e| ExportError::Failed(format!("SetClipboardData(HDROP): {e}")))?;
            Ok(())
        })
    }

    pub fn copy_unicode_text(text: &str) -> ExportResult<()> {
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        wide.push(0);
        let total_bytes = wide.len() * 2;
        with_open_clipboard(|| unsafe {
            let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, total_bytes)
                .map_err(|e| ExportError::Failed(format!("GlobalAlloc(TEXT): {e}")))?;
            let ptr = GlobalLock(hmem).cast::<u8>();
            if ptr.is_null() {
                return Err(ExportError::Failed("GlobalLock returned null".into()));
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), ptr, total_bytes);
            let _ = GlobalUnlock(hmem);
            SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hmem.0)))
                .map_err(|e| ExportError::Failed(format!("SetClipboardData(TEXT): {e}")))?;
            Ok(())
        })
    }
}
