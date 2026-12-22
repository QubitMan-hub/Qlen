use std::env;
#[cfg(target_os = "windows")]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;
#[cfg(not(target_os = "windows"))]
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use qlen_core::{
    check_github_release, cleanup_stale_old_binary, default_clips_dir, default_config_path,
    download_verify_and_apply_update, load_or_init_config, repair_fmp4_in_place, AppConfig,
    DEFAULT_GITHUB_REPO,
};
use qlen_export::{plan_export, ExportPlan, ExportPreset};
use qlen_hotkey::{plan_combat_tolerant_registrations, HotkeyAction, KeyCombo};
use tracing::{info, warn};

use crate::http::LoopbackHttpServer;
use crate::ipc::{
    default_ipc_discovery_path, generate_session_token, send_ipc_command, DaemonRuntime,
    IpcCommand, IpcServer,
};
use crate::selftest::{run_probe, run_selftest_core, run_selftest_live};

/// How the tray daemon launches the on-demand OS WebView UI window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLaunchStrategy {
    /// Unified single-binary mode: spawns `std::env::current_exe()` with `--ui` or `--settings`.
    SelfExeFlag,
    /// Multi-binary developer mode: spawns sibling `qlen-ui-shell`.
    SiblingShellBinary,
}

fn build_hotkey_plan(hk: &qlen_core::HotkeyConfig) -> Vec<qlen_hotkey::PlannedRegistration> {
    let mut bindings = Vec::new();
    if let Ok(c) = KeyCombo::parse(&hk.save_replay) {
        bindings.push((HotkeyAction::SaveReplay, c));
    }
    if let Ok(c) = KeyCombo::parse(&hk.toggle_record) {
        bindings.push((HotkeyAction::ToggleRecord, c));
    }
    if let Ok(c) = KeyCombo::parse(&hk.add_bookmark) {
        bindings.push((HotkeyAction::AddBookmark, c));
    }
    plan_combat_tolerant_registrations(&bindings, hk.combat_modifier_tolerance)
}

pub fn default_data_paths() -> (PathBuf, PathBuf) {
    #[cfg(target_os = "windows")]
    let clips = resolve_windows_videos_dir().unwrap_or_else(default_clips_dir);
    #[cfg(not(target_os = "windows"))]
    let clips = default_clips_dir();
    (clips, default_config_path())
}

#[cfg(target_os = "windows")]
fn resolve_windows_videos_dir() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};

    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KNOWN_FOLDER_FLAG(0), None) };
    if let Ok(pwstr) = raw {
        let videos = unsafe { pwstr.to_string().ok() };
        unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
        if let Some(dir) = videos.filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(dir).join("Qlen"));
        }
    }
    None
}

fn show_daemon_fatal_error(title: &str, message: &str) {
    eprintln!("{title}: {message}");
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let w_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let w_msg: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(w_msg.as_ptr()),
                PCWSTR(w_title.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

/// Waits up to 5 seconds for `old_pid` to terminate after an atomic self-update before deleting
/// `.old` or acquiring global hotkeys / single-instance mutex.
pub fn wait_for_pid_exit(old_pid: u32) {
    if old_pid == 0 || old_pid == std::process::id() {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, old_pid) {
                let _ = WaitForSingleObject(handle, 5000);
                let _ = CloseHandle(handle);
            }
        }
    }
    #[cfg(unix)]
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let alive = unsafe { libc::kill(old_pid as libc::pid_t, 0) } == 0;
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// RAII guard for the OS single-instance daemon lock (`Local\QlenDaemonSingleton` on Windows,
/// advisory `flock(LOCK_EX | LOCK_NB)` on macOS and Linux).
pub struct SingleInstanceGuard {
    #[cfg(target_os = "windows")]
    handle: windows::Win32::Foundation::HANDLE,
    #[cfg(unix)]
    _lock_file: std::fs::File,
}

impl SingleInstanceGuard {
    /// Attempts to acquire the single-instance lock. Returns `None` if another Qlen daemon is
    /// already running in this user session.
    pub fn try_acquire() -> Option<Self> {
        #[cfg(target_os = "windows")]
        {
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
            use windows::Win32::System::Threading::CreateMutexW;

            let name: Vec<u16> = "Local\\QlenDaemonSingleton\0".encode_utf16().collect();
            let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()? };
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            Some(Self { handle })
        }
        #[cfg(unix)]
        {
            use std::fs::OpenOptions;
            use std::os::fd::AsRawFd;

            let dir = qlen_core::default_local_data_dir();
            let _ = std::fs::create_dir_all(&dir);
            let lock_path = dir.join("daemon.lock");
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .ok()?;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return None;
            }
            Some(Self { _lock_file: file })
        }
        #[cfg(not(any(target_os = "windows", unix)))]
        {
            Some(Self {})
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::CloseHandle;
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }
}

/// RAII guard preventing duplicate on-demand Qlen UI windows (even on rapid Open Library /
/// Tray -> Settings clicks).
pub struct UiSingleInstanceGuard {
    #[cfg(target_os = "windows")]
    handle: windows::Win32::Foundation::HANDLE,
    #[cfg(unix)]
    _lock_file: std::fs::File,
}

impl UiSingleInstanceGuard {
    pub fn try_acquire() -> Option<Self> {
        #[cfg(target_os = "windows")]
        {
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
            use windows::Win32::System::Threading::CreateMutexW;

            let name: Vec<u16> = "Local\\QlenUiWindowSingleton\0".encode_utf16().collect();
            let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()? };
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            Some(Self { handle })
        }
        #[cfg(unix)]
        {
            use std::fs::OpenOptions;
            use std::os::fd::AsRawFd;

            let dir = qlen_core::default_local_data_dir();
            let _ = std::fs::create_dir_all(&dir);
            let lock_path = dir.join("ui.lock");
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .ok()?;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return None;
            }
            Some(Self { _lock_file: file })
        }
        #[cfg(not(any(target_os = "windows", unix)))]
        {
            Some(Self {})
        }
    }
}

impl Drop for UiSingleInstanceGuard {
    fn drop(&mut self) {
        clear_ui_window_hwnd();
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::CloseHandle;
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }
}

fn ui_hwnd_file_path() -> PathBuf {
    qlen_core::default_local_data_dir().join("ui.hwnd")
}

/// Records the active Qlen UI window handle and PID so `focus_existing_ui_window()` focuses
/// our exact window rather than any unrelated window titled "Qlen".
pub fn register_ui_window_hwnd(hwnd: usize) {
    let dir = qlen_core::default_local_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let payload = format!("{}:{hwnd}", std::process::id());
    let _ = std::fs::write(ui_hwnd_file_path(), payload);
}

pub fn clear_ui_window_hwnd() {
    let _ = std::fs::remove_file(ui_hwnd_file_path());
}

/// Focuses an already-open Qlen UI window if present, returning `true` if focused.
pub fn focus_existing_ui_window() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowThreadProcessId, IsWindow, SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        if let Ok(raw) = std::fs::read_to_string(ui_hwnd_file_path()) {
            if let Some((pid_s, hwnd_s)) = raw.trim().split_once(':') {
                if let (Ok(expected_pid), Ok(hwnd_val)) =
                    (pid_s.parse::<u32>(), hwnd_s.parse::<usize>())
                {
                    let hwnd = HWND(hwnd_val as *mut core::ffi::c_void);
                    unsafe {
                        if IsWindow(Some(hwnd)).as_bool() {
                            let mut actual_pid = 0u32;
                            GetWindowThreadProcessId(hwnd, Some(&mut actual_pid));
                            if actual_pid == expected_pid {
                                let _ = ShowWindow(hwnd, SW_RESTORE);
                                let _ = SetForegroundWindow(hwnd);
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Syncs Windows `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` for `"Qlen"`.
pub fn sync_windows_autostart(enabled: bool) {
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::System::Registry::{
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
            KEY_SET_VALUE, REG_SZ,
        };

        let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
            .encode_utf16()
            .collect();
        let val_name: Vec<u16> = "Qlen\0".encode_utf16().collect();
        let mut hkey = HKEY::default();
        let opened = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if opened.is_err() {
            return;
        }

        if enabled {
            if let Ok(exe) = env::current_exe() {
                let permanent = resolve_permanent_windows_exe(&exe);
                let cmd_line = format!("\"{}\" --background\0", permanent.display());
                let wide: Vec<u16> = cmd_line.encode_utf16().collect();
                let bytes: &[u8] = unsafe {
                    std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2)
                };
                unsafe {
                    let _ = RegSetValueExW(
                        hkey,
                        PCWSTR(val_name.as_ptr()),
                        Some(0),
                        REG_SZ,
                        Some(bytes),
                    );
                }
            }
        } else {
            unsafe {
                let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            }
        }
        unsafe {
            let _ = RegCloseKey(hkey);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
    }
}

/// Whether the current OS supports a Desktop shortcut toggle inside Qlen.
pub fn desktop_shortcut_supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux"))
}

/// Resolves the user's Desktop shortcut file path (`Qlen.lnk` on Windows, `Qlen.desktop` on Linux).
pub fn desktop_shortcut_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Com::CoTaskMemFree;
        use windows::Win32::UI::Shell::{
            FOLDERID_Desktop, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG,
        };

        let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KNOWN_FOLDER_FLAG(0), None) };
        if let Ok(pwstr) = raw {
            let desktop = unsafe { pwstr.to_string().ok() };
            unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
            if let Some(dir) = desktop {
                if !dir.is_empty() {
                    return Some(PathBuf::from(dir).join("Qlen.lnk"));
                }
            }
        }
        std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Desktop").join("Qlen.lnk"))
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(dir) = std::env::var_os("XDG_DESKTOP_DIR") {
            let p = PathBuf::from(dir);
            if p.is_dir() {
                return Some(p.join("Qlen.desktop"));
            }
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Desktop").join("Qlen.desktop"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

/// Returns `true` if Qlen's Desktop shortcut currently exists.
pub fn desktop_shortcut_exists() -> bool {
    desktop_shortcut_path().is_some_and(|p| p.exists())
}

#[cfg(target_os = "windows")]
fn resolve_permanent_windows_exe(current_exe: &Path) -> PathBuf {
    let lower = current_exe.to_string_lossy().to_ascii_lowercase();
    let in_ephemeral_dir = lower.contains("\\downloads\\") || lower.contains("\\temp\\");
    if in_ephemeral_dir {
        let stable_dir = qlen_core::default_local_data_dir();
        if std::fs::create_dir_all(&stable_dir).is_ok() {
            let stable_exe = stable_dir.join("Qlen.exe");
            if stable_exe != current_exe && std::fs::copy(current_exe, &stable_exe).is_ok() {
                return stable_exe;
            }
            if stable_exe.exists() {
                return stable_exe;
            }
        }
    }
    current_exe.to_path_buf()
}

#[cfg(target_os = "windows")]
pub(crate) fn create_windows_lnk(lnk_path: &Path, target_exe: &Path) -> Result<(), String> {
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let hr_init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let should_uninit = hr_init.is_ok();

    let result = (|| -> Result<(), String> {
        let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("CoCreateInstance(ShellLink) failed: {e}"))?;

        let target_w: Vec<u16> = target_exe
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let desc_w: Vec<u16> = "Qlen Screen & Game Recorder\0".encode_utf16().collect();
        let work_dir = target_exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_string_lossy();
        let work_w: Vec<u16> = work_dir.encode_utf16().chain(std::iter::once(0)).collect();
        let lnk_w: Vec<u16> = lnk_path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            link.SetPath(PCWSTR(target_w.as_ptr()))
                .map_err(|e| format!("IShellLinkW::SetPath failed: {e}"))?;
            link.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))
                .map_err(|e| format!("IShellLinkW::SetWorkingDirectory failed: {e}"))?;
            link.SetDescription(PCWSTR(desc_w.as_ptr()))
                .map_err(|e| format!("IShellLinkW::SetDescription failed: {e}"))?;
            link.SetIconLocation(PCWSTR(target_w.as_ptr()), 0)
                .map_err(|e| format!("IShellLinkW::SetIconLocation failed: {e}"))?;
            let persist: IPersistFile = link
                .cast()
                .map_err(|e| format!("QueryInterface(IPersistFile) failed: {e}"))?;
            persist
                .Save(PCWSTR(lnk_w.as_ptr()), true)
                .map_err(|e| format!("IPersistFile::Save failed: {e}"))?;
        }
        Ok(())
    })();

    if should_uninit {
        unsafe { CoUninitialize() };
    }
    result
}

/// Creates or removes the Qlen Desktop shortcut cleanly with zero console popups.
pub fn set_desktop_shortcut(enabled: bool) -> Result<Option<PathBuf>, String> {
    let Some(lnk_path) = desktop_shortcut_path() else {
        return Err("Desktop shortcut is not supported on this platform".to_string());
    };

    if !enabled {
        if lnk_path.exists() {
            std::fs::remove_file(&lnk_path)
                .map_err(|e| format!("Failed to remove Desktop shortcut: {e}"))?;
        }
        return Ok(None);
    }

    if let Some(parent) = lnk_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    #[cfg(target_os = "windows")]
    {
        let current = env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let target = resolve_permanent_windows_exe(&current);
        create_windows_lnk(&lnk_path, &target)?;
        Ok(Some(lnk_path))
    }
    #[cfg(target_os = "linux")]
    {
        let exec_path = env::var_os("APPIMAGE")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| env::current_exe().ok())
            .ok_or_else(|| "Unable to locate Qlen executable".to_string())?;
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=Qlen\nComment=Zero-copy screen and game recorder\nExec=\"{}\"\nIcon=com.qubitman.Qlen\nTerminal=false\nCategories=AudioVideo;Video;Recorder;\n",
            exec_path.display()
        );
        std::fs::write(&lnk_path, entry)
            .map_err(|e| format!("Failed writing Desktop entry: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&lnk_path, std::fs::Permissions::from_mode(0o755));
        }
        Ok(Some(lnk_path))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Err("Desktop shortcut is not supported on this platform".to_string())
    }
}

/// Starts the headless native tray daemon (`0.000%` idle CPU, `<10 MB` private RAM, zero WebView
/// initialization inside the daemon process).
pub fn run_daemon_serve(ui_strategy: UiLaunchStrategy, open_ui_on_launch: bool) -> ExitCode {
    let Some(_singleton) = SingleInstanceGuard::try_acquire() else {
        // Another Qlen daemon is already running: focus or open the UI window cleanly and exit.
        if !focus_existing_ui_window() {
            spawn_ui_on_demand(ui_strategy, false);
        }
        return ExitCode::SUCCESS;
    };

    if let Ok(exe) = env::current_exe() {
        cleanup_stale_old_binary(&exe);
    }

    let (default_clips_dir, config_path) = default_data_paths();
    let cfg = load_or_init_config(&config_path)
        .map(|o| o.into_config())
        .unwrap_or_default();
    let clips_dir = cfg.output_dir.clone().unwrap_or(default_clips_dir);
    sync_windows_autostart(cfg.launch_at_startup);

    let shared_cfg = Arc::new(Mutex::new(cfg.clone()));
    let runtime = Arc::new(DaemonRuntime::new_live(
        Arc::clone(&shared_cfg),
        clips_dir.clone(),
    ));

    // Startup crash recovery: repair ONLY unfinalized fragmented fMP4s (never touches normal MP4s).
    let repaired = runtime.repair_unfinalized_in_dir(&clips_dir);
    if repaired > 0 {
        info!(repaired, "Startup crash-recovery completed");
    }

    // Build cross-platform combat-modifier-tolerant hotkey registration plan (Lesson #18).
    let hotkey_plan = build_hotkey_plan(&cfg.hotkeys);
    info!(
        registrations = hotkey_plan.len(),
        "Prepared global hotkey plan"
    );

    let shared_token = generate_session_token();
    let _http_server = match LoopbackHttpServer::start_with_runtime(
        shared_token.clone(),
        clips_dir.clone(),
        config_path,
        Arc::clone(&shared_cfg),
        Arc::clone(&runtime),
    ) {
        Ok(h) => h,
        Err(err) => {
            show_daemon_fatal_error(
                "Qlen Startup Error",
                &format!("Failed to start local HTTP server: {err}"),
            );
            return ExitCode::FAILURE;
        }
    };

    let disc_path = default_ipc_discovery_path();
    let server = match IpcServer::bind_with_http(
        disc_path.clone(),
        Arc::clone(&runtime),
        _http_server.port,
        Some(shared_token),
    ) {
        Ok(s) => s,
        Err(err) => {
            show_daemon_fatal_error(
                "Qlen Startup Error",
                &format!("Failed to start local IPC server: {err}"),
            );
            return ExitCode::FAILURE;
        }
    };

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let (_tray, _hud, _hotkeys) = {
        use qlen_core::RecorderState;

        #[cfg(target_os = "linux")]
        use crate::hud::linux::FloatingHud;
        #[cfg(target_os = "macos")]
        use crate::hud::mac::FloatingHud;
        #[cfg(target_os = "windows")]
        use crate::hud::win::FloatingHud;
        use crate::hud::HudMode;
        use crate::icons::TrayVisualState;
        #[cfg(target_os = "linux")]
        use crate::tray::linux::NativeTray;
        #[cfg(target_os = "macos")]
        use crate::tray::mac::NativeTray;
        #[cfg(target_os = "windows")]
        use crate::tray::win::NativeTray;
        use crate::tray::TrayAction;

        let initial_visual = if cfg.instant_replay_enabled {
            TrayVisualState::Armed
        } else {
            TrayVisualState::Idle
        };
        let initial_label = if cfg.instant_replay_enabled {
            format!("Qlen  ·  Replay Armed ({}s)", cfg.replay_duration_secs)
        } else {
            "Qlen  ·  Idle".to_string()
        };

        let hud = Arc::new(FloatingHud::start());
        let rt_tray = Arc::clone(&runtime);
        let hud_tray = Arc::clone(&hud);
        let tray = Arc::new(NativeTray::start(
            initial_visual,
            initial_label,
            move |action| match action {
                TrayAction::SaveReplay => {
                    let resp = rt_tray.handle_command(IpcCommand::SaveClip {
                        duration_secs: None,
                        out_path: None,
                    });
                    if hud_tray.is_excluded_from_capture() {
                        if resp.ok {
                            hud_tray.set_mode(HudMode::SavedToast {
                                message: "Saved clip".into(),
                            });
                        } else {
                            warn!(error = %resp.message, "Tray SaveReplay failed");
                            hud_tray.set_mode(HudMode::SavedToast {
                                message: "Clip failed".into(),
                            });
                        }
                    }
                }
                TrayAction::ToggleRecord => {
                    let resp = rt_tray.handle_command(IpcCommand::RecordToggle { out_path: None });
                    if hud_tray.is_excluded_from_capture() {
                        if resp.ok && resp.message.contains("saved") {
                            hud_tray.set_mode(HudMode::SavedToast {
                                message: "Saved video".into(),
                            });
                        } else if !resp.ok {
                            warn!(error = %resp.message, "Tray ToggleRecord failed");
                            hud_tray.set_mode(HudMode::SavedToast {
                                message: "Record failed".into(),
                            });
                        }
                    }
                }
                TrayAction::DropBookmark => {
                    let resp = rt_tray.handle_command(IpcCommand::Mark { label: None });
                    if resp.ok && hud_tray.is_excluded_from_capture() {
                        hud_tray.set_mode(HudMode::SavedToast {
                            message: "Bookmark".into(),
                        });
                    }
                }
                TrayAction::OpenLibrary | TrayAction::OpenSettings => {
                    spawn_ui_on_demand(ui_strategy, matches!(action, TrayAction::OpenSettings));
                }
                TrayAction::Quit => {
                    let _ = rt_tray.handle_command(IpcCommand::Shutdown);
                }
            },
        ));

        // Wire LiveCaptureEngine state changes directly into Tray icon + HUD pill + live 1s timer!
        if let Some(eng) = runtime.engine() {
            let tray_sync = Arc::clone(&tray);
            let hud_sync = Arc::clone(&hud);
            let cfg_sync = Arc::clone(&shared_cfg);
            eng.set_state_listener(Arc::new(move |st| {
                let c = cfg_sync.lock().clone();
                match st.state {
                    RecorderState::Recording => {
                        let m = st.elapsed_secs / 60;
                        let s = st.elapsed_secs % 60;
                        tray_sync.set_state(
                            TrayVisualState::Recording,
                            format!("Qlen  ·  Recording {m:02}:{s:02}"),
                        );
                        if c.show_hud_pill && hud_sync.is_excluded_from_capture() {
                            hud_sync.set_mode(HudMode::Recording {
                                elapsed_secs: st.elapsed_secs,
                            });
                        } else {
                            hud_sync.set_mode(HudMode::Hidden);
                        }
                    }
                    RecorderState::Buffering | RecorderState::SavingReplay => {
                        tray_sync.set_state(
                            TrayVisualState::Armed,
                            format!("Qlen  ·  Replay Armed ({}s)", c.replay_duration_secs),
                        );
                        // Stay invisible on the desktop while merely armed (tray icon already shows Armed).
                        // The floating pill only appears while actively recording or as a 2s save toast.
                        hud_sync.set_mode(HudMode::Hidden);
                    }
                    RecorderState::Error => {
                        let detail = st.last_error.as_deref().unwrap_or("Capture error");
                        let short: String = detail.chars().take(72).collect();
                        tray_sync
                            .set_state(TrayVisualState::Idle, format!("Qlen  ·  Error: {short}"));
                        if hud_sync.is_excluded_from_capture() {
                            let toast_msg = if detail.to_ascii_lowercase().contains("disk")
                                || detail.to_ascii_lowercase().contains("space")
                            {
                                "Disk full"
                            } else {
                                "Record error"
                            };
                            hud_sync.set_mode(HudMode::SavedToast {
                                message: toast_msg.into(),
                            });
                        } else {
                            hud_sync.set_mode(HudMode::Hidden);
                        }
                    }
                    RecorderState::Idle | RecorderState::Stopping => {
                        tray_sync.set_state(TrayVisualState::Idle, "Qlen  ·  Idle".to_string());
                        hud_sync.set_mode(HudMode::Hidden);
                    }
                }
            }));
        }

        let rt_hk = Arc::clone(&runtime);
        let hud_hk = Arc::clone(&hud);
        let make_on_hotkey = move || {
            let rt_hk = Arc::clone(&rt_hk);
            let hud_hk = Arc::clone(&hud_hk);
            move |action: HotkeyAction| match action {
                HotkeyAction::SaveReplay => {
                    let resp = rt_hk.handle_command(IpcCommand::SaveClip {
                        duration_secs: None,
                        out_path: None,
                    });
                    if hud_hk.is_excluded_from_capture() {
                        if resp.ok {
                            hud_hk.set_mode(HudMode::SavedToast {
                                message: "Saved clip".into(),
                            });
                        } else {
                            warn!(error = %resp.message, "Hotkey SaveReplay failed");
                            hud_hk.set_mode(HudMode::SavedToast {
                                message: "Clip failed".into(),
                            });
                        }
                    }
                }
                HotkeyAction::ToggleRecord => {
                    let resp = rt_hk.handle_command(IpcCommand::RecordToggle { out_path: None });
                    if hud_hk.is_excluded_from_capture() {
                        if resp.ok && resp.message.contains("saved") {
                            hud_hk.set_mode(HudMode::SavedToast {
                                message: "Saved video".into(),
                            });
                        } else if !resp.ok {
                            warn!(error = %resp.message, "Hotkey ToggleRecord failed");
                            hud_hk.set_mode(HudMode::SavedToast {
                                message: "Record failed".into(),
                            });
                        }
                    }
                }
                HotkeyAction::AddBookmark => {
                    let resp = rt_hk.handle_command(IpcCommand::Mark { label: None });
                    if resp.ok && hud_hk.is_excluded_from_capture() {
                        hud_hk.set_mode(HudMode::SavedToast {
                            message: "Bookmark".into(),
                        });
                    }
                }
            }
        };

        #[cfg(target_os = "windows")]
        let hotkeys = Arc::new(Mutex::new(
            qlen_hotkey::win::WinHotkeyService::start(hotkey_plan, make_on_hotkey()).ok(),
        ));
        #[cfg(target_os = "macos")]
        let hotkeys = Arc::new(Mutex::new(
            qlen_hotkey::mac::MacHotkeyService::start(hotkey_plan, make_on_hotkey()).ok(),
        ));
        #[cfg(target_os = "linux")]
        let hotkeys = Arc::new(Mutex::new(
            qlen_hotkey::linux::LinuxHotkeyService::start(hotkey_plan, make_on_hotkey()).ok(),
        ));

        // Live hotkey reload hook: re-registers global hotkeys immediately when user rebinds in Settings.
        {
            let hotkeys_reload = Arc::clone(&hotkeys);
            runtime.set_hotkey_reload_hook(Arc::new(move |new_cfg: &AppConfig| {
                let new_plan = build_hotkey_plan(&new_cfg.hotkeys);
                let mut guard = hotkeys_reload.lock();
                // Drop old service first to unregister previous bindings cleanly.
                *guard = None;
                #[cfg(target_os = "windows")]
                {
                    *guard =
                        qlen_hotkey::win::WinHotkeyService::start(new_plan, make_on_hotkey()).ok();
                }
                #[cfg(target_os = "macos")]
                {
                    *guard =
                        qlen_hotkey::mac::MacHotkeyService::start(new_plan, make_on_hotkey()).ok();
                }
                #[cfg(target_os = "linux")]
                {
                    *guard =
                        qlen_hotkey::linux::LinuxHotkeyService::start(new_plan, make_on_hotkey())
                            .ok();
                }
                info!(
                    record = %new_cfg.hotkeys.toggle_record,
                    replay = %new_cfg.hotkeys.save_replay,
                    bookmark = %new_cfg.hotkeys.add_bookmark,
                    "Live-reloaded global hotkeys"
                );
            }));
        }

        (tray, hud, hotkeys)
    };

    // Auto-arm Instant Replay RAM ring asynchronously so IPC + loopback HTTP + UI respond in
    // <50 ms immediately on launch without blocking on GPU warmup.
    {
        let rt_arm = Arc::clone(&runtime);
        let _ = std::thread::Builder::new()
            .name("qlen-arm-startup".into())
            .spawn(move || {
                rt_arm.arm_if_enabled();
            });
    }

    // First-launch / manual launch clarity: open the clean UI window immediately unless started
    // with `--background` (e.g. OS login autostart).
    if open_ui_on_launch {
        spawn_ui_on_demand(ui_strategy, false);
    }

    info!(
        port = server.endpoint.port,
        http_port = _http_server.port,
        discovery = %disc_path.display(),
        "Qlen headless daemon listening on 127.0.0.1"
    );

    #[cfg(target_os = "macos")]
    {
        // On macOS, AppKit (NSStatusItem + capture-excluded NSWindow HUD + Carbon hotkeys)
        // must drive the main thread event loop; run blocking IPC server on a background thread
        // and stop the AppKit run loop cleanly on `IpcCommand::Shutdown`.
        let ipc_join = std::thread::Builder::new()
            .name("qlen-ipc-server".into())
            .spawn(move || {
                let res = server.run_until_shutdown();
                crate::tray::mac::NativeTray::stop_event_loop();
                res
            })
            .ok();

        crate::tray::mac::NativeTray::run_event_loop();

        if let Some(j) = ipc_join {
            if let Ok(Err(err)) = j.join() {
                eprintln!("IPC server terminated with error: {err}");
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Err(err) = server.run_until_shutdown() {
            eprintln!("IPC server terminated with error: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }
}

pub fn spawn_ui_on_demand(strategy: UiLaunchStrategy, open_settings: bool) {
    if focus_existing_ui_window() {
        return;
    }
    let Ok(exe) = env::current_exe() else {
        return;
    };

    let (target_exe, flag) = match strategy {
        UiLaunchStrategy::SelfExeFlag => (exe, if open_settings { "--settings" } else { "--ui" }),
        UiLaunchStrategy::SiblingShellBinary => {
            let bin_name = if cfg!(target_os = "windows") {
                "qlen-ui-shell.exe"
            } else {
                "qlen-ui-shell"
            };
            (
                exe.with_file_name(bin_name),
                if open_settings { "--settings" } else { "" },
            )
        }
    };

    let mut cmd = Command::new(&target_exe);
    if !flag.is_empty() {
        cmd.arg(flag);
    }
    if let Err(err) = cmd.spawn() {
        warn!(path = %target_exe.display(), error = %err, "Failed to spawn on-demand Qlen UI");
    }
}

pub fn run_daemon_status_summary() -> ExitCode {
    let cfg = AppConfig::default();
    info!(
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        codec = cfg.video_codec.as_str(),
        instant_replay = cfg.instant_replay_enabled,
        "Qlen daemon ready"
    );
    ExitCode::SUCCESS
}

/// Executes first-class Qlen CLI subcommands (`probe`, `status`, `record`, `clip`, `mark`,
/// `export`, `repair`, `selftest`, `update`, `shutdown`, `--version`, `help`).
pub fn run_cli_command(args: &[String]) -> ExitCode {
    let cmd = args.first().map(String::as_str).unwrap_or("help");

    match cmd {
        "probe" => run_probe(),
        "status" => run_ipc(IpcCommand::Status),
        "record" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("toggle");
            match sub {
                "start" => {
                    let out_path = args.get(2).map(PathBuf::from);
                    run_ipc(IpcCommand::RecordStart { out_path })
                }
                "stop" => run_ipc(IpcCommand::RecordStop),
                "toggle" => {
                    let out_path = args.get(2).map(PathBuf::from);
                    run_ipc(IpcCommand::RecordToggle { out_path })
                }
                other => {
                    eprintln!("Unknown record action: {other} (expected start|stop|toggle)");
                    ExitCode::FAILURE
                }
            }
        }
        "clip" => {
            let mut duration_secs = None;
            let mut out_path = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--secs" if i + 1 < args.len() => {
                        duration_secs = args[i + 1].parse::<u32>().ok();
                        i += 2;
                    }
                    "--out" if i + 1 < args.len() => {
                        out_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            run_ipc(IpcCommand::SaveClip {
                duration_secs,
                out_path,
            })
        }
        "mark" => {
            let label = if args.len() > 1 {
                Some(args[1..].join(" "))
            } else {
                None
            };
            run_ipc(IpcCommand::Mark { label })
        }
        "export" => cmd_export(&args[1..]),
        "repair" => cmd_repair(&args[1..]),
        "selftest" => {
            if args.iter().any(|a| a == "--live") {
                run_selftest_live(&args[1..])
            } else {
                run_selftest_core()
            }
        }
        "update" => cmd_update(&args[1..]),
        "shutdown" => run_ipc(IpcCommand::Shutdown),
        "--version" | "-V" | "version" => {
            println!("Qlen {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        "--help" | "-h" | "help" => {
            print_cli_help();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown command: {other}. Run `Qlen help` for usage.");
            ExitCode::FAILURE
        }
    }
}

fn print_cli_help() {
    println!(
        "Qlen {} - Ultra-lightweight zero-copy screen & game recorder",
        env!("CARGO_PKG_VERSION")
    );
    println!("Usage:");
    println!("  Qlen [--background]                      Start tray daemon (opens UI unless --background)");
    println!("  Qlen --ui | --settings                   Open on-demand native UI window (exits to 0 MB on close)");
    println!("  Qlen probe                               List monitors, isolated windows, audio, and GPU encoders");
    println!("  Qlen status                              Query running Qlen daemon state over loopback IPC");
    println!(
        "  Qlen record <start|stop|toggle> [out]    Start, stop, or toggle continuous recording"
    );
    println!(
        "  Qlen clip [--secs N] [--out clip.mp4]    Save instant replay clip from RAM ring buffer"
    );
    println!("  Qlen mark [label]                        Drop an Alt+M timeline marker");
    println!("  Qlen export <file.mp4> [--preset discord10|discord50|discord500|original|youtube] [--secs N] [--height H]");
    println!("  Qlen repair <file.mp4>                   Repair an unfinalized fMP4 in place");
    println!("  Qlen update [--check|--apply]            Check or apply SHA-256 verified GitHub Release update");
    println!("  Qlen selftest [--live] [--secs N]        Run core or live GPU zero-copy selftest");
}

fn run_ipc(command: IpcCommand) -> ExitCode {
    let disc = default_ipc_discovery_path();
    match send_ipc_command(&disc, command) {
        Ok(resp) => {
            if let Ok(pretty) = serde_json::to_string_pretty(&resp) {
                println!("{pretty}");
            }
            if resp.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

pub fn cmd_repair(args: &[String]) -> ExitCode {
    let Some(path_str) = args.first() else {
        eprintln!("Usage: Qlen repair <file.mp4>");
        return ExitCode::FAILURE;
    };
    let path = PathBuf::from(path_str);
    match repair_fmp4_in_place(&path) {
        Ok(rep) => {
            println!(
                "OK {}: modified={}, fragments={}, truncated_bytes={}, duration_ms={}",
                path.display(),
                rep.was_modified,
                rep.valid_fragments,
                rep.truncated_bytes,
                rep.duration_ms
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Repair failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_update(args: &[String]) -> ExitCode {
    let apply = args.iter().any(|a| a == "--apply");
    if apply {
        let Ok(exe) = env::current_exe() else {
            eprintln!("Cannot determine current executable path");
            return ExitCode::FAILURE;
        };
        // If a tray daemon is running, shut it down cleanly first and pass ITS PID to `--wait-pid`
        // so the newly launched binary never races on `.old` deletion or global hotkey binding.
        let disc = default_ipc_discovery_path();
        let mut wait_pid = std::process::id();
        if let Ok(raw) = std::fs::read_to_string(&disc) {
            if let Ok(info) = serde_json::from_str::<crate::ipc::DaemonEndpointInfo>(&raw) {
                if info.pid != 0 && info.pid != std::process::id() {
                    if let Ok(resp) = send_ipc_command(&disc, IpcCommand::Shutdown) {
                        if resp.ok {
                            wait_pid = info.pid;
                            wait_for_pid_exit(info.pid);
                        }
                    }
                }
            }
        }
        let pid_str = wait_pid.to_string();
        match download_verify_and_apply_update(
            DEFAULT_GITHUB_REPO,
            env!("CARGO_PKG_VERSION"),
            &exe,
            &["--wait-pid", pid_str.as_str()],
        ) {
            Ok(report) => {
                if let Ok(pretty) = serde_json::to_string_pretty(&report) {
                    println!("{pretty}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Update failed: {err}");
                ExitCode::FAILURE
            }
        }
    } else {
        match check_github_release(DEFAULT_GITHUB_REPO, env!("CARGO_PKG_VERSION")) {
            Ok(report) => {
                if let Ok(pretty) = serde_json::to_string_pretty(&report) {
                    println!("{pretty}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Update check failed: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

fn cmd_export(args: &[String]) -> ExitCode {
    let Some(file_str) = args.first() else {
        eprintln!("Usage: Qlen export <file.mp4> [--preset discord10|discord50|discord500|original|youtube] [--secs N] [--height H]");
        return ExitCode::FAILURE;
    };
    let path = PathBuf::from(file_str);
    let source_bytes = match std::fs::metadata(&path) {
        Ok(m) => m.len(),
        Err(err) => {
            eprintln!("Cannot read {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    };

    let mut preset = ExportPreset::Discord10Mb;
    let mut duration_secs = 30.0f64;
    let mut height = 1080u32;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--preset" if i + 1 < args.len() => {
                preset = match args[i + 1].to_ascii_lowercase().as_str() {
                    "discord50" => ExportPreset::Discord50Mb,
                    "discord500" => ExportPreset::Discord500Mb,
                    "original" => ExportPreset::Original,
                    "youtube" => ExportPreset::YouTube,
                    _ => ExportPreset::Discord10Mb,
                };
                i += 2;
            }
            "--secs" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<f64>() {
                    duration_secs = v;
                }
                i += 2;
            }
            "--height" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<u32>() {
                    height = v;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }

    match plan_export(preset, source_bytes, duration_secs, height) {
        Ok(ExportPlan::LosslessStreamCopy) => {
            println!("Export plan ({preset:?}): lossless stream copy (0 quality loss)");
            ExitCode::SUCCESS
        }
        Ok(ExportPlan::HardwareTranscode {
            video_bitrate_kbps,
            audio_bitrate_kbps,
            target_height,
        }) => {
            println!(
                "Export plan ({preset:?}): hardware transcode video={} kbps, audio={} kbps, target_height={:?}",
                video_bitrate_kbps, audio_bitrate_kbps, target_height
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Export planning failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn desktop_shortcut_path_matches_platform() {
        let p = desktop_shortcut_path();
        if desktop_shortcut_supported() {
            assert!(p.is_some());
        } else {
            assert!(p.is_none());
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_lnk_creation_writes_valid_shell_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lnk = dir.path().join("Qlen.lnk");
        let exe = env::current_exe().expect("current_exe");
        create_windows_lnk(&lnk, &exe).expect("create_windows_lnk");
        let bytes = std::fs::read(&lnk).expect("read lnk");
        assert!(bytes.len() > 76, "lnk file too small");
        // Windows Shell Link (.lnk) HeaderSize magic = 0x0000004C
        assert_eq!(&bytes[0..4], &[0x4C, 0x00, 0x00, 0x00]);
    }
}
