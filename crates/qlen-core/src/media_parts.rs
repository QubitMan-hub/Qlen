/// Windows N comes without the files that read and write video. `Qlen.exe` loads them on first use
/// (see `qlen-app/build.rs`), and a call into a missing file would end the program. So this has to
/// be asked before the first call.
pub fn check_media_parts() -> Result<(), String> {
    check(&["mfplat.dll", "mfreadwrite.dll"])
}

fn check(files: &[&str]) -> Result<(), String> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    }
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
    for file in files {
        let name: Vec<u16> = file.encode_utf16().chain([0]).collect();
        // It stays loaded, for the calls that follow.
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(
                "This Windows cannot record video yet. Add the free Media Feature Pack in \
                 Settings, System, Optional features, then restart the PC"
                    .to_string(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_media_part_is_a_message_and_not_a_crash() {
        assert_eq!(check(&["kernel32.dll"]), Ok(()));
        let err = check(&["kernel32.dll", "qlen-no-such-file.dll"]).expect_err("missing");
        assert!(err.contains("Media Feature Pack"));
    }
}
