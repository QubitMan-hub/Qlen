//! The first start on Windows: installs what this PC is missing and asks for the Desktop icon.
//!
//! These are plain Windows dialogs, because the part that shows Qlen's own window can be missing.

use std::fs;
use std::os::windows::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use qlen_core::updater::download_webview2_setup;
use qlen_core::{
    check_media_parts, default_local_data_dir, load_or_init_config, save_config_atomic,
};
use qlen_daemon::runner::{
    default_data_paths, hand_over_to_installed, set_desktop_shortcut, wants_desktop_shortcut,
};
use windows::core::{s, w, BOOL, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Controls::{
    TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TASKDIALOG_BUTTON, TASKDIALOG_NOTIFICATIONS,
    TDCBF_CANCEL_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_CALLBACK_TIMER,
    TDF_SHOW_MARQUEE_PROGRESS_BAR, TDF_SIZE_TO_CONTENT, TDF_USE_HICON_MAIN,
    TDF_VERIFICATION_FLAG_CHECKED, TDM_CLICK_BUTTON, TDM_SET_PROGRESS_BAR_MARQUEE, TDN_CREATED,
    TDN_TIMER,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, LoadIconW, SendMessageW, SetForegroundWindow, IDCANCEL, SW_HIDE, SW_SHOWNORMAL,
};

// The WebView2 part needs it. Test programs do not get it from anywhere else.
#[link(name = "advapi32")]
unsafe extern "system" {}

const TITLE: PCWSTR = w!("Qlen setup");
const GO: i32 = 100;
const NOT_NOW: i32 = 101;

/// Runs when the user opens `Qlen.exe`. `false` if this process has nothing more to do: the
/// installed Qlen took over, or the user closed the setup.
pub fn run() -> bool {
    if hand_over_to_installed() {
        return false;
    }
    // The user opened Qlen twice. One setup is enough.
    if let Ok(setup) = unsafe { FindWindowW(w!("#32770"), TITLE) } {
        let _ = unsafe { SetForegroundWindow(setup) };
        return false;
    }
    let (_, config_path) = default_data_paths();
    let first_start = !config_path.exists();
    let needs_webview = wry::webview_version().is_err();
    if !first_start && !needs_webview {
        return true;
    }
    let needs_media = check_media_parts().is_err();
    let offer_icon = first_start && wants_desktop_shortcut();
    if !needs_webview && !needs_media && !offer_icon {
        return true;
    }

    let text = setup_text(needs_webview, needs_media);
    let buttons: &[_] = if needs_webview || needs_media {
        &[(GO, "Install"), (NOT_NOW, "Not now")]
    } else {
        &[(GO, "Start Qlen")]
    };
    let answer = dialog(&Page {
        headline: "Set up Qlen",
        text: &text,
        buttons,
        checkbox: offer_icon.then_some("Add Qlen to the Desktop"),
        done: None,
    });
    match answer {
        Some((GO, wants_icon)) => {
            if needs_webview {
                match with_progress("Installing WebView2", install_webview) {
                    Some(Ok(())) => {}
                    Some(Err(reason)) => {
                        say("WebView2 could not be installed", &reason);
                        return false;
                    }
                    None => return false,
                }
            }
            let icon_failed = wants_icon && set_desktop_shortcut(true).is_err();
            if let Ok(outcome) = load_or_init_config(&config_path) {
                let mut cfg = outcome.into_config();
                // Qlen's window offers it again after a failure.
                cfg.desktop_shortcut_prompt_dismissed |= offer_icon && !icon_failed;
                let _ = save_config_atomic(&config_path, &cfg);
            }
            if needs_media {
                add_media_parts();
                return false;
            }
            !hand_over_to_installed()
        }
        Some((NOT_NOW, _)) => !needs_webview,
        Some(_) => false,
        // No dialogs on this PC. The window says what is missing.
        None => true,
    }
}

fn setup_text(needs_webview: bool, needs_media: bool) -> String {
    let mut text = "Qlen runs in the tray, next to the clock.\n\n".to_string();
    if !needs_webview && !needs_media {
        return text + "This PC has everything it needs.";
    }
    text += "This PC still needs:\n";
    if needs_webview {
        text += "\u{2022} WebView2, which shows the Qlen window\n";
    }
    if needs_media {
        text += "\u{2022} Media Feature Pack, which records video. Windows asks for your \
                 permission, and the PC has to restart afterwards\n";
    }
    text + "\nFree, from Microsoft."
}

/// `None` if the user cancelled.
fn with_progress<T: Send + 'static>(
    headline: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let done = Arc::new(AtomicBool::new(false));
    let worker = thread::spawn({
        let done = Arc::clone(&done);
        move || {
            let result = work();
            done.store(true, Ordering::Release);
            result
        }
    });
    let shown = dialog(&Page {
        headline,
        text: "This can take a few minutes.",
        buttons: &[],
        checkbox: None,
        done: Some(&done),
    });
    if shown.is_some() && !done.load(Ordering::Acquire) {
        return None;
    }
    worker.join().ok()
}

fn install_webview() -> Result<(), String> {
    let folder = default_local_data_dir();
    let setup = folder.join("MicrosoftEdgeWebview2Setup.exe");
    fs::create_dir_all(&folder).map_err(|e| format!("Cannot use {}: {e}", folder.display()))?;
    download_webview2_setup(&setup).map_err(|e| {
        format!("Check your internet connection, then open Qlen again.\n\nDetails: {e}")
    })?;
    let ran = Command::new(&setup).args(["/silent", "/install"]).status();
    let _ = fs::remove_file(&setup);
    if wry::webview_version().is_ok() {
        return Ok(());
    }
    let details = match ran {
        Ok(status) => status.to_string(),
        Err(e) => e.to_string(),
    };
    Err(format!(
        "Microsoft's installer did not finish. Restart the PC and open Qlen again.\n\n\
         Details: {details}"
    ))
}

/// Only Windows N needs this. Windows asks for an administrator.
fn add_media_parts() {
    let added = with_progress("Installing the Media Feature Pack", || {
        shell_run(
            w!("runas"),
            w!("dism.exe"),
            w!("/online /add-capability /capabilityname:Media.MediaFeaturePack~~~~0.0.1.0 /norestart /quiet"),
        )
    });
    let Some(added) = added else {
        return;
    };
    // 3010: done, after a restart.
    if matches!(added.and_then(|status| status.code()), Some(0 | 3010)) {
        say(
            "Restart your PC to finish",
            "Then open Qlen again. It can record after the restart.",
        );
        return;
    }
    let _ = shell_run(
        w!("open"),
        w!("ms-settings:optionalfeatures"),
        PCWSTR::null(),
    );
    say(
        "One step is left for you",
        "Windows could not add the Media Feature Pack by itself. In the Settings page that just \
         opened, choose View features or Add a feature, then Media Feature Pack. Restart the PC \
         afterwards and open Qlen again.",
    );
}

/// Waits for programs. Returns `None` if nothing ran, or if there is nothing to wait for.
fn shell_run(verb: PCWSTR, file: PCWSTR, args: PCWSTR) -> Option<ExitStatus> {
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb,
        lpFile: file,
        lpParameters: args,
        nShow: if args.is_null() {
            SW_SHOWNORMAL.0
        } else {
            SW_HIDE.0
        },
        ..Default::default()
    };
    let mut code = 1;
    unsafe {
        ShellExecuteExW(&mut info).ok()?;
        if args.is_null() || info.hProcess.is_invalid() {
            return None;
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let read = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        read.ok()?;
    }
    Some(ExitStatus::from_raw(code))
}

fn say(headline: &str, text: &str) {
    let _ = dialog(&Page {
        headline,
        text,
        buttons: &[(GO, "OK")],
        checkbox: None,
        done: None,
    });
}

struct Page<'a> {
    headline: &'a str,
    text: &'a str,
    /// Their numbers and labels. The first one is chosen with Enter.
    buttons: &'a [(i32, &'a str)],
    /// Ticked at first.
    checkbox: Option<&'a str>,
    /// Shows that work goes on, with a Cancel button, until this is set.
    done: Option<&'a AtomicBool>,
}

/// Returns the chosen button and whether the box is ticked. `None` if Windows shows no dialog.
fn dialog(page: &Page) -> Option<(i32, bool)> {
    type TaskDialogIndirect = unsafe extern "system" fn(
        *const TASKDIALOGCONFIG,
        *mut i32,
        *mut i32,
        *mut BOOL,
    ) -> HRESULT;

    let headline = HSTRING::from(page.headline);
    let text = HSTRING::from(page.text);
    let checkbox = page.checkbox.map(HSTRING::from);
    let labels: Vec<_> = page.buttons.iter().map(|b| HSTRING::from(b.1)).collect();
    let buttons: Vec<_> = page
        .buttons
        .iter()
        .zip(&labels)
        .map(|(&(id, _), label)| TASKDIALOG_BUTTON {
            nButtonID: id,
            pszButtonText: PCWSTR(label.as_ptr()),
        })
        .collect();

    let mut flags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT;
    if checkbox.is_some() {
        flags |= TDF_VERIFICATION_FLAG_CHECKED;
    }
    if page.done.is_some() {
        flags |= TDF_SHOW_MARQUEE_PROGRESS_BAR | TDF_CALLBACK_TIMER;
    }
    let (mut chosen, mut ticked) = (0, BOOL(0));
    unsafe {
        // Only version 6 has this function (see the manifest in `qlen-app/build.rs`). Test programs
        // have no manifest and would not start with a normal import.
        let library = LoadLibraryW(w!("comctl32.dll")).ok()?;
        let show = GetProcAddress(library, s!("TaskDialogIndirect"))?;
        let show: TaskDialogIndirect = std::mem::transmute(show);

        let program = GetModuleHandleW(None).ok()?;
        // The icon of `Qlen.exe`.
        let icon = LoadIconW(Some(program.into()), PCWSTR(1 as _)).unwrap_or_default();
        if !icon.is_invalid() {
            flags |= TDF_USE_HICON_MAIN;
        }
        let config = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: flags,
            dwCommonButtons: if page.done.is_some() {
                TDCBF_CANCEL_BUTTON
            } else {
                Default::default()
            },
            pszWindowTitle: TITLE,
            Anonymous1: TASKDIALOGCONFIG_0 { hMainIcon: icon },
            pszMainInstruction: PCWSTR(headline.as_ptr()),
            pszContent: PCWSTR(text.as_ptr()),
            cButtons: buttons.len() as u32,
            pButtons: buttons.as_ptr(),
            nDefaultButton: page.buttons.first().map_or(0, |b| b.0),
            pszVerificationText: checkbox
                .as_ref()
                .map_or(PCWSTR::null(), |c| PCWSTR(c.as_ptr())),
            pfCallback: page.done.is_some().then_some(close_when_done),
            lpCallbackData: page
                .done
                .map_or(0, |done| std::ptr::from_ref(done) as isize),
            ..Default::default()
        };
        show(&config, &mut chosen, std::ptr::null_mut(), &mut ticked)
            .ok()
            .ok()?;
    }
    Some((chosen, ticked.as_bool()))
}

unsafe extern "system" fn close_when_done(
    dialog: HWND,
    event: TASKDIALOG_NOTIFICATIONS,
    _: WPARAM,
    _: LPARAM,
    done: isize,
) -> HRESULT {
    let send = |message: i32, value: usize| unsafe {
        SendMessageW(dialog, message as u32, Some(WPARAM(value)), Some(LPARAM(0)));
    };
    // SAFETY: `dialog()` passes a flag that lives longer than its window.
    let done = unsafe { &*(done as *const AtomicBool) };
    if event == TDN_CREATED {
        send(TDM_SET_PROGRESS_BAR_MARQUEE.0, 1);
    } else if event == TDN_TIMER && done.load(Ordering::Acquire) {
        send(TDM_CLICK_BUTTON.0, IDCANCEL.0 as usize);
    }
    HRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_names_only_what_is_missing() {
        let names = |webview, media| {
            let text = setup_text(webview, media);
            assert!(!text.contains(['\u{2013}', '\u{2014}']));
            (
                text.contains("WebView2"),
                text.contains("Media Feature Pack"),
            )
        };
        for (webview, media) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(names(webview, media), (webview, media));
        }
    }
}
