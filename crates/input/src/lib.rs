//! Injecting keyboard and mouse input on the local machine.

use anyhow::Result;
use std::collections::HashSet;
pub use tether_capture::DisplayGeometry;
use tether_proto::{InputEvent, Key, MouseButton};

pub mod keymap;

/// Tag put on every event we inject, so the KVM's input hooks can tell our
/// own synthetic events apart from the user's.
pub const INJECTED_MARKER: usize = 0x7E7E_7E7E;

pub trait InputInjector: Send {
    fn inject(&mut self, ev: InputEvent) -> Result<()>;
    /// The display that absolute `MouseMove` coordinates refer to.
    fn set_target(&mut self, geo: DisplayGeometry);
}

/// Remembers what is held down, so `ReleaseAll` can let go of everything
/// when a session ends mid-keypress.
#[derive(Default)]
pub struct Pressed {
    pub keys: HashSet<Key>,
    pub buttons: HashSet<MouseButton>,
}

impl Pressed {
    pub fn track(&mut self, ev: &InputEvent) {
        match *ev {
            InputEvent::Key { key, down: true } => {
                self.keys.insert(key);
            }
            InputEvent::Key { key, down: false } => {
                self.keys.remove(&key);
            }
            InputEvent::Button { button, down: true } => {
                self.buttons.insert(button);
            }
            InputEvent::Button { button, down: false } => {
                self.buttons.remove(&button);
            }
            _ => {}
        }
    }

    /// Events that release everything currently held.
    pub fn release_events(&mut self) -> Vec<InputEvent> {
        let mut out: Vec<InputEvent> = self.keys.drain().map(|key| InputEvent::Key { key, down: false }).collect();
        out.extend(self.buttons.drain().map(|button| InputEvent::Button { button, down: false }));
        out
    }
}

/// The platform injector.
pub fn system_injector() -> Result<Box<dyn InputInjector>> {
    imp::new()
}

/// Whether this process may inject input. On macOS this checks (and on
/// first call prompts for) the Accessibility permission.
pub fn has_permission() -> bool {
    imp::has_permission()
}

/// Current pointer position in desktop coordinates.
pub fn cursor_position() -> Option<(f64, f64)> {
    imp::cursor_position()
}

/// Move the pointer without generating input events an app would act on.
pub fn warp_cursor(x: f64, y: f64) {
    imp::warp_cursor(x, y)
}

/// Records events instead of injecting them (tests, unsupported platforms).
#[derive(Default)]
pub struct RecordingInjector {
    pub events: Vec<InputEvent>,
    pub target: Option<DisplayGeometry>,
}

impl InputInjector for RecordingInjector {
    fn inject(&mut self, ev: InputEvent) -> Result<()> {
        self.events.push(ev);
        Ok(())
    }
    fn set_target(&mut self, geo: DisplayGeometry) {
        self.target = Some(geo);
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use crate::keymap::{to_windows, WinKey};
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    pub fn has_permission() -> bool {
        true
    }

    pub fn cursor_position() -> Option<(f64, f64)> {
        let mut p = windows::Win32::Foundation::POINT::default();
        unsafe { GetCursorPos(&mut p).ok()? };
        Some((p.x as f64, p.y as f64))
    }

    pub fn warp_cursor(x: f64, y: f64) {
        unsafe {
            let _ = SetCursorPos(x as i32, y as i32);
        }
    }

    pub fn new() -> Result<Box<dyn InputInjector>> {
        Ok(Box::new(WinInjector { target: None, pressed: Pressed::default() }))
    }

    struct WinInjector {
        target: Option<DisplayGeometry>,
        pressed: Pressed,
    }

    fn send(inputs: &[INPUT]) {
        unsafe {
            SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: INJECTED_MARKER },
            },
        }
    }

    fn key(k: Key, down: bool) -> Option<INPUT> {
        let up = if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP };
        let ki = match to_windows(k)? {
            WinKey::Scan(scan, ext) => KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: KEYEVENTF_SCANCODE | up | if ext { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: INJECTED_MARKER,
            },
            WinKey::Vk(vk) => KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: 0, dwFlags: up, time: 0, dwExtraInfo: INJECTED_MARKER },
        };
        Some(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } })
    }

    impl InputInjector for WinInjector {
        fn set_target(&mut self, geo: DisplayGeometry) {
            self.target = Some(geo);
        }

        fn inject(&mut self, ev: InputEvent) -> Result<()> {
            self.pressed.track(&ev);
            match ev {
                InputEvent::MouseMove { x, y } => {
                    let Some(t) = self.target else { return Ok(()) };
                    let (px, py) = t.to_absolute(x, y);
                    // Absolute coordinates are 0..65535 across the whole virtual desktop.
                    let (vx, vy, vw, vh) = unsafe {
                        (
                            GetSystemMetrics(SM_XVIRTUALSCREEN),
                            GetSystemMetrics(SM_YVIRTUALSCREEN),
                            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
                        )
                    };
                    let nx = ((px - vx) as i64 * 65535 / (vw - 1).max(1) as i64) as i32;
                    let ny = ((py - vy) as i64 * 65535 / (vh - 1).max(1) as i64) as i32;
                    send(&[mouse(nx, ny, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)]);
                }
                InputEvent::MouseDelta { dx, dy } => send(&[mouse(dx, dy, 0, MOUSEEVENTF_MOVE)]),
                InputEvent::Button { button, down } => {
                    let (flags, data) = match (button, down) {
                        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                        (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, 1),
                        (MouseButton::Back, false) => (MOUSEEVENTF_XUP, 1),
                        (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, 2),
                        (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, 2),
                    };
                    send(&[mouse(0, 0, data, flags)]);
                }
                InputEvent::Scroll { dx, dy } => {
                    if dy != 0.0 {
                        send(&[mouse(0, 0, (dy * 120.0) as i32, MOUSEEVENTF_WHEEL)]);
                    }
                    if dx != 0.0 {
                        send(&[mouse(0, 0, (dx * 120.0) as i32, MOUSEEVENTF_HWHEEL)]);
                    }
                }
                InputEvent::Key { key: k, down } => {
                    if let Some(i) = key(k, down) {
                        send(&[i]);
                    }
                }
                InputEvent::ReleaseAll => {
                    for e in self.pressed.release_events() {
                        self.inject(e)?;
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::keymap::to_mac;
    use core_graphics::event::{
        CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
    };
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::geometry::CGPoint;
    use std::time::{Duration, Instant};

    pub fn has_permission() -> bool {
        #[link(name = "ApplicationServices", kind = "framework")]
        extern "C" {
            fn AXIsProcessTrusted() -> bool;
        }
        unsafe { AXIsProcessTrusted() }
    }

    pub fn cursor_position() -> Option<(f64, f64)> {
        let p = current_pos();
        Some((p.x, p.y))
    }

    pub fn warp_cursor(x: f64, y: f64) {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGWarpMouseCursorPosition(p: CGPoint) -> i32;
        }
        unsafe {
            CGWarpMouseCursorPosition(CGPoint::new(x, y));
        }
    }

    pub fn new() -> Result<Box<dyn InputInjector>> {
        Ok(Box::new(MacInjector {
            target: None,
            pressed: Pressed::default(),
            pos: current_pos(),
            last_click: None,
            clicks: 1,
        }))
    }

    struct MacInjector {
        target: Option<DisplayGeometry>,
        pressed: Pressed,
        pos: CGPoint,
        last_click: Option<(Instant, MouseButton, CGPoint)>,
        clicks: i64,
    }

    // CGEvent objects are created and posted on whichever thread calls
    // inject(); nothing is shared between threads.
    unsafe impl Send for MacInjector {}

    fn source() -> Result<CGEventSource> {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState).map_err(|_| anyhow::anyhow!("CGEventSource failed"))
    }

    fn current_pos() -> CGPoint {
        source().ok().and_then(|s| CGEvent::new(s).ok()).map(|e| e.location()).unwrap_or(CGPoint::new(0.0, 0.0))
    }

    fn post(e: CGEvent) {
        e.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MARKER as i64);
        e.post(CGEventTapLocation::HID);
    }

    impl MacInjector {
        fn flags(&self) -> CGEventFlags {
            let mut f = CGEventFlags::CGEventFlagNull;
            for k in &self.pressed.keys {
                f |= match k {
                    Key::ShiftLeft | Key::ShiftRight => CGEventFlags::CGEventFlagShift,
                    Key::ControlLeft | Key::ControlRight => CGEventFlags::CGEventFlagControl,
                    Key::AltLeft | Key::AltRight => CGEventFlags::CGEventFlagAlternate,
                    Key::MetaLeft | Key::MetaRight => CGEventFlags::CGEventFlagCommand,
                    _ => CGEventFlags::CGEventFlagNull,
                };
            }
            f
        }

        fn move_to(&mut self, p: CGPoint) -> Result<()> {
            self.pos = p;
            let (ty, btn) = if self.pressed.buttons.contains(&MouseButton::Left) {
                (CGEventType::LeftMouseDragged, CGMouseButton::Left)
            } else if self.pressed.buttons.contains(&MouseButton::Right) {
                (CGEventType::RightMouseDragged, CGMouseButton::Right)
            } else if !self.pressed.buttons.is_empty() {
                (CGEventType::OtherMouseDragged, CGMouseButton::Center)
            } else {
                (CGEventType::MouseMoved, CGMouseButton::Left)
            };
            let e = CGEvent::new_mouse_event(source()?, ty, p, btn).map_err(|_| anyhow::anyhow!("mouse event"))?;
            e.set_flags(self.flags());
            post(e);
            Ok(())
        }

        fn button(&mut self, b: MouseButton, down: bool) -> Result<()> {
            let (ty, cg, num) = match (b, down) {
                (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left, 0),
                (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left, 0),
                (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right, 1),
                (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right, 1),
                (o, d) => (
                    if d { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp },
                    CGMouseButton::Center,
                    match o {
                        MouseButton::Middle => 2,
                        MouseButton::Back => 3,
                        _ => 4,
                    },
                ),
            };
            // macOS needs an explicit click count for double/triple clicks.
            if down {
                let now = Instant::now();
                let near = |p: CGPoint| (p.x - self.pos.x).abs() < 5.0 && (p.y - self.pos.y).abs() < 5.0;
                self.clicks = match self.last_click {
                    Some((t, lb, p)) if lb == b && now - t < Duration::from_millis(500) && near(p) => self.clicks + 1,
                    _ => 1,
                };
                self.last_click = Some((now, b, self.pos));
            }
            let e = CGEvent::new_mouse_event(source()?, ty, self.pos, cg).map_err(|_| anyhow::anyhow!("mouse event"))?;
            e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, self.clicks);
            e.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, num);
            e.set_flags(self.flags());
            post(e);
            Ok(())
        }
    }

    impl InputInjector for MacInjector {
        fn set_target(&mut self, geo: DisplayGeometry) {
            self.target = Some(geo);
        }

        fn inject(&mut self, ev: InputEvent) -> Result<()> {
            // Update modifier state before building the event so its flags are right.
            if !matches!(ev, InputEvent::Button { .. }) {
                self.pressed.track(&ev);
            }
            match ev {
                InputEvent::MouseMove { x, y } => {
                    let Some(t) = self.target else { return Ok(()) };
                    let (px, py) = t.to_absolute(x, y);
                    self.move_to(CGPoint::new(px as f64, py as f64))?;
                }
                InputEvent::MouseDelta { dx, dy } => {
                    let p = current_pos();
                    let mut np = CGPoint::new(p.x + dx as f64, p.y + dy as f64);
                    if let Some(t) = self.target {
                        np.x = np.x.clamp(t.x as f64, (t.x + t.width as i32 - 1) as f64);
                        np.y = np.y.clamp(t.y as f64, (t.y + t.height as i32 - 1) as f64);
                    }
                    self.move_to(np)?;
                }
                InputEvent::Button { button, down } => {
                    self.pressed.track(&ev);
                    self.button(button, down)?;
                }
                InputEvent::Scroll { dx, dy } => {
                    let e = CGEvent::new_scroll_event(source()?, ScrollEventUnit::PIXEL, 2, (dy * 16.0).round() as i32, (dx * 16.0).round() as i32, 0)
                        .map_err(|_| anyhow::anyhow!("scroll event"))?;
                    post(e);
                }
                InputEvent::Key { key, down } => {
                    let Some(code) = to_mac(key) else { return Ok(()) };
                    let e = CGEvent::new_keyboard_event(source()?, code, down).map_err(|_| anyhow::anyhow!("key event"))?;
                    e.set_flags(self.flags());
                    post(e);
                }
                InputEvent::ReleaseAll => {
                    for e in self.pressed.release_events() {
                        self.inject(e)?;
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn has_permission() -> bool {
        false
    }

    pub fn cursor_position() -> Option<(f64, f64)> {
        None
    }

    pub fn warp_cursor(_x: f64, _y: f64) {}

    pub fn new() -> Result<Box<dyn InputInjector>> {
        tracing::warn!("input injection is not implemented on this platform; events are ignored");
        Ok(Box::new(RecordingInjector::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_all_lists_held_keys_and_buttons() {
        let mut p = Pressed::default();
        p.track(&InputEvent::Key { key: Key::ShiftLeft, down: true });
        p.track(&InputEvent::Key { key: Key::KeyA, down: true });
        p.track(&InputEvent::Key { key: Key::KeyA, down: false });
        p.track(&InputEvent::Button { button: MouseButton::Left, down: true });
        let rel = p.release_events();
        assert_eq!(rel.len(), 2);
        assert!(rel.contains(&InputEvent::Key { key: Key::ShiftLeft, down: false }));
        assert!(rel.contains(&InputEvent::Button { button: MouseButton::Left, down: false }));
        assert!(p.release_events().is_empty());
    }
}
