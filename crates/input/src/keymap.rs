//! Physical key ↔ platform key code tables.
//!
//! Windows uses PS/2 set-1 scan codes (with the E0 "extended" flag), which
//! name physical keys independent of layout. macOS uses `kVK_*` virtual key
//! codes, which are also physical positions on the ANSI/ISO keyboard.

use tether_proto::Key;

/// How to press a key on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinKey {
    /// Scan code; `true` when it needs the extended (E0) flag.
    Scan(u16, bool),
    /// Virtual-key code, for keys with no simple scan code (media, Pause).
    Vk(u16),
}

pub fn to_windows(k: Key) -> Option<WinKey> {
    use Key::*;
    use WinKey::{Scan as S, Vk};
    let e = true;
    let n = false;
    Some(match k {
        KeyA => S(0x1E, n), KeyB => S(0x30, n), KeyC => S(0x2E, n), KeyD => S(0x20, n),
        KeyE => S(0x12, n), KeyF => S(0x21, n), KeyG => S(0x22, n), KeyH => S(0x23, n),
        KeyI => S(0x17, n), KeyJ => S(0x24, n), KeyK => S(0x25, n), KeyL => S(0x26, n),
        KeyM => S(0x32, n), KeyN => S(0x31, n), KeyO => S(0x18, n), KeyP => S(0x19, n),
        KeyQ => S(0x10, n), KeyR => S(0x13, n), KeyS => S(0x1F, n), KeyT => S(0x14, n),
        KeyU => S(0x16, n), KeyV => S(0x2F, n), KeyW => S(0x11, n), KeyX => S(0x2D, n),
        KeyY => S(0x15, n), KeyZ => S(0x2C, n),
        Digit1 => S(0x02, n), Digit2 => S(0x03, n), Digit3 => S(0x04, n), Digit4 => S(0x05, n),
        Digit5 => S(0x06, n), Digit6 => S(0x07, n), Digit7 => S(0x08, n), Digit8 => S(0x09, n),
        Digit9 => S(0x0A, n), Digit0 => S(0x0B, n),
        F1 => S(0x3B, n), F2 => S(0x3C, n), F3 => S(0x3D, n), F4 => S(0x3E, n),
        F5 => S(0x3F, n), F6 => S(0x40, n), F7 => S(0x41, n), F8 => S(0x42, n),
        F9 => S(0x43, n), F10 => S(0x44, n), F11 => S(0x57, n), F12 => S(0x58, n),
        F13 => S(0x64, n), F14 => S(0x65, n), F15 => S(0x66, n), F16 => S(0x67, n),
        F17 => S(0x68, n), F18 => S(0x69, n), F19 => S(0x6A, n), F20 => S(0x6B, n),
        Escape => S(0x01, n), Tab => S(0x0F, n), CapsLock => S(0x3A, n), Space => S(0x39, n),
        Enter => S(0x1C, n), Backspace => S(0x0E, n), Delete => S(0x53, e), Insert => S(0x52, e),
        Home => S(0x47, e), End => S(0x4F, e), PageUp => S(0x49, e), PageDown => S(0x51, e),
        ArrowLeft => S(0x4B, e), ArrowRight => S(0x4D, e), ArrowUp => S(0x48, e), ArrowDown => S(0x50, e),
        ShiftLeft => S(0x2A, n), ShiftRight => S(0x36, n), ControlLeft => S(0x1D, n), ControlRight => S(0x1D, e),
        AltLeft => S(0x38, n), AltRight => S(0x38, e), MetaLeft => S(0x5B, e), MetaRight => S(0x5C, e),
        ContextMenu => S(0x5D, e),
        Minus => S(0x0C, n), Equal => S(0x0D, n), BracketLeft => S(0x1A, n), BracketRight => S(0x1B, n),
        Backslash => S(0x2B, n), Semicolon => S(0x27, n), Quote => S(0x28, n), Backquote => S(0x29, n),
        Comma => S(0x33, n), Period => S(0x34, n), Slash => S(0x35, n), IntlBackslash => S(0x56, n),
        PrintScreen => S(0x37, e), ScrollLock => S(0x46, n), Pause => Vk(0x13), NumLock => S(0x45, e),
        Numpad0 => S(0x52, n), Numpad1 => S(0x4F, n), Numpad2 => S(0x50, n), Numpad3 => S(0x51, n),
        Numpad4 => S(0x4B, n), Numpad5 => S(0x4C, n), Numpad6 => S(0x4D, n), Numpad7 => S(0x47, n),
        Numpad8 => S(0x48, n), Numpad9 => S(0x49, n),
        NumpadAdd => S(0x4E, n), NumpadSubtract => S(0x4A, n), NumpadMultiply => S(0x37, n),
        NumpadDivide => S(0x35, e), NumpadDecimal => S(0x53, n), NumpadEnter => S(0x1C, e), NumpadEqual => S(0x59, n),
        AudioVolumeMute => Vk(0xAD), AudioVolumeDown => Vk(0xAE), AudioVolumeUp => Vk(0xAF),
        MediaTrackNext => Vk(0xB0), MediaTrackPrevious => Vk(0xB1), MediaStop => Vk(0xB2), MediaPlayPause => Vk(0xB3),
    })
}

/// Reverse lookup for keys captured by the Windows keyboard hook.
pub fn from_windows_scan(scan: u16, extended: bool) -> Option<Key> {
    Key::ALL.iter().copied().find(|k| to_windows(*k) == Some(WinKey::Scan(scan, extended)))
}

pub fn from_windows_vk(vk: u16) -> Option<Key> {
    Key::ALL.iter().copied().find(|k| to_windows(*k) == Some(WinKey::Vk(vk)))
}

/// macOS `kVK_*` code. Keys a Mac keyboard lacks map to their usual
/// stand-ins (PrintScreen→F13, ScrollLock→F14, Pause→F15, Insert→Help).
pub fn to_mac(k: Key) -> Option<u16> {
    use Key::*;
    Some(match k {
        KeyA => 0x00, KeyS => 0x01, KeyD => 0x02, KeyF => 0x03, KeyH => 0x04, KeyG => 0x05,
        KeyZ => 0x06, KeyX => 0x07, KeyC => 0x08, KeyV => 0x09, IntlBackslash => 0x0A, KeyB => 0x0B,
        KeyQ => 0x0C, KeyW => 0x0D, KeyE => 0x0E, KeyR => 0x0F, KeyY => 0x10, KeyT => 0x11,
        Digit1 => 0x12, Digit2 => 0x13, Digit3 => 0x14, Digit4 => 0x15, Digit6 => 0x16, Digit5 => 0x17,
        Equal => 0x18, Digit9 => 0x19, Digit7 => 0x1A, Minus => 0x1B, Digit8 => 0x1C, Digit0 => 0x1D,
        BracketRight => 0x1E, KeyO => 0x1F, KeyU => 0x20, BracketLeft => 0x21, KeyI => 0x22, KeyP => 0x23,
        Enter => 0x24, KeyL => 0x25, KeyJ => 0x26, Quote => 0x27, KeyK => 0x28, Semicolon => 0x29,
        Backslash => 0x2A, Comma => 0x2B, Slash => 0x2C, KeyN => 0x2D, KeyM => 0x2E, Period => 0x2F,
        Tab => 0x30, Space => 0x31, Backquote => 0x32, Backspace => 0x33, Escape => 0x35,
        MetaRight => 0x36, MetaLeft => 0x37, ShiftLeft => 0x38, CapsLock => 0x39, AltLeft => 0x3A,
        ControlLeft => 0x3B, ShiftRight => 0x3C, AltRight => 0x3D, ControlRight => 0x3E,
        F17 => 0x40, NumpadDecimal => 0x41, NumpadMultiply => 0x43, NumpadAdd => 0x45, NumLock => 0x47,
        AudioVolumeUp => 0x48, AudioVolumeDown => 0x49, AudioVolumeMute => 0x4A,
        NumpadDivide => 0x4B, NumpadEnter => 0x4C, NumpadSubtract => 0x4E, F18 => 0x4F, F19 => 0x50,
        NumpadEqual => 0x51, Numpad0 => 0x52, Numpad1 => 0x53, Numpad2 => 0x54, Numpad3 => 0x55,
        Numpad4 => 0x56, Numpad5 => 0x57, Numpad6 => 0x58, Numpad7 => 0x59, F20 => 0x5A,
        Numpad8 => 0x5B, Numpad9 => 0x5C,
        F5 => 0x60, F6 => 0x61, F7 => 0x62, F3 => 0x63, F8 => 0x64, F9 => 0x65, F11 => 0x67,
        F13 | PrintScreen => 0x69, F16 => 0x6A, F14 | ScrollLock => 0x6B, F10 => 0x6D, ContextMenu => 0x6E,
        F12 => 0x6F, F15 | Pause => 0x71, Insert => 0x72, Home => 0x73, PageUp => 0x74, Delete => 0x75,
        F4 => 0x76, End => 0x77, F2 => 0x78, PageDown => 0x79, F1 => 0x7A,
        ArrowLeft => 0x7B, ArrowRight => 0x7C, ArrowDown => 0x7D, ArrowUp => 0x7E,
        MediaPlayPause | MediaTrackNext | MediaTrackPrevious | MediaStop => return None,
    })
}

/// Reverse lookup for keys captured by the macOS event tap. Where two keys
/// share a code (F13/PrintScreen…), the real Mac key (F13) wins.
pub fn from_mac(code: u16) -> Option<Key> {
    Key::ALL.iter().copied().find(|k| to_mac(*k) == Some(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_codes_are_unique_and_reversible() {
        for k in Key::ALL {
            let w = to_windows(*k).unwrap();
            let back = match w {
                WinKey::Scan(s, e) => from_windows_scan(s, e),
                WinKey::Vk(v) => from_windows_vk(v),
            };
            assert_eq!(back, Some(*k), "{k:?}");
        }
    }

    #[test]
    fn mac_codes_reverse_to_mac_keys() {
        for k in Key::ALL {
            if let Some(c) = to_mac(*k) {
                let back = from_mac(c).unwrap();
                assert_eq!(to_mac(back), Some(c));
            }
        }
        assert_eq!(from_mac(0x00), Some(Key::KeyA));
        assert_eq!(from_mac(0x69), Some(Key::F13));
        assert_eq!(from_mac(0x37), Some(Key::MetaLeft));
    }
}
