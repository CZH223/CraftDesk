//! Per-data-directory single-instance lock.
//!
//! Electron keyed its lock to the chosen data directory, so two portable
//! copies with different `data\` folders could run side by side. A named
//! Windows mutex derived from the data path preserves that behaviour and
//! lets the second instance focus the existing window.

#[cfg(windows)]
pub fn acquire(data_dir: &str) -> bool {
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    static HANDLE: AtomicIsize = AtomicIsize::new(0);

    // Stable FNV-1a hash of the lowercased data directory.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in data_dir.to_ascii_lowercase().bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let name = format!(r"Local\CraftDesk-{hash:016x}");
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

    unsafe { SetLastError(0) };
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    if handle.is_null() {
        return true; // API failed; do not block startup on a lock probe
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let title: Vec<u16> = "CraftDesk\0".encode_utf16().collect();
            let window = FindWindowW(std::ptr::null(), title.as_ptr());
            if !window.is_null() {
                ShowWindow(window, SW_RESTORE);
                SetForegroundWindow(window);
            }
        }
        return false;
    }
    HANDLE.store(handle as isize, Ordering::SeqCst);
    true
}

#[cfg(not(windows))]
pub fn acquire(_data_dir: &str) -> bool {
    true
}
