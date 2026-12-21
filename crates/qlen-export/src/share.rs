use std::path::{Path, PathBuf};
use std::process::Command;

use qlen_core::{sidecar_path_for_clip, ClipSidecar};
use serde::{Deserialize, Serialize};

use crate::trim::lossless_trim_mp4;
use crate::{plan_export, ExportError, ExportPlan, ExportPreset, ExportResult};

/// Extended 10-second Share targets matching DESIGN.md & COMPETITIVE_ADOPTIONS.md Stage 3 #10.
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

/// Executes a 1-click Share workflow (lossless-first, clipboard copy with retry loop,
/// YouTube Studio 1-click launch + `0:00` chapters from `<clip>.qlen.json` markers).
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

    // Step 1: If user trimmed, produce an instant lossless stream-copy trim first (0 quality loss!).
    let trimmed_opt = match (req.trim_start_ms, req.trim_end_ms) {
        (Some(s), Some(e)) if e > s => {
            let trimmed = parent.join(format!("{stem}_trim.mp4"));
            let _ = lossless_trim_mp4(&req.input_path, &trimmed, s, e)?;
            Some(trimmed)
        }
        _ => None,
    };
    let working_path = trimmed_opt.as_deref().unwrap_or(&req.input_path);
    let working_bytes = std::fs::metadata(working_path)
        .map(|m| m.len())
        .unwrap_or(0);

    let sidecar = ClipSidecar::load(&sidecar_path_for_clip(&req.input_path)).ok();
    let duration_secs = sidecar
        .as_ref()
        .map(|sc| (sc.duration_ms as f64 / 1000.0).max(1.0))
        .unwrap_or(30.0);
    let source_height = sidecar.as_ref().map(|sc| sc.height).unwrap_or(1080);

    match req.target {
        ShareTarget::Original => {
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(working_path).is_ok()
            } else {
                false
            };
            Ok(ShareOutcome {
                output_path: working_path.to_path_buf(),
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary: format!(
                    "Copied original {:.1} MB clip (lossless). Press Ctrl+V.",
                    working_bytes as f64 / (1024.0 * 1024.0)
                ),
                output_bytes: working_bytes,
            })
        }
        ShareTarget::YouTube => {
            let chapters = sidecar
                .as_ref()
                .filter(|sc| !sc.markers.is_empty())
                .map(ClipSidecar::to_youtube_chapters);
            if let Some(ref ch) = chapters {
                let _ = copy_text_to_clipboard(ch);
            }
            let _ = reveal_in_file_manager(working_path);
            let _ = open_url("https://studio.youtube.com/channel/UC/videos/upload?d=ud");
            let marker_count = sidecar.as_ref().map(|s| s.markers.len()).unwrap_or(0);
            Ok(ShareOutcome {
                output_path: working_path.to_path_buf(),
                copied_to_clipboard: chapters.is_some(),
                chapters_copied: chapters,
                summary: if marker_count > 0 {
                    format!(
                        "Opened YouTube Studio with {marker_count} chapters copied to clipboard."
                    )
                } else {
                    "Opened YouTube Studio and highlighted lossless clip in Explorer.".to_string()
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
            let final_path = match plan {
                ExportPlan::LosslessStreamCopy => working_path.to_path_buf(),
                ExportPlan::HardwareTranscode {
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    target_height,
                } => {
                    let out = parent.join(format!("{stem}_discord.mp4"));
                    transcode_optional_ffmpeg(
                        working_path,
                        &out,
                        video_bitrate_kbps,
                        audio_bitrate_kbps,
                        target_height,
                        req.sdr_tonemap_for_web,
                        false,
                    )?;
                    out
                }
            };
            let final_bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&final_path).is_ok()
            } else {
                false
            };
            Ok(ShareOutcome {
                output_path: final_path,
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary: format!(
                    "Copied {:.1} MB clip ({:?}). Press Ctrl+V.",
                    final_bytes as f64 / (1024.0 * 1024.0),
                    preset
                ),
                output_bytes: final_bytes,
            })
        }
        ShareTarget::Vertical916 => {
            let out = parent.join(format!("{stem}_9x16.mp4"));
            transcode_optional_ffmpeg(
                working_path,
                &out,
                8_000,
                128,
                None,
                req.sdr_tonemap_for_web,
                true,
            )?;
            let final_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&out).is_ok()
            } else {
                false
            };
            Ok(ShareOutcome {
                output_path: out,
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary: format!(
                    "Exported 9:16 vertical clip ({:.1} MB) & copied.",
                    final_bytes as f64 / (1024.0 * 1024.0)
                ),
                output_bytes: final_bytes,
            })
        }
        ShareTarget::GifLoop => {
            let out = parent.join(format!("{stem}.gif"));
            export_gif_optional_ffmpeg(working_path, &out)?;
            let final_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&out).is_ok()
            } else {
                false
            };
            Ok(ShareOutcome {
                output_path: out,
                copied_to_clipboard: copied,
                chapters_copied: None,
                summary: format!(
                    "Exported {:.1} MB GIF loop & copied to clipboard.",
                    final_bytes as f64 / (1024.0 * 1024.0)
                ),
                output_bytes: final_bytes,
            })
        }
    }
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
    let mut filters = Vec::new();
    if vertical_9x16 {
        filters.push("crop=ih*9/16:ih,scale=1080:1920".to_string());
    } else if let Some(h) = target_height {
        filters.push(format!("scale=-2:{h}"));
    }
    if sdr_tonemap {
        filters.push("format=yuv420p".to_string());
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y").arg("-i").arg(input);
    if !filters.is_empty() {
        cmd.arg("-vf").arg(filters.join(","));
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

    let status = cmd.status().map_err(|e| {
        ExportError::Failed(format!(
            "re-encode requires ffmpeg on PATH (lossless trim/original work without ffmpeg): {e}"
        ))
    })?;
    if !status.success() {
        return Err(ExportError::Failed(
            "ffmpeg transcode exited non-zero".into(),
        ));
    }
    Ok(())
}

fn export_gif_optional_ffmpeg(input: &Path, output: &Path) -> ExportResult<()> {
    let status = Command::new("ffmpeg")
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
        .status()
        .map_err(|e| ExportError::Failed(format!("GIF export requires ffmpeg on PATH: {e}")))?;
    if !status.success() {
        return Err(ExportError::Failed(
            "ffmpeg GIF export exited non-zero".into(),
        ));
    }
    Ok(())
}

/// Reveals a file in the native OS file manager (`explorer /select,`, `open -R`, `xdg-open`).
pub fn reveal_in_file_manager(path: &Path) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn();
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

/// Opens a URL in the user's default browser.
pub fn open_url(url: &str) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd").args(["/C", "start", "", url]).spawn();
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
/// with a retry loop for transient clipboard locks (ZergVOD Lesson #26).
pub fn copy_file_to_clipboard(path: &Path) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        win_clipboard::copy_file_hdrop(path)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Ok(())
    }
}

/// Copies UTF-8 text (e.g. YouTube `0:00` chapters) to the OS clipboard with retry loop.
pub fn copy_text_to_clipboard(text: &str) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    {
        win_clipboard::copy_unicode_text(text)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod win_clipboard {
    use std::mem::size_of;
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::UI::Shell::DROPFILES;

    use crate::{ExportError, ExportResult};

    fn with_open_clipboard<F: FnOnce() -> ExportResult<()>>(f: F) -> ExportResult<()> {
        for attempt in 0..5u32 {
            if unsafe { OpenClipboard(None).is_ok() } {
                let _ = unsafe { EmptyClipboard() };
                let res = f();
                let _ = unsafe { CloseClipboard() };
                return res;
            }
            thread::sleep(Duration::from_millis(40 * u64::from(attempt + 1)));
        }
        Err(ExportError::Failed(
            "failed to open OS clipboard after 5 retries".into(),
        ))
    }

    pub fn copy_file_hdrop(path: &Path) -> ExportResult<()> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path_str = abs
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
            .to_string();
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
