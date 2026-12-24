use std::env;
#[cfg(not(target_os = "macos"))]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use qlen_core::{
    check_github_release, cleanup_stale_old_binary, default_clips_dir, default_config_path,
    download_verify_and_apply_update, load_or_init_config, repair_fmp4_in_place, RecorderState,
    DEFAULT_GITHUB_REPO,
};
use qlen_export::{execute_share, ExportJob, ShareRequest, ShareTarget};
#[cfg(target_os = "linux")]
use qlen_hotkey::linux::LinuxHotkeyService as HotkeyService;
#[cfg(target_os = "macos")]
use qlen_hotkey::mac::MacHotkeyService as HotkeyService;
#[cfg(target_os = "windows")]
use qlen_hotkey::win::WinHotkeyService as HotkeyService;
use qlen_hotkey::{
    plan_combat_tolerant_registrations, HotkeyAction, KeyCombo, PlannedRegistration,
};
use tracing::{info, warn};

use crate::http::LoopbackHttpServer;
#[cfg(target_os = "linux")]
use crate::hud::linux::FloatingHud;
#[cfg(target_os = "macos")]
use crate::hud::mac::FloatingHud;
#[cfg(target_os = "windows")]
use crate::hud::win::FloatingHud;
use crate::hud::HudMode;
use crate::ipc::{
    default_ipc_discovery_path, generate_session_token, send_ipc_command, DaemonRuntime,
    IpcCommand, IpcServer,
};
use crate::selftest::{run_probe, run_selftest_core, run_selftest_live};

/// How much of the bookmark hotkey to claim. Alt+M is a common shortcut in other programs, so it is
/// only taken while it can do something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BookmarkKeys {
    None,
    /// Replay is armed: just the hotkey itself.
    HotkeyOnly,
    /// Recording: also with Shift or Ctrl held, as in a fight.
    WithVariants,
}

impl BookmarkKeys {
    fn for_state(state: RecorderState) -> Self {
        match state {
            // Setting shortcuts up again can open a permission dialog there.
            _ if cfg!(target_os = "linux") => Self::WithVariants,
            RecorderState::Recording => Self::WithVariants,
            RecorderState::Buffering => Self::HotkeyOnly,
            RecorderState::Idle | RecorderState::Error => Self::None,
        }
    }
}

fn build_hotkey_plan(
    hk: &qlen_core::HotkeyConfig,
    bookmark: BookmarkKeys,
) -> Vec<PlannedRegistration> {
    let mut bindings = Vec::new();
    for (action, spec) in [
        (HotkeyAction::SaveReplay, &hk.save_replay),
        (HotkeyAction::ToggleRecord, &hk.toggle_record),
        (HotkeyAction::AddBookmark, &hk.add_bookmark),
    ] {
        match KeyCombo::parse(spec) {
            Ok(combo) => bindings.push((action, combo)),
            Err(err) => warn!(?action, error = %err, "Hotkey ignored"),
        }
    }
    let mut plan = plan_combat_tolerant_registrations(&bindings, hk.combat_modifier_tolerance);
    plan.retain(|r| {
        r.action != HotkeyAction::AddBookmark
            || match bookmark {
                BookmarkKeys::None => false,
                BookmarkKeys::HotkeyOnly => r.is_primary,
                BookmarkKeys::WithVariants => true,
            }
    });
    plan
}

/// Owns the registered global hotkeys and registers them again when settings or the recorder
/// state change.
struct HotkeyManager {
    service: Mutex<Option<HotkeyService>>,
    runtime: Arc<DaemonRuntime>,
    on_action: Arc<dyn Fn(HotkeyAction) + Send + Sync>,
    bookmark: Mutex<BookmarkKeys>,
    paused: AtomicBool,
    pause_count: AtomicU32,
}

impl HotkeyManager {
    fn new(
        runtime: Arc<DaemonRuntime>,
        on_action: impl Fn(HotkeyAction) + Send + Sync + 'static,
    ) -> Self {
        Self {
            service: Mutex::new(None),
            runtime,
            on_action: Arc::new(on_action),
            bookmark: Mutex::new(BookmarkKeys::for_state(RecorderState::Idle)),
            paused: AtomicBool::new(false),
            pause_count: AtomicU32::new(0),
        }
    }

    fn register(&self) {
        let mut service = self.service.lock();
        // The old hotkeys have to go first, or the new ones clash with them.
        *service = None;
        if self.paused.load(Ordering::SeqCst) {
            return;
        }
        let hotkeys = self.runtime.config.lock().hotkeys.clone();
        let plan = build_hotkey_plan(&hotkeys, *self.bookmark.lock());
        let on_action = Arc::clone(&self.on_action);
        *service = HotkeyService::start(plan, move |action| on_action(action)).ok();
        #[cfg(target_os = "windows")]
        {
            crate::tray::win::set_menu_hotkeys(hotkeys);
            *self.runtime.hotkey_conflicts.lock() = service
                .as_ref()
                .map(|s| s.conflicts().to_vec())
                .unwrap_or_default();
        }
    }

    fn set_paused(self: &Arc<Self>, paused: bool) {
        let count = self.pause_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.paused.store(paused, Ordering::SeqCst);
        self.register();
        if paused {
            // In case the window that asked for it is closed before it asks for them back.
            let me = Arc::clone(self);
            std::thread::spawn(move || {
                std::thread::sleep(HOTKEY_PAUSE_LIMIT);
                if me.pause_count.load(Ordering::SeqCst) == count {
                    me.set_paused(false);
                }
            });
        }
    }

    /// Called from the capture thread, so the work happens on another one.
    fn follow_state(self: &Arc<Self>, state: RecorderState) {
        let wanted = BookmarkKeys::for_state(state);
        if std::mem::replace(&mut *self.bookmark.lock(), wanted) != wanted {
            let me = Arc::clone(self);
            std::thread::spawn(move || me.register());
        }
    }
}

/// A little longer than the settings window waits for a key.
const HOTKEY_PAUSE_LIMIT: Duration = Duration::from_secs(12);

/// Does what a hotkey or a tray menu item asks for, and says on screen how it went.
fn run_user_action(runtime: &DaemonRuntime, hud: &FloatingHud, action: HotkeyAction) {
    let (command, done, failed) = match action {
        HotkeyAction::SaveReplay => (
            IpcCommand::SaveClip {
                duration_secs: None,
                out_path: None,
            },
            "Saved clip",
            "Clip failed",
        ),
        HotkeyAction::ToggleRecord => (
            IpcCommand::RecordToggle { out_path: None },
            "Saved video",
            "Recording failed",
        ),
        HotkeyAction::AddBookmark => (
            IpcCommand::Mark { label: None },
            "Bookmark",
            "Bookmark failed",
        ),
    };
    let resp = runtime.handle_command(command);
    if !resp.ok {
        warn!(?action, error = %resp.message, "Action failed");
        show_error_toast(hud, &format!("{failed}: {}", resp.message));
    } else if hud.is_excluded_from_capture()
        && (action != HotkeyAction::ToggleRecord || resp.message.contains("saved"))
    {
        // Never put "Saved" into a recording. Starting one shows the timer instead.
        hud.set_mode(HudMode::SavedToast {
            message: done.into(),
        });
    }
}

/// Errors are shown even where Windows cannot keep them out of a recording. A recording that
/// silently does not exist is worse.
fn show_error_toast(hud: &FloatingHud, text: &str) {
    hud.set_mode(HudMode::SavedToast {
        message: short_text(text, 64),
    });
}

/// The first `max` characters, cut at the end of a word.
fn short_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max).collect();
    let end = head.rfind(' ').unwrap_or(head.len());
    format!("{}...", &head[..end])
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

/// Waits up to 15 seconds for `old_pid` to terminate after an atomic self-update before deleting
/// `.old` or acquiring global hotkeys / single-instance mutex. A long recording may still have to
/// be finished, and giving up too early would leave no Qlen running.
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
                let _ = WaitForSingleObject(handle, 15_000);
                let _ = CloseHandle(handle);
            }
        }
    }
    #[cfg(unix)]
    {
        let deadline = Instant::now() + Duration::from_secs(15);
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

/// The open Qlen window, if there is one.
#[cfg(target_os = "windows")]
fn existing_ui_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};

    let raw = std::fs::read_to_string(ui_hwnd_file_path()).ok()?;
    let (pid, hwnd) = raw.trim().split_once(':')?;
    let (pid, hwnd) = (pid.parse::<u32>().ok()?, hwnd.parse::<usize>().ok()?);
    let hwnd = HWND(hwnd as *mut core::ffi::c_void);
    let mut actual_pid = 0u32;
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        GetWindowThreadProcessId(hwnd, Some(&mut actual_pid));
    }
    (actual_pid == pid).then_some(hwnd)
}

/// Returns `true` if a Qlen window is open, and brings it to the front. On macOS and Linux only the
/// window can do that itself, once it reads `show_view`.
pub fn focus_existing_ui_window() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        if let Some(hwnd) = existing_ui_window() {
            unsafe {
                // Only for a minimized window: it would shrink a maximized one.
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
            }
            return true;
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        UiSingleInstanceGuard::try_acquire().is_none()
    }
}

/// Closes the open Qlen window and returns `true` if there was one. A window only works with the
/// daemon that opened it: after an update or a restart, every button in it would fail.
fn close_ui_window() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
        };
        if let Some(hwnd) = existing_ui_window() {
            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            // Only one window process may run, so the next one has to wait for this one.
            wait_for_pid_exit(pid);
            return true;
        }
    }
    false
}

/// Lets the user choose a folder in the normal Windows dialog. `None` if cancelled.
pub fn pick_folder(start_in: &std::path::Path) -> Result<Option<PathBuf>, String> {
    #[cfg(target_os = "windows")]
    {
        static OPEN: Mutex<()> = Mutex::new(());
        let Some(_only_one) = OPEN.try_lock() else {
            return Err("The folder dialog is already open.".to_string());
        };
        use windows::core::HSTRING;
        use windows::Win32::Foundation::ERROR_CANCELLED;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::{
            FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
            FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
        };

        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        let picked = (|| unsafe {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            if let Ok(item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(start_in), None)
            {
                let _ = dialog.SetFolder(&item);
            }
            match dialog.Show(existing_ui_window()) {
                Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
                other => other?,
            }
            let raw = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = raw.to_string();
            CoTaskMemFree(Some(raw.0.cast()));
            Ok(path.ok().map(PathBuf::from))
        })()
        .map_err(|e: windows::core::Error| format!("Cannot open the folder dialog: {e}"));
        if initialized {
            unsafe { CoUninitialize() };
        }
        picked
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = start_in;
        Err("Type the folder path instead.".to_string())
    }
}

/// Starts Qlen when the user signs in: a value in the `Run` key on Windows, a file in
/// `~/.config/autostart` on Linux. The settings page hides this on macOS.
pub fn sync_autostart(enabled: bool) {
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
    #[cfg(target_os = "linux")]
    {
        let Some(path) = xdg_dir("XDG_CONFIG_HOME", ".config") else {
            return;
        };
        let path = path.join("autostart").join(DESKTOP_ENTRY);
        if !enabled {
            let _ = std::fs::remove_file(path);
        } else if let Err(err) = write_desktop_entry(&path, " --background") {
            warn!(error = %err, "Cannot start Qlen at sign-in");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = enabled;
    }
}

#[cfg(target_os = "linux")]
const DESKTOP_ENTRY: &str = "com.qubitman.Qlen.desktop";

/// A folder of the user, from its variable or its usual place in the home folder.
#[cfg(target_os = "linux")]
fn xdg_dir(variable: &str, usual: &str) -> Option<PathBuf> {
    let set = env::var_os(variable).map(PathBuf::from);
    set.filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(usual)))
}

#[cfg(target_os = "linux")]
fn write_desktop_entry(path: &Path, args: &str) -> Result<(), String> {
    // An AppImage runs from a temporary folder. This is the file that the user started.
    let exe = env::var_os("APPIMAGE")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::current_exe().ok())
        .ok_or("Cannot find the Qlen program file")?;
    let write = || {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
        std::fs::write(path, desktop_entry(&exe.to_string_lossy(), args))
    };
    write().map_err(|e: std::io::Error| format!("Cannot write {}: {e}", path.display()))
}

/// The entry of the packages, but with the place where this Qlen is.
#[cfg(target_os = "linux")]
fn desktop_entry(exe: &str, args: &str) -> String {
    let mut quoted = String::new();
    for c in exe.chars() {
        match c {
            '%' => quoted.push('%'),
            '\\' => quoted.push_str("\\\\\\"),
            '"' | '`' | '$' => quoted.push_str("\\\\"),
            _ => {}
        }
        quoted.push(c);
    }
    include_str!("../../../packaging/linux/com.qubitman.Qlen.desktop")
        .replace("Exec=Qlen\n", &format!("Exec=\"{quoted}\"{args}\n"))
        .replace("Exec=Qlen ", &format!("Exec=\"{quoted}\" "))
}

/// Whether the current OS supports a Desktop shortcut toggle inside Qlen.
pub fn desktop_shortcut_supported() -> bool {
    cfg!(any(target_os = "windows", target_os = "linux"))
}

/// The shortcut on the Desktop on Windows, the entry in the app menu on Linux.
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
        let data = xdg_dir("XDG_DATA_HOME", ".local/share")?;
        Some(data.join("applications").join(DESKTOP_ENTRY))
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

/// Whether to offer the Desktop shortcut: not if there is one, or if Qlen itself lies there.
pub fn wants_desktop_shortcut() -> bool {
    let Some(path) = desktop_shortcut_path() else {
        return false;
    };
    let on_desktop = env::current_exe().is_ok_and(|exe| path.parent() == exe.parent());
    !on_desktop && !path.exists()
}

/// People empty these folders, so a shortcut must not point there.
#[cfg(target_os = "windows")]
fn is_in_temporary_folder(exe: &Path) -> bool {
    let lower = exe.to_string_lossy().to_ascii_lowercase();
    lower.contains("\\downloads\\") || lower.contains("\\temp\\")
}

/// For a `Qlen.exe` that was opened from Downloads while Qlen is installed: replaces the installed
/// one if this one was downloaded later, and starts it. `false` if this process has to go on.
#[cfg(target_os = "windows")]
pub fn hand_over_to_installed() -> bool {
    let Ok(exe) = env::current_exe() else {
        return false;
    };
    let installed = qlen_core::default_local_data_dir().join("Qlen.exe");
    if !is_in_temporary_folder(&exe) || exe == installed || !installed.exists() {
        return false;
    }
    if is_later(&exe, &installed) && !(stop_running_qlen() && replace_file(&exe, &installed)) {
        return false;
    }
    Command::new(&installed).spawn().is_ok()
}

#[cfg(target_os = "windows")]
fn is_later(new: &Path, old: &Path) -> bool {
    let changed = |file: &Path| std::fs::metadata(file).and_then(|f| f.modified()).ok();
    changed(new) > changed(old)
}

/// `false` if Qlen records right now.
#[cfg(target_os = "windows")]
fn stop_running_qlen() -> bool {
    let discovery = default_ipc_discovery_path();
    let status = send_ipc_command(&discovery, IpcCommand::Status);
    if let Some(status) = status.ok().and_then(|answer| answer.data) {
        if status["state"] == "recording" {
            return false;
        }
        let _ = send_ipc_command(&discovery, IpcCommand::Shutdown);
        wait_for_pid_exit(status["pid"].as_u64().unwrap_or(0) as u32);
    }
    true
}

/// The old file stays whole if this fails, for example on a full disk.
#[cfg(target_os = "windows")]
fn replace_file(new: &Path, old: &Path) -> bool {
    let copy = old.with_extension("exe.new");
    let mut replaced = false;
    if std::fs::copy(new, &copy).is_ok() {
        // A program that just ended, or a virus scanner, can hold the old file for a moment.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !replaced && Instant::now() < deadline {
            replaced = std::fs::rename(&copy, old).is_ok();
            if !replaced {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    if !replaced {
        let _ = std::fs::remove_file(&copy);
    }
    replaced
}

#[cfg(target_os = "windows")]
fn resolve_permanent_windows_exe(current_exe: &Path) -> PathBuf {
    if is_in_temporary_folder(current_exe) {
        let stable_dir = qlen_core::default_local_data_dir();
        if std::fs::create_dir_all(&stable_dir).is_ok() {
            let stable_exe = stable_dir.join("Qlen.exe");
            // A copy keeps the time of the last change.
            let version = |exe: &Path| {
                let file = std::fs::metadata(exe).ok()?;
                Some((file.len(), file.modified().ok()?))
            };
            if stable_exe != current_exe
                && version(&stable_exe) != version(current_exe)
                && std::fs::copy(current_exe, &stable_exe).is_ok()
            {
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
        if let Some(data) = xdg_dir("XDG_DATA_HOME", ".local/share") {
            let icons = data.join("icons/hicolor/256x256/apps");
            let _ = std::fs::create_dir_all(&icons);
            let _ = std::fs::write(
                icons.join("com.qubitman.Qlen.png"),
                include_bytes!("../../../assets/icons/png/qlen-256.png"),
            );
        }
        write_desktop_entry(&lnk_path, "")?;
        Ok(Some(lnk_path))
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Err("Desktop shortcut is not supported on this platform".to_string())
    }
}

/// Starts the headless native tray daemon (`0.000%` idle CPU, `<10 MB` private RAM, zero WebView
/// initialization inside the daemon process).
pub fn run_daemon_serve(open_ui_on_launch: bool) -> ExitCode {
    let Some(_singleton) = SingleInstanceGuard::try_acquire() else {
        // Another Qlen daemon is already running: focus or open the UI window cleanly and exit.
        if !focus_existing_ui_window() {
            spawn_ui_on_demand(false);
        } else if cfg!(not(target_os = "windows")) {
            show_in_open_window(false);
        }
        return ExitCode::SUCCESS;
    };

    // Left over from a daemon that was updated or crashed. It is replaced by a working one below.
    let open_ui_on_launch = close_ui_window() || open_ui_on_launch;

    if let Ok(exe) = env::current_exe() {
        cleanup_stale_old_binary(&exe);
    }

    let (default_clips_dir, config_path) = default_data_paths();
    let cfg = load_or_init_config(&config_path)
        .map(|o| o.into_config())
        .unwrap_or_default();
    sync_autostart(cfg.launch_at_startup);
    // A newer AppImage is another file.
    #[cfg(target_os = "linux")]
    if desktop_shortcut_exists() {
        let _ = set_desktop_shortcut(true);
    }

    let shared_cfg = Arc::new(Mutex::new(cfg.clone()));
    let runtime = Arc::new(DaemonRuntime::new(
        Arc::clone(&shared_cfg),
        default_clips_dir,
    ));

    // Startup crash recovery: repair ONLY unfinalized fragmented fMP4s (never touches normal MP4s).
    let repaired = runtime.repair_unfinalized_in_dir(&runtime.current_clips_dir());
    if repaired > 0 {
        info!(repaired, "Startup crash-recovery completed");
    }

    let shared_token = generate_session_token();
    let _http_server = match LoopbackHttpServer::start_with_runtime(
        shared_token.clone(),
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
                    run_user_action(&rt_tray, &hud_tray, HotkeyAction::SaveReplay);
                }
                TrayAction::ToggleRecord => {
                    run_user_action(&rt_tray, &hud_tray, HotkeyAction::ToggleRecord);
                }
                TrayAction::DropBookmark => {
                    run_user_action(&rt_tray, &hud_tray, HotkeyAction::AddBookmark);
                }
                TrayAction::OpenLibrary => show_ui(&rt_tray, "library"),
                TrayAction::OpenSettings => show_ui(&rt_tray, "settings"),
                TrayAction::Quit => {
                    let _ = rt_tray.handle_command(IpcCommand::Shutdown);
                }
            },
        ));

        let hotkeys = {
            let (rt, hud) = (Arc::clone(&runtime), Arc::clone(&hud));
            Arc::new(HotkeyManager::new(Arc::clone(&runtime), move |action| {
                run_user_action(&rt, &hud, action);
            }))
        };
        hotkeys.register();
        {
            let hotkeys = Arc::clone(&hotkeys);
            runtime.set_hotkey_reload_hook(Arc::new(move |paused| hotkeys.set_paused(paused)));
        }

        // Wire LiveCaptureEngine state changes directly into Tray icon + HUD pill + live 1s timer!
        {
            let tray_sync = Arc::clone(&tray);
            let hud_sync = Arc::clone(&hud);
            let cfg_sync = Arc::clone(&shared_cfg);
            let hotkeys_sync = Arc::clone(&hotkeys);
            let last_problem = Mutex::new(None::<String>);
            let follow = Arc::new(move |st: crate::engine::LiveEngineStatus| {
                let c = cfg_sync.lock().clone();
                hotkeys_sync.follow_state(st.state);
                // Each problem is announced once.
                let problem = st.last_error.clone();
                let is_news = {
                    let mut last = last_problem.lock();
                    let is_news = problem.is_some() && *last != problem;
                    *last = problem.clone();
                    is_news
                };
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
                    RecorderState::Buffering => {
                        tray_sync.set_state(
                            TrayVisualState::Armed,
                            format!("Qlen  ·  Replay Armed ({}s)", c.replay_duration_secs),
                        );
                        // Stay invisible on the desktop while merely armed (tray icon already shows Armed).
                        // The floating pill only appears while actively recording or as a 2s save toast.
                        hud_sync.set_mode(HudMode::Hidden);
                    }
                    RecorderState::Idle | RecorderState::Error => {
                        let label = problem.as_deref().map_or_else(
                            || "Qlen  ·  Idle".to_string(),
                            |p| format!("Qlen  ·  {}", short_text(p, 100)),
                        );
                        tray_sync.set_state(TrayVisualState::Idle, label);
                        hud_sync.set_mode(HudMode::Hidden);
                    }
                }
                if let (true, Some(problem)) = (is_news, &problem) {
                    let is_wait = st.state == RecorderState::Idle;
                    let prefix = if is_wait { "" } else { "Error: " };
                    show_error_toast(&hud_sync, &format!("{prefix}{problem}"));
                }
            });
            runtime.engine().set_state_listener(follow);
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
        spawn_ui_on_demand(false);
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
        let served = server.run_until_shutdown();
        close_ui_window();
        if let Err(err) = served {
            eprintln!("IPC server terminated with error: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }
}

/// Shows a page in the open window, or opens one.
fn show_ui(runtime: &DaemonRuntime, view: &'static str) {
    if focus_existing_ui_window() {
        *runtime.show_view.lock() = Some(view);
    } else {
        spawn_ui_on_demand(view == "settings");
    }
}

/// The same from another process, through the daemon.
pub fn show_in_open_window(settings: bool) {
    let command = IpcCommand::ShowWindow { settings };
    if let Err(err) = send_ipc_command(&default_ipc_discovery_path(), command) {
        warn!(error = %err, "Could not reach the open Qlen window");
    }
}

fn spawn_ui_on_demand(open_settings: bool) {
    if focus_existing_ui_window() {
        return;
    }
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let flag = if open_settings { "--settings" } else { "--ui" };
    if let Err(err) = Command::new(&exe).arg(flag).spawn() {
        warn!(path = %exe.display(), error = %err, "Failed to open the Qlen window");
    }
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
        "Qlen {} - Screen and game recorder",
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
    println!("  Qlen export <file.mp4> [--preset discord10|discord50|vertical|gif]");
    println!("  Qlen repair <file.mp4>                   Repair an unfinalized fMP4 in place");
    println!("  Qlen update [--check|--apply]            Check or apply SHA-256 verified GitHub Release update");
    println!("  Qlen selftest [--live] [--secs N]        Check the core, or a live recording");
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
        // A Qlen that runs already holds the hotkeys and the old file, so it has to end first.
        let disc = default_ipc_discovery_path();
        if let Ok(raw) = std::fs::read_to_string(&disc) {
            if let Ok(info) = serde_json::from_str::<crate::ipc::DaemonEndpointInfo>(&raw) {
                if info.pid != 0 && info.pid != std::process::id() {
                    if let Ok(resp) = send_ipc_command(&disc, IpcCommand::Shutdown) {
                        if resp.ok {
                            wait_for_pid_exit(info.pid);
                        }
                    }
                }
            }
        }
        // The new Qlen deletes the old file. Windows allows that once this process is gone.
        let pid_str = std::process::id().to_string();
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
    let target = match (args.get(1).map(String::as_str), args.get(2)) {
        (None, _) => Some(ShareTarget::Discord10Mb),
        (Some("--preset"), Some(name)) => match name.as_str() {
            "discord10" => Some(ShareTarget::Discord10Mb),
            "discord50" => Some(ShareTarget::Discord50Mb),
            "vertical" => Some(ShareTarget::Vertical916),
            "gif" => Some(ShareTarget::GifLoop),
            _ => None,
        },
        _ => None,
    };
    let (Some(file), Some(target)) = (args.first(), target) else {
        eprintln!("Usage: Qlen export <file.mp4> [--preset discord10|discord50|vertical|gif]");
        return ExitCode::FAILURE;
    };
    let request = ShareRequest {
        input_path: PathBuf::from(file),
        target,
        trim_start_ms: None,
        trim_end_ms: None,
        sdr_tonemap_for_web: true,
        copy_to_clipboard: false,
    };
    match execute_share(&request, &ExportJob::default()) {
        Ok(done) => {
            let mb = done.output_bytes as f64 / (1024.0 * 1024.0);
            println!("{} ({mb:.1} MB)", done.output_path.display());
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Export failed: {err}");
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

    #[cfg(target_os = "linux")]
    #[test]
    fn menu_entries_start_this_program() {
        let entry = desktop_entry("/opt/my $apps/100%/Qlen", " --background");
        let starts: Vec<_> = entry.lines().filter(|l| l.starts_with("Exec=")).collect();
        let exe = r#"Exec="/opt/my \\$apps/100%%/Qlen""#;
        assert_eq!(
            starts,
            [" --background", " --ui", " --settings"].map(|args| format!("{exe}{args}"))
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_later_download_replaces_the_installed_qlen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let [installed, download] = ["Qlen.exe", "download.exe"].map(|n| dir.path().join(n));
        std::fs::write(&installed, "old").expect("write");
        std::fs::write(&download, "new").expect("write");
        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        let file = std::fs::File::options().write(true).open(&download);
        file.and_then(|f| f.set_modified(later)).expect("time");

        assert!(is_later(&download, &installed));
        assert!(replace_file(&download, &installed));
        assert_eq!(std::fs::read(&installed).expect("read"), b"new");
        assert!(!is_later(&download, &installed), "only once");
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 2);
        assert!(is_in_temporary_folder(Path::new(
            r"C:\Users\a\Downloads\Qlen.exe"
        )));
        assert!(!is_in_temporary_folder(Path::new(r"D:\Tools\Qlen.exe")));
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

#[cfg(test)]
mod hotkey_tests {
    use super::*;

    #[test]
    fn bookmark_key_is_only_taken_while_it_does_something() {
        let hk = qlen_core::HotkeyConfig::default();
        let bookmarks = |keys| {
            build_hotkey_plan(&hk, keys)
                .iter()
                .filter(|r| r.action == HotkeyAction::AddBookmark)
                .count()
        };
        assert_eq!(bookmarks(BookmarkKeys::None), 0);
        assert_eq!(bookmarks(BookmarkKeys::HotkeyOnly), 1);
        assert_eq!(bookmarks(BookmarkKeys::WithVariants), 4);
        assert_eq!(build_hotkey_plan(&hk, BookmarkKeys::None).len(), 8);
    }

    #[test]
    fn long_messages_are_cut_at_a_word() {
        assert_eq!(short_text("Saved clip", 20), "Saved clip");
        assert_eq!(
            short_text("Waiting for Game.exe to open", 20),
            "Waiting for..."
        );
        assert_eq!(short_text("ääääää", 3), "äää...");
    }
}
