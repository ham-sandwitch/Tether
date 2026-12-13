//! Privacy mode: while another computer views and controls this one, cover
//! this computer's own screens so people nearby can't watch, while screen
//! capture still sees the desktop underneath (as RustDesk does).
//!
//! Windows 10 2004 and later only: the cover is a click-through window that
//! `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` leaves out of capture.

/// Removes the cover when dropped.
pub struct PrivacyCover {
    #[cfg(target_os = "windows")]
    hwnd: std::sync::Arc<std::sync::atomic::AtomicIsize>,
}

/// Cover the screens, showing `message`. Errors where it isn't supported.
pub fn cover_screens(message: &str) -> anyhow::Result<PrivacyCover> {
    imp::start(message)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::PrivacyCover;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::Arc;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;

    const WDA_EXCLUDEFROMCAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x11);

    static MESSAGE: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                FillRect(dc, &r, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                SetTextColor(dc, COLORREF(0x00a0_a0a0));
                SetBkMode(dc, TRANSPARENT);
                let mut text = MESSAGE.lock().unwrap().clone();
                // Centre the message on the primary screen.
                let (pw, ph) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
                let (ox, oy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
                let mut tr = RECT { left: -ox, top: -oy + ph / 2 - 20, right: -ox + pw, bottom: -oy + ph / 2 + 20 };
                DrawTextW(dc, &mut text, &mut tr, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }

    pub fn start(message: &str) -> anyhow::Result<PrivacyCover> {
        *MESSAGE.lock().unwrap() = message.encode_utf16().collect();
        let hwnd = Arc::new(AtomicIsize::new(0));
        let h2 = hwnd.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new().name("tether-privacy".into()).spawn(move || unsafe {
            let inst = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
            let class = w!("TetherPrivacyCover");
            let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: class, hCursor: HCURSOR::default(), ..Default::default() };
            RegisterClassW(&wc);
            let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
            let (cw, ch) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
            // Click-through, always on top, never focused, not in the taskbar.
            let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
            let w = match CreateWindowExW(ex, class, w!("Tether"), WS_POPUP, x, y, cw, ch, None, None, Some(inst.into()), None) {
                Ok(w) => w,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let _ = SetLayeredWindowAttributes(w, COLORREF(0), 255, LWA_ALPHA);
            if let Err(e) = SetWindowDisplayAffinity(w, WDA_EXCLUDEFROMCAPTURE) {
                let _ = DestroyWindow(w);
                let _ = ready_tx.send(Err(format!("this version of Windows can't hide a window from capture ({e})")));
                return;
            }
            let _ = ShowWindow(w, SW_SHOWNOACTIVATE);
            h2.store(w.0 as isize, Ordering::SeqCst);
            let _ = ready_tx.send(Ok(()));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })?;
        ready_rx.recv()?.map_err(|e| anyhow::anyhow!("privacy mode: {e}"))?;
        Ok(PrivacyCover { hwnd })
    }

    impl Drop for PrivacyCover {
        fn drop(&mut self) {
            let h = self.hwnd.load(Ordering::SeqCst);
            if h != 0 {
                // SAFETY: posting to a window of ours; harmless if it's gone.
                unsafe {
                    let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::PrivacyCover;

    pub fn start(_message: &str) -> anyhow::Result<PrivacyCover> {
        anyhow::bail!("privacy mode is only available when viewing a Windows PC")
    }
}
