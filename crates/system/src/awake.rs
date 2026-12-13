//! Keep the display awake while this computer is being used from another.

/// Holds the display and system awake until dropped.
pub struct AwakeGuard {
    #[cfg(target_os = "windows")]
    _stop: std::sync::mpsc::Sender<()>,
    #[cfg(target_os = "macos")]
    id: u32,
}

/// Stop the screen saver and sleep for as long as the guard lives. `None`
/// where the system refused or there's no way to ask.
pub fn keep_awake(reason: &str) -> Option<AwakeGuard> {
    imp::start(reason)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::AwakeGuard;
    use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};

    pub fn start(_reason: &str) -> Option<AwakeGuard> {
        // The request belongs to the thread that makes it, so a small
        // thread holds it until the guard is dropped.
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name("tether-awake".into())
            .spawn(move || {
                // SAFETY: plain Win32 call; ES_CONTINUOUS keeps it until reset.
                unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
                let _ = rx.recv();
                unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            })
            .ok()?;
        Some(AwakeGuard { _stop: tx })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::AwakeGuard;
    use std::ffi::{c_char, c_void, CString};

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPMAssertionCreateWithName(kind: *const c_void, level: u32, name: *const c_void, id: *mut u32) -> i32;
        fn IOPMAssertionRelease(id: u32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> *const c_void;
        fn CFRelease(r: *const c_void);
    }
    const UTF8: u32 = 0x0800_0100;
    const ON: u32 = 255;

    pub fn start(reason: &str) -> Option<AwakeGuard> {
        let kind = CString::new("PreventUserIdleDisplaySleep").ok()?;
        let name = CString::new(reason.replace('\0', "")).ok()?;
        // SAFETY: CoreFoundation strings made and released here; IOKit
        // retains what it keeps.
        unsafe {
            let k = CFStringCreateWithCString(std::ptr::null(), kind.as_ptr(), UTF8);
            let n = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
            let mut id = 0u32;
            let rc = IOPMAssertionCreateWithName(k, ON, n, &mut id);
            CFRelease(k);
            CFRelease(n);
            (rc == 0).then_some(AwakeGuard { id })
        }
    }

    impl Drop for AwakeGuard {
        fn drop(&mut self) {
            // SAFETY: releasing the assertion we created.
            unsafe { IOPMAssertionRelease(self.id) };
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::AwakeGuard;

    pub fn start(_reason: &str) -> Option<AwakeGuard> {
        None
    }
}

/// Run a user's command (from Settings) in the system shell, without
/// waiting for it. Empty does nothing.
pub fn run_hook_command(cmd: &str) {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return;
    }
    #[cfg(target_os = "windows")]
    let r = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd").args(["/C", cmd]).creation_flags(CREATE_NO_WINDOW).spawn()
    };
    #[cfg(not(target_os = "windows"))]
    let r = std::process::Command::new("/bin/sh").args(["-c", cmd]).spawn();
    match r {
        // Reap it in the background so it doesn't linger as a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => tracing::warn!("could not run {cmd:?}: {e}"),
    }
}

/// Open a web address in the default browser.
pub fn open_url(url: &str) {
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(url).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(url).spawn();
    match r {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => tracing::warn!("could not open {url}: {e}"),
    }
}
