/// Embedded Split Aperture Q (Concept D) tray icons for dark and light OS taskbars (~3.5 KB total).
pub const TRAY_IDLE_DARK_PNG: &[u8] =
    include_bytes!("../../../assets/icons/png/qlen-tray-idle-32.png");
pub const TRAY_ARMED_DARK_PNG: &[u8] =
    include_bytes!("../../../assets/icons/png/qlen-tray-armed-32.png");
pub const TRAY_REC_DARK_PNG: &[u8] =
    include_bytes!("../../../assets/icons/png/qlen-tray-rec-32.png");

pub const TRAY_IDLE_LIGHT_PNG: &[u8] =
    include_bytes!("../../../assets/icons/png/qlen-tray-idle-light-32.png");
pub const TRAY_ARMED_LIGHT_PNG: &[u8] =
    include_bytes!("../../../assets/icons/png/qlen-tray-armed-light-32.png");
pub const TRAY_REC_LIGHT_PNG: &[u8] =
    include_bytes!("../../../assets/icons/png/qlen-tray-rec-light-32.png");

/// Logical tray icon visual states matching DESIGN.md Section 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Idle,
    Armed,
    Recording,
}

pub fn tray_png_bytes(state: TrayVisualState, light_taskbar: bool) -> &'static [u8] {
    match (state, light_taskbar) {
        (TrayVisualState::Idle, false) => TRAY_IDLE_DARK_PNG,
        (TrayVisualState::Armed, false) => TRAY_ARMED_DARK_PNG,
        (TrayVisualState::Recording, false) => TRAY_REC_DARK_PNG,
        (TrayVisualState::Idle, true) => TRAY_IDLE_LIGHT_PNG,
        (TrayVisualState::Armed, true) => TRAY_ARMED_LIGHT_PNG,
        (TrayVisualState::Recording, true) => TRAY_REC_LIGHT_PNG,
    }
}

#[cfg(target_os = "windows")]
pub mod win {
    use std::ffi::c_void;

    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, HICON, LR_DEFAULTCOLOR,
    };

    use super::{tray_png_bytes, TrayVisualState};

    /// Detects whether the Windows taskbar is currently using Light mode (`SystemUsesLightTheme == 1`).
    pub fn is_windows_light_taskbar() -> bool {
        let subkey: Vec<u16> =
            "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
                .encode_utf16()
                .collect();
        let val: Vec<u16> = "SystemUsesLightTheme\0".encode_utf16().collect();
        let mut data: u32 = 0;
        let mut len: u32 = std::mem::size_of::<u32>() as u32;
        let res = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                PCWSTR(val.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut data as *mut u32).cast::<c_void>()),
                Some(&mut len),
            )
        };
        res.is_ok() && data != 0
    }

    /// Creates a native Win32 `HICON` directly from our embedded 32x32 PNG bytes (zero extra crates).
    pub fn create_tray_hicon(state: TrayVisualState) -> Option<HICON> {
        let light = is_windows_light_taskbar();
        let png = tray_png_bytes(state, light);
        unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, 32, 32, LR_DEFAULTCOLOR).ok() }
    }
}
