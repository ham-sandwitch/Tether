//! Shared keyboard and mouse (software KVM).
//!
//! A global input hook watches the local pointer. When it hits the edge
//! where the peer "sits", [`logic::Controller`] starts grabbing local input
//! and forwarding it; the peer's [`logic::Receiver`] injects it and hands
//! control back when the pointer leaves through the same edge.

pub mod logic;

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

pub use logic::{beside, nearest_point, Action, Controller, HookEvent, Receiver, Rect};

/// Controls a running global input hook.
pub struct InputHook {
    grab: Arc<AtomicBool>,
}

impl InputHook {
    /// While grabbing, local input is swallowed (the local pointer stays put)
    /// and keys are reported; otherwise only pointer moves are reported.
    pub fn set_grab(&self, grab: bool) {
        self.grab.store(grab, Ordering::SeqCst);
        imp::on_grab_changed(grab);
    }
}

/// Install the hook; returns its control handle and its event stream.
/// Needs the Accessibility permission on macOS.
pub fn start_hook() -> Result<(InputHook, mpsc::Receiver<HookEvent>)> {
    let grab = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    imp::start(grab.clone(), tx)?;
    Ok((InputHook { grab }, rx))
}

/// The bounding box of all displays.
pub fn desktop_rect(displays: &[(f64, f64, f64, f64)]) -> Option<Rect> {
    let rects: Vec<Rect> = displays.iter().map(|&(x, y, w, h)| Rect { x, y, w, h }).collect();
    Rect::union(&rects)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::sync::{Mutex, OnceLock};
    use tether_input::keymap;
    use tether_input::INJECTED_MARKER;
    use tether_proto::{InputEvent, MouseButton};
    use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::*;

    struct Shared {
        grab: Arc<AtomicBool>,
        tx: Mutex<mpsc::Sender<HookEvent>>,
        /// Where the pointer is parked while grabbing; deltas are measured from it.
        anchor: Mutex<Option<(i32, i32)>>,
    }

    static SHARED: OnceLock<Shared> = OnceLock::new();

    pub fn on_grab_changed(grab: bool) {
        let Some(s) = SHARED.get() else { return };
        let mut a = s.anchor.lock().unwrap();
        if grab {
            let mut p = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut p);
            }
            *a = Some((p.x, p.y));
        } else {
            *a = None;
        }
    }

    fn send(ev: HookEvent) {
        if let Some(s) = SHARED.get() {
            let _ = s.tx.lock().unwrap().send(ev);
        }
    }

    unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let s = SHARED.get().unwrap();
        if code == HC_ACTION as i32 {
            let info = &*(lp.0 as *const MSLLHOOKSTRUCT);
            if info.dwExtraInfo != INJECTED_MARKER {
                let grab = s.grab.load(Ordering::SeqCst);
                let hi = (info.mouseData >> 16) as i16;
                let ev = match wp.0 as u32 {
                    WM_MOUSEMOVE => {
                        let (ax, ay) = s.anchor.lock().unwrap().unwrap_or((info.pt.x, info.pt.y));
                        Some(HookEvent::Move {
                            x: info.pt.x as f64,
                            y: info.pt.y as f64,
                            dx: (info.pt.x - ax) as f64,
                            dy: (info.pt.y - ay) as f64,
                        })
                    }
                    WM_LBUTTONDOWN => Some(btn(MouseButton::Left, true)),
                    WM_LBUTTONUP => Some(btn(MouseButton::Left, false)),
                    WM_RBUTTONDOWN => Some(btn(MouseButton::Right, true)),
                    WM_RBUTTONUP => Some(btn(MouseButton::Right, false)),
                    WM_MBUTTONDOWN => Some(btn(MouseButton::Middle, true)),
                    WM_MBUTTONUP => Some(btn(MouseButton::Middle, false)),
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let b = if hi == 1 { MouseButton::Back } else { MouseButton::Forward };
                        Some(btn(b, wp.0 as u32 == WM_XBUTTONDOWN))
                    }
                    WM_MOUSEWHEEL => Some(HookEvent::Input(InputEvent::Scroll { dx: 0.0, dy: hi as f32 / 120.0 })),
                    WM_MOUSEHWHEEL => Some(HookEvent::Input(InputEvent::Scroll { dx: hi as f32 / 120.0, dy: 0.0 })),
                    _ => None,
                };
                if let Some(ev) = ev {
                    // Only pointer moves and buttons matter while not grabbing.
                    if grab || matches!(ev, HookEvent::Move { .. } | HookEvent::Input(InputEvent::Button { .. })) {
                        send(ev);
                    }
                }
                if grab {
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }

    fn btn(button: MouseButton, down: bool) -> HookEvent {
        HookEvent::Input(InputEvent::Button { button, down })
    }

    unsafe extern "system" fn kbd_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let s = SHARED.get().unwrap();
        if code == HC_ACTION as i32 && s.grab.load(Ordering::SeqCst) {
            let info = &*(lp.0 as *const KBDLLHOOKSTRUCT);
            if info.dwExtraInfo != INJECTED_MARKER {
                let ext = info.flags.0 & LLKHF_EXTENDED.0 != 0;
                let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
                let key = keymap::from_windows_vk(info.vkCode as u16)
                    .or_else(|| keymap::from_windows_scan(info.scanCode as u16, ext))
                    .or_else(|| keymap::from_windows_scan(info.scanCode as u16, !ext));
                if let Some(key) = key {
                    send(HookEvent::Input(InputEvent::Key { key, down }));
                }
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }

    pub fn start(grab: Arc<AtomicBool>, tx: mpsc::Sender<HookEvent>) -> Result<()> {
        if SHARED.set(Shared { grab, tx: Mutex::new(tx), anchor: Mutex::new(None) }).is_err() {
            anyhow::bail!("input hook already running");
        }
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new().name("tether-kvm-hook".into()).spawn(move || unsafe {
            let m = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
            let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), None, 0);
            if let Err(e) = m.as_ref().and(k.as_ref()) {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
            let _ = ready_tx.send(Ok(()));
            // Low-level hooks are called on this thread's message loop.
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
        })?;
        ready_rx.recv()?.map_err(|e| anyhow::anyhow!("installing input hooks: {e}"))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use core_foundation::base::TCFType;
    use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
    use core_graphics::event::{
        CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
        CallbackResult, EventField,
    };
    use std::sync::atomic::AtomicPtr;
    use tether_input::{keymap, INJECTED_MARKER};
    use tether_proto::{InputEvent, Key, MouseButton};

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
        fn CGEventTapEnable(tap: *mut std::ffi::c_void, enable: bool);
    }

    static TAP: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

    pub fn on_grab_changed(grab: bool) {
        // Freeze the visible pointer while its motion goes to the peer.
        unsafe {
            CGAssociateMouseAndMouseCursorPosition(!grab);
        }
    }

    fn modifier_flag(k: Key) -> CGEventFlags {
        match k {
            Key::ShiftLeft | Key::ShiftRight => CGEventFlags::CGEventFlagShift,
            Key::ControlLeft | Key::ControlRight => CGEventFlags::CGEventFlagControl,
            Key::AltLeft | Key::AltRight => CGEventFlags::CGEventFlagAlternate,
            Key::MetaLeft | Key::MetaRight => CGEventFlags::CGEventFlagCommand,
            Key::CapsLock => CGEventFlags::CGEventFlagAlphaShift,
            _ => CGEventFlags::CGEventFlagNull,
        }
    }

    fn translate(ty: CGEventType, e: &CGEvent) -> Option<HookEvent> {
        use CGEventType as T;
        let btn = |b, d| Some(HookEvent::Input(InputEvent::Button { button: b, down: d }));
        let other = || match e.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER) {
            2 => MouseButton::Middle,
            3 => MouseButton::Back,
            _ => MouseButton::Forward,
        };
        match ty {
            T::MouseMoved | T::LeftMouseDragged | T::RightMouseDragged | T::OtherMouseDragged => {
                let p = e.location();
                Some(HookEvent::Move {
                    x: p.x,
                    y: p.y,
                    dx: e.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X) as f64,
                    dy: e.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y) as f64,
                })
            }
            T::LeftMouseDown => btn(MouseButton::Left, true),
            T::LeftMouseUp => btn(MouseButton::Left, false),
            T::RightMouseDown => btn(MouseButton::Right, true),
            T::RightMouseUp => btn(MouseButton::Right, false),
            T::OtherMouseDown => btn(other(), true),
            T::OtherMouseUp => btn(other(), false),
            T::ScrollWheel => Some(HookEvent::Input(InputEvent::Scroll {
                dy: e.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) as f32,
                dx: e.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2) as f32,
            })),
            T::KeyDown | T::KeyUp => {
                let code = e.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                let key = keymap::from_mac(code)?;
                Some(HookEvent::Input(InputEvent::Key { key, down: matches!(ty, T::KeyDown) }))
            }
            T::FlagsChanged => {
                let code = e.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                let key = keymap::from_mac(code)?;
                let down = e.get_flags().contains(modifier_flag(key));
                Some(HookEvent::Input(InputEvent::Key { key, down }))
            }
            _ => None,
        }
    }

    pub fn start(grab: Arc<AtomicBool>, tx: mpsc::Sender<HookEvent>) -> Result<()> {
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        std::thread::Builder::new().name("tether-kvm-hook".into()).spawn(move || {
            use CGEventType as T;
            let tx = std::sync::Mutex::new(tx);
            let tap = CGEventTap::new(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                vec![
                    T::MouseMoved, T::LeftMouseDragged, T::RightMouseDragged, T::OtherMouseDragged,
                    T::LeftMouseDown, T::LeftMouseUp, T::RightMouseDown, T::RightMouseUp,
                    T::OtherMouseDown, T::OtherMouseUp, T::ScrollWheel, T::KeyDown, T::KeyUp, T::FlagsChanged,
                ],
                move |_proxy, ty, e| {
                    if matches!(ty, T::TapDisabledByTimeout | T::TapDisabledByUserInput) {
                        let p = TAP.load(Ordering::SeqCst);
                        if !p.is_null() {
                            unsafe { CGEventTapEnable(p, true) };
                        }
                        return CallbackResult::Keep;
                    }
                    if e.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == INJECTED_MARKER as i64 {
                        return CallbackResult::Keep;
                    }
                    let grabbing = grab.load(Ordering::SeqCst);
                    if let Some(ev) = translate(ty, e) {
                        if grabbing || matches!(ev, HookEvent::Move { .. } | HookEvent::Input(InputEvent::Button { .. })) {
                            let _ = tx.lock().unwrap().send(ev);
                        }
                    }
                    if grabbing { CallbackResult::Drop } else { CallbackResult::Keep }
                },
            );
            let Ok(tap) = tap else {
                let _ = ready_tx.send(false);
                return;
            };
            TAP.store(tap.mach_port().as_concrete_TypeRef() as *mut _, Ordering::SeqCst);
            let src = tap.mach_port().create_runloop_source(0).expect("run loop source");
            CFRunLoop::get_current().add_source(&src, unsafe { kCFRunLoopCommonModes });
            tap.enable();
            let _ = ready_tx.send(true);
            CFRunLoop::run_current();
        })?;
        if !ready_rx.recv()? {
            anyhow::bail!("could not create the event tap; allow Tether in System Settings › Privacy & Security › Accessibility");
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn on_grab_changed(_grab: bool) {}

    pub fn start(_grab: Arc<AtomicBool>, _tx: mpsc::Sender<HookEvent>) -> Result<()> {
        anyhow::bail!("shared keyboard/mouse is only available on Windows and macOS")
    }
}
