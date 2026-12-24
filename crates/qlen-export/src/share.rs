use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use qlen_core::{sidecar_path_for_clip, ClipSidecar};
use serde::{Deserialize, Serialize};

use crate::trim::{load_or_probe_sidecar, probe_mp4, trim_clip};
use crate::{plan_export, ExportError, ExportJob, ExportPlan, ExportPreset, ExportResult};

/// Name of the first audio track when Qlen records a mix of all sources into it.
pub const FULL_MIX_TRACK_NAME: &str = "Full Mix";

/// How long a GIF export may run. GIF files get very large after that.
pub(crate) const GIF_MAX_SECS: u64 = 15;

/// Extended 10-second Share targets matching DESIGN.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareTarget {
    Discord10Mb,
    Discord50Mb,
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

/// First free `<stem><suffix>.<ext>` path in `parent`, numbered when the name is taken.
pub fn unique_sibling_path(parent: &Path, stem: &str, suffix: &str, ext: &str) -> PathBuf {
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

/// Writes the sidecar of a re-encoded copy: same markers, new name, size and single audio track.
fn write_export_sidecar(out_path: &Path, base: &ClipSidecar) {
    let mut sc = base.clone();
    sc.clip_file = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("clip.mp4")
        .to_string();
    if let Ok(info) = probe_mp4(out_path) {
        sc.duration_ms = info.duration_ms;
        sc.width = info.width;
        sc.height = info.height;
        sc.fps_num = info.fps;
        sc.fps_den = 1;
        sc.codec = info.codec;
        sc.audio_tracks = info.audio_track_names.len().min(255) as u8;
        sc.audio_track_names = Vec::new();
    }
    let _ = sc.save_atomic(&sidecar_path_for_clip(out_path));
}

/// Deletes the intermediate trimmed clip once the re-encoded copy exists or the export failed.
struct TempTrim(Option<PathBuf>);

impl Drop for TempTrim {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(sidecar_path_for_clip(&p));
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Executes a 1-click Share workflow (lossless-first, clipboard copy with valid Win32 owner HWND
/// & retry loop, YouTube upload launch + rebased `0:00` chapters from `<clip>.qlen.json` markers).
pub fn execute_share(req: &ShareRequest, job: &ExportJob) -> ExportResult<ShareOutcome> {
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
    let mut temp_trim = TempTrim(None);
    let (working_path, sidecar) = match (req.trim_start_ms, req.trim_end_ms) {
        (Some(s), Some(e)) if e > s => {
            let trimmed = unique_sibling_path(parent, stem, "_trim", "mp4");
            temp_trim.0 = Some(trimmed.clone());
            // A GIF needs only its first seconds, and one more shows that the selection was longer.
            let e = match req.target {
                ShareTarget::GifLoop => e.min(s + (GIF_MAX_SECS + 1) * 1_000),
                _ => e,
            };
            let (_, sc) = trim_clip(&req.input_path, &trimmed, s, e, job)?;
            (trimmed, sc)
        }
        _ => (
            req.input_path.clone(),
            load_or_probe_sidecar(&req.input_path)?,
        ),
    };
    job.check_cancelled()?;
    let working_path = working_path.as_path();
    let working_bytes = std::fs::metadata(working_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let duration_secs = sidecar.duration_ms as f64 / 1000.0;
    let paste = paste_shortcut();

    match req.target {
        ShareTarget::Original => {
            temp_trim.0 = None; // the trimmed clip is the result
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
            temp_trim.0 = None; // the trimmed clip is the result
            let marker_count = sidecar.markers.len();
            let chapters = (marker_count > 0).then(|| sidecar.to_youtube_chapters());
            let chapters_copied_ok = if let Some(ref ch) = chapters {
                copy_text_to_clipboard(ch).is_ok()
            } else {
                false
            };
            let _ = reveal_in_file_manager(working_path);
            let _ = open_url("https://www.youtube.com/upload");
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
        ShareTarget::Discord10Mb | ShareTarget::Discord50Mb => {
            let (preset, limit) = match req.target {
                ShareTarget::Discord10Mb => (ExportPreset::Discord10Mb, "10 MB"),
                _ => (ExportPreset::Discord50Mb, "50 MB"),
            };
            let plan = plan_export(preset, working_bytes, duration_secs, sidecar.height)?;
            let info = probe_mp4(working_path)?;
            let settings = match plan {
                ExportPlan::LosslessStreamCopy if !(req.sdr_tonemap_for_web && info.is_hdr) => None,
                // Small enough already, but HDR looks washed out in Discord.
                ExportPlan::LosslessStreamCopy => Some(TranscodeSettings {
                    video_kbps: ((working_bytes * 8) as f64 / duration_secs.max(0.5) / 1_000.0)
                        .clamp(300.0, 10_000.0) as u32,
                    audio_kbps: 128,
                    target_height: None,
                    vertical_9x16: false,
                    halve_fps: false,
                }),
                ExportPlan::HardwareTranscode {
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    target_height,
                } => Some(TranscodeSettings {
                    video_kbps: video_bitrate_kbps,
                    audio_kbps: audio_bitrate_kbps,
                    target_height,
                    vertical_9x16: false,
                    halve_fps: false,
                }),
            };
            let final_path = match settings {
                None => {
                    temp_trim.0 = None; // the trimmed clip is the result
                    working_path.to_path_buf()
                }
                Some(settings) => {
                    let out = unique_sibling_path(parent, stem, "_discord", "mp4");
                    let max_bytes = preset.target_max_bytes();
                    transcode_to_fit(working_path, &out, settings, max_bytes, job)?;
                    write_export_sidecar(&out, &sidecar);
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
                format!("Copied {mb:.1} MB clip (Discord {limit}). Press {paste}.")
            } else {
                format!("Saved {mb:.1} MB clip (Discord {limit}, clipboard unavailable).")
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
            transcode(
                working_path,
                &out,
                &TranscodeSettings {
                    video_kbps: 8_000,
                    audio_kbps: 128,
                    target_height: None,
                    vertical_9x16: true,
                    halve_fps: false,
                },
                job,
            )?;
            write_export_sidecar(&out, &sidecar);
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
            export_gif(working_path, &out, duration_secs, job)?;
            let final_bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            let copied = if req.copy_to_clipboard {
                copy_file_to_clipboard(&out).is_ok()
            } else {
                false
            };
            let mb = final_bytes as f64 / (1024.0 * 1024.0);
            let mut summary = if copied {
                format!("Exported {mb:.1} MB GIF loop and copied. Press {paste}.")
            } else {
                format!("Exported {mb:.1} MB GIF loop.")
            };
            if duration_secs > GIF_MAX_SECS as f64 + 0.5 {
                summary.push_str(&format!(" It covers the first {GIF_MAX_SECS} seconds."));
            }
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

#[derive(Debug, Clone, Copy)]
pub struct TranscodeSettings {
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub target_height: Option<u32>,
    pub vertical_9x16: bool,
    /// Drops every second frame, so each remaining frame gets twice the data.
    pub halve_fps: bool,
}

/// Bitrate that makes the whole file `ratio` of its size. The sound keeps its share.
fn smaller_video_kbps(settings: &TranscodeSettings, ratio: f64) -> u32 {
    let total = f64::from(settings.video_kbps + settings.audio_kbps) * ratio * 0.95;
    (total as u32).saturating_sub(settings.audio_kbps).max(100)
}

/// Transcodes, checks the real file size, and tries again with less data when it is too big.
fn transcode_to_fit(
    input: &Path,
    output: &Path,
    mut settings: TranscodeSettings,
    max_bytes: u64,
    job: &ExportJob,
) -> ExportResult<()> {
    for attempt in 0..3 {
        if let Err(e) = transcode(input, output, &settings, job) {
            // The result of the attempt before is still there, and too big.
            let _ = std::fs::remove_file(output);
            return Err(e);
        }
        let bytes = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
        if bytes <= max_bytes {
            return Ok(());
        }
        let ratio = max_bytes as f64 / bytes as f64;
        settings.video_kbps = smaller_video_kbps(&settings, ratio);
        // Slightly too big: a bit less bitrate is enough. Otherwise the picture is too busy.
        settings.halve_fps |= ratio < 0.85 || attempt == 1;
        if attempt == 1 {
            settings.target_height = Some(settings.target_height.unwrap_or(480).min(480));
        }
    }
    let _ = std::fs::remove_file(output);
    Err(ExportError::Failed(format!(
        "This clip has too much motion to fit {} MB. Trim it shorter first.",
        max_bytes.div_ceil(5_000_000) * 5
    )))
}

/// Which audio tracks make up everything the viewer should hear, by position.
///
/// The recorder uses this to build its "Full Mix" track, and exports use it for clips that have
/// none. System audio already contains the voice chat app, so adding that track would double it.
pub fn audio_tracks_in_mix(names: &[String]) -> Vec<usize> {
    let first = names.first().map_or("", String::as_str);
    if first == FULL_MIX_TRACK_NAME {
        return vec![0];
    }
    (0..names.len())
        .filter(|&i| match names[i].strip_prefix("Comms: ") {
            Some(app) => {
                !first.starts_with("System Audio") || first.ends_with(&format!("(excl. {app})"))
            }
            None => true,
        })
        .collect()
}

fn transcode(
    input: &Path,
    output: &Path,
    settings: &TranscodeSettings,
    job: &ExportJob,
) -> ExportResult<()> {
    let info = probe_mp4(input)?;

    // On Windows, Media Foundation does the whole job with nothing to install.
    #[cfg(target_os = "windows")]
    let native_err =
        match crate::win_transcode::transcode_mp4_native(input, output, settings, &info, job) {
            Err(e) if !matches!(e, ExportError::Cancelled) => Some(e),
            done => return done,
        };
    #[cfg(not(target_os = "windows"))]
    let native_err: Option<ExportError> = None;

    let mut filters = Vec::new();
    if settings.vertical_9x16 {
        filters.push("crop=min(iw\\,ih*9/16):ih,scale=1080:1920".to_string());
    } else if let Some(h) = settings.target_height {
        filters.push(format!("scale=-2:{h}"));
    }
    let tonemap = "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv";
    if info.is_hdr {
        filters.push(tonemap.to_string());
    }
    filters.push("format=yuv420p".to_string());

    let audio_tracks = audio_tracks_in_mix(&info.audio_track_names);
    let run = |vf: &[String]| {
        let mut cmd = ffmpeg_command();
        cmd.arg("-i").arg(input);
        cmd.arg("-vf").arg(vf.join(","));
        cmd.args(["-map", "0:v:0"]);
        if audio_tracks.len() > 1 {
            let inputs: String = audio_tracks.iter().map(|i| format!("[0:a:{i}]")).collect();
            cmd.arg("-filter_complex")
                .arg(format!(
                    "{inputs}amix=inputs={}:normalize=0[a]",
                    audio_tracks.len()
                ))
                .args(["-map", "[a]"]);
        } else {
            cmd.args(["-map", "0:a:0?"]);
        }
        if settings.halve_fps {
            cmd.arg("-r").arg((info.fps / 2).max(15).to_string());
        }
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-b:v",
            &format!("{}k", settings.video_kbps),
            "-maxrate",
            &format!("{}k", settings.video_kbps),
            "-bufsize",
            &format!("{}k", settings.video_kbps * 2),
            "-c:a",
            "aac",
            "-b:a",
            &format!("{}k", settings.audio_kbps),
            "-movflags",
            "+faststart",
        ]);
        run_ffmpeg(cmd, output, native_err.as_ref(), job)
    };

    match run(&filters) {
        // Some FFmpeg builds have no zscale filter. Retry without tone mapping.
        Err(ExportError::Failed(_)) if info.is_hdr => {
            filters.retain(|f| f != tonemap);
            run(&filters)
        }
        done => done,
    }
}

fn ffmpeg_command() -> Command {
    let mut cmd = Command::new("ffmpeg");
    configure_silent_command(&mut cmd);
    cmd.args(["-y", "-loglevel", "error", "-nostats"]);
    cmd
}

/// Runs FFmpeg into `output`, stops it when the user cancels, and leaves no partial file behind.
fn run_ffmpeg(
    mut cmd: Command,
    output: &Path,
    native_err: Option<&ExportError>,
    job: &ExportJob,
) -> ExportResult<()> {
    let mut child = cmd
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            ExportError::Failed(match native_err {
                Some(e) => e.to_string(),
                None => {
                    "This export needs FFmpeg on PATH. Lossless Trim and Original work without it."
                        .to_string()
                }
            })
        })?;
    // A damaged clip gives many error lines. FFmpeg would wait for ever if nobody read them.
    let errors = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = std::io::Read::read_to_end(&mut pipe, &mut text);
            String::from_utf8_lossy(&text).into_owned()
        })
    });
    let status = loop {
        if let Err(cancelled) = job.check_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(output);
            return Err(cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => return Err(ExportError::Failed(format!("ffmpeg wait failed: {e}"))),
        }
    };
    if status.success() {
        return Ok(());
    }
    let _ = std::fs::remove_file(output);
    let stderr = errors.and_then(|t| t.join().ok()).unwrap_or_default();
    let last_line = stderr.lines().rev().find(|l| !l.trim().is_empty());
    Err(ExportError::Failed(format!(
        "ffmpeg failed: {}",
        last_line.unwrap_or("unknown error")
    )))
}

fn export_gif(
    input: &Path,
    output: &Path,
    duration_secs: f64,
    job: &ExportJob,
) -> ExportResult<()> {
    #[cfg(target_os = "windows")]
    let native_err =
        match crate::win_transcode::export_gif_native(input, output, duration_secs, job) {
            Err(e) if !matches!(e, ExportError::Cancelled) => Some(e),
            done => return done,
        };
    #[cfg(not(target_os = "windows"))]
    let native_err: Option<ExportError> = None;
    #[cfg(not(target_os = "windows"))]
    let _ = duration_secs;

    let mut cmd = ffmpeg_command();
    cmd.arg("-t")
        .arg(GIF_MAX_SECS.to_string())
        .arg("-i")
        .arg(input)
        .args([
            "-vf",
            "fps=15,scale=640:-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
            "-loop",
            "0",
        ]);
    run_ffmpeg(cmd, output, native_err.as_ref(), job)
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
    use std::path::Path;
    use std::thread;
    use std::time::Duration;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_HDROP, CF_UNICODETEXT, CLIPBOARD_FORMAT};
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

    fn put(format: CLIPBOARD_FORMAT, bytes: &[u8]) -> ExportResult<()> {
        with_open_clipboard(|| unsafe {
            let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
                .map_err(|e| ExportError::Failed(format!("GlobalAlloc: {e}")))?;
            let ptr = GlobalLock(mem).cast::<u8>();
            let mut done = Err(ExportError::Failed("GlobalLock returned null".into()));
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
                let _ = GlobalUnlock(mem);
                done = SetClipboardData(u32::from(format.0), Some(HANDLE(mem.0)))
                    .map(|_| ())
                    .map_err(|e| ExportError::Failed(format!("SetClipboardData: {e}")));
            }
            if done.is_err() {
                // Only a successful call hands the memory over to Windows.
                let _ = GlobalFree(Some(mem));
            }
            done
        })
    }

    pub fn copy_file_hdrop(path: &Path) -> ExportResult<()> {
        let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let path_str = super::normalize_windows_shell_path(&abs.to_string_lossy());
        // DROPFILES: offset of the list, x, y, non-client area, wide characters.
        let header = [20u32, 0, 0, 0, 1];
        let mut bytes: Vec<u8> = header.iter().flat_map(|v| v.to_le_bytes()).collect();
        // One path with its end, then the end of the list.
        let list = path_str.encode_utf16().chain([0, 0]);
        bytes.extend(list.flat_map(u16::to_le_bytes));
        put(CF_HDROP, &bytes)
    }

    pub fn copy_unicode_text(text: &str) -> ExportResult<()> {
        let wide = text.encode_utf16().chain([0]);
        put(
            CF_UNICODETEXT,
            &wide.flat_map(u16::to_le_bytes).collect::<Vec<u8>>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn many_error_lines_do_not_block_ffmpeg() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut noisy = Command::new("cmd");
        noisy.args([
            "/C",
            "(for /L %i in (1,1,2000) do @echo bad data 1>&2) & exit 1 &",
        ]);
        let job = ExportJob::default();
        let done = std::thread::scope(|s| {
            let run = s.spawn(|| run_ffmpeg(noisy, &dir.path().join("out.mp4"), None, &job));
            for _ in 0..200 {
                if run.is_finished() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            job.cancel();
            run.join().expect("thread")
        });
        let err = done.expect_err("exit code 1").to_string();
        assert!(err.contains("bad data"), "{err}");
    }

    #[test]
    fn a_second_try_counts_the_sound_that_cannot_shrink() {
        let settings = TranscodeSettings {
            video_kbps: 200,
            audio_kbps: 96,
            target_height: None,
            vertical_9x16: false,
            halve_fps: false,
        };
        let total = smaller_video_kbps(&settings, 0.9) + 96;
        assert!((250..=266).contains(&total), "{total}");
        assert_eq!(smaller_video_kbps(&settings, 0.1), 100);
    }

    #[test]
    fn a_mix_never_holds_the_voice_chat_twice() {
        let mix = |names: &[&str]| {
            audio_tracks_in_mix(&names.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        assert_eq!(mix(&[FULL_MIX_TRACK_NAME, "Game", "Microphone"]), [0]);
        assert_eq!(
            mix(&["System Audio", "Comms: Discord", "Microphone"]),
            [0, 2]
        );
        assert_eq!(
            mix(&[
                "System Audio (excl. Discord)",
                "Comms: Discord",
                "Microphone"
            ]),
            [0, 1, 2]
        );
        assert_eq!(mix(&["Comms: Discord", "Microphone"]), [0, 1]);
        assert!(mix(&[]).is_empty());
    }
}
