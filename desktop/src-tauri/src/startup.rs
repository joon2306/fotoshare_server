//! Per-user Windows sign-in preference. The app starts in the notification area.
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::w;

const RUN_KEY: *const u16 = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const APP_NAME: *const u16 = w!("Fotoshare Server");

pub fn enabled() -> io::Result<bool> {
    let mut length = 0;
    // Query only the type and size. The key and value name are static wide strings.
    let status = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, APP_NAME, RRF_RT_REG_SZ,
            null_mut(), null_mut(), &mut length)
    };
    match status {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}

pub fn set_enabled(enabled: bool) -> io::Result<()> {
    let status = if enabled {
        let exe = std::env::current_exe()?;
        let mut command: Vec<u16> = "\"".encode_utf16().collect();
        command.extend(exe.as_os_str().encode_wide());
        command.extend("\" --background\0".encode_utf16());
        // The value buffer is a NUL-terminated UTF-16 string, sized in bytes.
        unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, APP_NAME, REG_SZ,
                command.as_ptr().cast(), (command.len() * size_of::<u16>()) as u32)
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, APP_NAME) }
    };
    match status {
        ERROR_SUCCESS => Ok(()),
        ERROR_FILE_NOT_FOUND if !enabled => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32)),
    }
}
