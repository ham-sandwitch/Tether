//! Platform-neutral input events.
//!
//! Keys are *physical* keys, named after the W3C `KeyboardEvent.code` values,
//! so a key press maps to the same physical key on the other machine whatever
//! its keyboard layout.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Absolute pointer position, normalized to 0..1 of the target display.
    MouseMove { x: f32, y: f32 },
    /// Relative pointer motion in pixels (used by the KVM).
    MouseDelta { dx: i32, dy: i32 },
    Button { button: MouseButton, down: bool },
    /// Scroll in "lines" (positive y = up, positive x = right).
    Scroll { dx: f32, dy: f32 },
    Key { key: Key, down: bool },
    /// Release every pressed key and button (sent when a session ends or focus is lost).
    ReleaseAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

macro_rules! keys {
    ($($k:ident),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum Key { $($k),* }
        impl Key {
            pub const ALL: &'static [Key] = &[$(Key::$k),*];
            /// The W3C `KeyboardEvent.code` name.
            pub fn code(self) -> &'static str {
                match self { $(Key::$k => stringify!($k)),* }
            }
            pub fn from_code(s: &str) -> Option<Key> {
                match s { $(stringify!($k) => Some(Key::$k),)* _ => None }
            }
        }
    };
}

keys!(
    KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
    KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9,
    F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
    F13, F14, F15, F16, F17, F18, F19, F20,
    Escape, Tab, CapsLock, Space, Enter, Backspace, Delete, Insert,
    Home, End, PageUp, PageDown,
    ArrowLeft, ArrowRight, ArrowUp, ArrowDown,
    ShiftLeft, ShiftRight, ControlLeft, ControlRight, AltLeft, AltRight,
    MetaLeft, MetaRight, // Windows key / Command key
    ContextMenu,
    Minus, Equal, BracketLeft, BracketRight, Backslash, Semicolon, Quote,
    Backquote, Comma, Period, Slash, IntlBackslash,
    PrintScreen, ScrollLock, Pause, NumLock,
    Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
    NumpadAdd, NumpadSubtract, NumpadMultiply, NumpadDivide, NumpadDecimal, NumpadEnter, NumpadEqual,
    AudioVolumeMute, AudioVolumeDown, AudioVolumeUp,
    MediaPlayPause, MediaTrackNext, MediaTrackPrevious, MediaStop,
);

impl Key {
    pub fn is_modifier(self) -> bool {
        matches!(
            self,
            Key::ShiftLeft
                | Key::ShiftRight
                | Key::ControlLeft
                | Key::ControlRight
                | Key::AltLeft
                | Key::AltRight
                | Key::MetaLeft
                | Key::MetaRight
        )
    }

    /// Swap Control and Meta (Cmd/Win). Used when controlling a Mac from
    /// Windows or the other way round, so shortcuts like copy/paste keep
    /// working with the user's muscle memory.
    pub fn swap_ctrl_meta(self) -> Key {
        match self {
            Key::ControlLeft => Key::MetaLeft,
            Key::ControlRight => Key::MetaRight,
            Key::MetaLeft => Key::ControlLeft,
            Key::MetaRight => Key::ControlRight,
            k => k,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_names_roundtrip() {
        for k in Key::ALL {
            assert_eq!(Key::from_code(k.code()), Some(*k));
        }
        assert_eq!(Key::from_code("KeyA"), Some(Key::KeyA));
        assert_eq!(Key::from_code("Nope"), None);
    }

    #[test]
    fn swap_is_involution() {
        for k in Key::ALL {
            assert_eq!(k.swap_ctrl_meta().swap_ctrl_meta(), *k);
        }
    }
}
