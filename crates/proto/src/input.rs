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

/// Logical modifiers, independent of the left/right key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Mods {
    ctrl: bool,
    alt: bool,
    meta: bool,
    shift: bool,
}

impl Mods {
    const NONE: Mods = Mods { ctrl: false, alt: false, meta: false, shift: false };
    const CTRL: Mods = Mods { ctrl: true, ..Mods::NONE };
    const ALT: Mods = Mods { alt: true, ..Mods::NONE };
    const META: Mods = Mods { meta: true, ..Mods::NONE };

    fn without_shift(self) -> Mods {
        Mods { shift: false, ..self }
    }

    fn set(&mut self, key: Key, down: bool) -> bool {
        let slot = match key {
            Key::ControlLeft | Key::ControlRight => &mut self.ctrl,
            Key::AltLeft | Key::AltRight => &mut self.alt,
            Key::MetaLeft | Key::MetaRight => &mut self.meta,
            Key::ShiftLeft | Key::ShiftRight => &mut self.shift,
            _ => return false,
        };
        *slot = down;
        true
    }
}

/// How keyboard shortcuts are translated between two computers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShortcutMap {
    /// Keys go across unchanged.
    AsIs,
    /// A Windows keyboard controlling a Mac.
    WindowsToMac,
    /// A Mac keyboard controlling Windows.
    MacToWindows,
}

impl ShortcutMap {
    /// Natural shortcuts between these two systems (`AsIs` when they match).
    pub fn natural(from: crate::Os, to: crate::Os) -> ShortcutMap {
        use crate::Os;
        match (from, to) {
            (Os::Windows | Os::Linux, Os::MacOs) => ShortcutMap::WindowsToMac,
            (Os::MacOs, Os::Windows | Os::Linux) => ShortcutMap::MacToWindows,
            _ => ShortcutMap::AsIs,
        }
    }
}

/// A shortcut that becomes a different one on the other system, e.g.
/// Ctrl+← (word left on Windows) becomes Option+← on a Mac.
struct Rule {
    /// Modifiers held on the sending side (Shift is passed through).
    from: Mods,
    key: Key,
    /// Modifiers and key to press on the receiving side.
    to: Mods,
    to_key: Key,
    /// Keep the receiving modifiers held while the sending ones stay down,
    /// so Alt+Tab, Tab, Tab walks the app switcher.
    sticky: bool,
}

const fn rule(from: Mods, key: Key, to: Mods, to_key: Key) -> Rule {
    Rule { from, key, to, to_key, sticky: false }
}

const WINDOWS_TO_MAC: &[Rule] = &[
    rule(Mods::CTRL, Key::ArrowLeft, Mods::ALT, Key::ArrowLeft),
    rule(Mods::CTRL, Key::ArrowRight, Mods::ALT, Key::ArrowRight),
    rule(Mods::CTRL, Key::Backspace, Mods::ALT, Key::Backspace),
    rule(Mods::CTRL, Key::Delete, Mods::ALT, Key::Delete),
    rule(Mods::NONE, Key::Home, Mods::META, Key::ArrowLeft),
    rule(Mods::NONE, Key::End, Mods::META, Key::ArrowRight),
    rule(Mods::CTRL, Key::Home, Mods::META, Key::ArrowUp),
    rule(Mods::CTRL, Key::End, Mods::META, Key::ArrowDown),
    Rule { from: Mods::ALT, key: Key::Tab, to: Mods::META, to_key: Key::Tab, sticky: true },
    rule(Mods::ALT, Key::F4, Mods::META, Key::KeyQ),
];

const MAC_TO_WINDOWS: &[Rule] = &[
    rule(Mods::META, Key::ArrowLeft, Mods::NONE, Key::Home),
    rule(Mods::META, Key::ArrowRight, Mods::NONE, Key::End),
    rule(Mods::META, Key::ArrowUp, Mods::CTRL, Key::Home),
    rule(Mods::META, Key::ArrowDown, Mods::CTRL, Key::End),
    rule(Mods::ALT, Key::ArrowLeft, Mods::CTRL, Key::ArrowLeft),
    rule(Mods::ALT, Key::ArrowRight, Mods::CTRL, Key::ArrowRight),
    rule(Mods::ALT, Key::Backspace, Mods::CTRL, Key::Backspace),
    rule(Mods::ALT, Key::Delete, Mods::CTRL, Key::Delete),
    Rule { from: Mods::META, key: Key::Tab, to: Mods::ALT, to_key: Key::Tab, sticky: true },
    rule(Mods::META, Key::KeyQ, Mods::ALT, Key::F4),
];

/// Translates key events so shortcuts work the way the person's hands
/// expect on the other system: Ctrl+C on a PC keyboard is Cmd+C on the Mac,
/// Home goes to the start of the line, Alt+Tab switches apps, and so on.
///
/// Modifiers on the receiving side are always derived from the ones held
/// on the sending side, so nothing is left stuck down.
pub struct ShortcutMapper {
    map: ShortcutMap,
    /// Held on the sending side.
    src: Mods,
    /// Pressed on the receiving side.
    dst: Mods,
    /// Sending-side key -> the key pressed for it on the receiving side.
    active: Vec<(Key, Key)>,
    /// A sticky rule's receiving modifiers, held until the sending
    /// modifiers change.
    sticky: Option<(Mods, Mods)>,
}

impl ShortcutMapper {
    pub fn new(map: ShortcutMap) -> Self {
        Self { map, src: Mods::NONE, dst: Mods::NONE, active: Vec::new(), sticky: None }
    }

    pub fn map_kind(&self) -> ShortcutMap {
        self.map
    }

    /// The receiving-side modifiers for the sending-side ones.
    fn base(&self, m: Mods) -> Mods {
        match self.map {
            ShortcutMap::AsIs => m,
            // Ctrl and Cmd/Win trade places; Alt is Option.
            ShortcutMap::WindowsToMac | ShortcutMap::MacToWindows => Mods { ctrl: m.meta, meta: m.ctrl, ..m },
        }
    }

    fn rules(&self) -> &'static [Rule] {
        match self.map {
            ShortcutMap::AsIs => &[],
            ShortcutMap::WindowsToMac => WINDOWS_TO_MAC,
            ShortcutMap::MacToWindows => MAC_TO_WINDOWS,
        }
    }

    /// Press and release modifiers so the receiving side holds `want`.
    fn sync(&mut self, want: Mods, out: &mut Vec<InputEvent>) {
        let pairs = [
            (self.dst.ctrl, want.ctrl, Key::ControlLeft),
            (self.dst.alt, want.alt, Key::AltLeft),
            (self.dst.meta, want.meta, Key::MetaLeft),
            (self.dst.shift, want.shift, Key::ShiftLeft),
        ];
        // Release before pressing, so the combination never has extra keys.
        for (have, wanted, key) in pairs {
            if have && !wanted {
                out.push(InputEvent::Key { key, down: false });
            }
        }
        for (have, wanted, key) in pairs {
            if !have && wanted {
                out.push(InputEvent::Key { key, down: true });
            }
        }
        self.dst = want;
    }

    fn resting(&self) -> Mods {
        match self.sticky {
            Some((_, to)) => Mods { shift: self.src.shift, ..to },
            None => self.base(self.src),
        }
    }

    /// Translate one event into what to send.
    pub fn map(&mut self, ev: InputEvent) -> Vec<InputEvent> {
        if self.map == ShortcutMap::AsIs {
            return vec![ev];
        }
        let mut out = Vec::new();
        match ev {
            InputEvent::ReleaseAll => {
                *self = ShortcutMapper::new(self.map);
                out.push(InputEvent::ReleaseAll);
            }
            InputEvent::Key { key, down } if key.is_modifier() => {
                self.src.set(key, down);
                if let Some((held, _)) = self.sticky {
                    if self.src.without_shift() != held {
                        self.sticky = None;
                    }
                }
                let want = self.resting();
                self.sync(want, &mut out);
            }
            InputEvent::Key { key, down: true } => {
                if let Some(&(_, sent)) = self.active.iter().find(|(k, _)| *k == key) {
                    // Auto-repeat: repeat what was pressed.
                    out.push(InputEvent::Key { key: sent, down: true });
                    return out;
                }
                let held = self.src.without_shift();
                let rule = self.rules().iter().find(|r| r.key == key && r.from == held);
                match rule {
                    Some(r) => {
                        let want = Mods { shift: self.src.shift, ..r.to };
                        if r.sticky {
                            self.sticky = Some((held, r.to));
                        }
                        self.sync(want, &mut out);
                        out.push(InputEvent::Key { key: r.to_key, down: true });
                        self.active.push((key, r.to_key));
                    }
                    None => {
                        let want = self.resting();
                        self.sync(want, &mut out);
                        out.push(InputEvent::Key { key, down: true });
                        self.active.push((key, key));
                    }
                }
            }
            InputEvent::Key { key, down: false } => {
                let sent = match self.active.iter().position(|(k, _)| *k == key) {
                    Some(i) => self.active.remove(i).1,
                    None => key,
                };
                out.push(InputEvent::Key { key: sent, down: false });
                let want = self.resting();
                self.sync(want, &mut out);
            }
            other => out.push(other),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(m: &mut ShortcutMapper, keys: &[(Key, bool)]) -> Vec<(Key, bool)> {
        keys.iter()
            .flat_map(|&(key, down)| m.map(InputEvent::Key { key, down }))
            .map(|e| match e {
                InputEvent::Key { key, down } => (key, down),
                e => panic!("{e:?}"),
            })
            .collect()
    }

    use Key::*;

    #[test]
    fn copy_paste_uses_command_on_a_mac() {
        let mut m = ShortcutMapper::new(ShortcutMap::WindowsToMac);
        let out = press(&mut m, &[(ControlLeft, true), (KeyC, true), (KeyC, false), (ControlLeft, false)]);
        assert_eq!(out, [(MetaLeft, true), (KeyC, true), (KeyC, false), (MetaLeft, false)]);
        let mut m = ShortcutMapper::new(ShortcutMap::MacToWindows);
        let out = press(&mut m, &[(MetaLeft, true), (KeyV, true), (KeyV, false), (MetaLeft, false)]);
        assert_eq!(out, [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
    }

    #[test]
    fn word_jumps_and_line_ends() {
        let mut m = ShortcutMapper::new(ShortcutMap::WindowsToMac);
        // Ctrl+Shift+← selects a word: Option+Shift+← on the Mac.
        let out = press(&mut m, &[(ControlLeft, true), (ShiftLeft, true), (ArrowLeft, true), (ArrowLeft, false)]);
        assert_eq!(
            out,
            [(MetaLeft, true), (ShiftLeft, true), (MetaLeft, false), (AltLeft, true), (ArrowLeft, true), (ArrowLeft, false), (AltLeft, false), (MetaLeft, true)]
        );
        // Ctrl is still held: Ctrl+C is still copy.
        assert_eq!(press(&mut m, &[(KeyC, true)]), [(KeyC, true)]);
        let mut m = ShortcutMapper::new(ShortcutMap::WindowsToMac);
        assert_eq!(press(&mut m, &[(End, true), (End, false)]), [(MetaLeft, true), (ArrowRight, true), (ArrowRight, false), (MetaLeft, false)]);
        let mut m = ShortcutMapper::new(ShortcutMap::MacToWindows);
        assert_eq!(
            press(&mut m, &[(MetaLeft, true), (ArrowLeft, true), (ArrowLeft, false), (MetaLeft, false)]),
            [(ControlLeft, true), (ControlLeft, false), (Home, true), (Home, false), (ControlLeft, true), (ControlLeft, false)]
        );
    }

    #[test]
    fn app_switcher_stays_open_while_cycling() {
        let mut m = ShortcutMapper::new(ShortcutMap::WindowsToMac);
        let out = press(&mut m, &[(AltLeft, true), (Tab, true), (Tab, false), (Tab, true), (Tab, false), (AltLeft, false)]);
        assert_eq!(
            out,
            [(AltLeft, true), (AltLeft, false), (MetaLeft, true), (Tab, true), (Tab, false), (Tab, true), (Tab, false), (MetaLeft, false)]
        );
        let mut m = ShortcutMapper::new(ShortcutMap::MacToWindows);
        assert_eq!(
            press(&mut m, &[(MetaLeft, true), (KeyQ, true), (KeyQ, false), (MetaLeft, false)]),
            [(ControlLeft, true), (ControlLeft, false), (AltLeft, true), (F4, true), (F4, false), (AltLeft, false), (ControlLeft, true), (ControlLeft, false)]
        );
    }

    #[test]
    fn nothing_stays_stuck() {
        for map in [ShortcutMap::WindowsToMac, ShortcutMap::MacToWindows] {
            let mut m = ShortcutMapper::new(map);
            // Mash keys in an awkward order, then let go of everything.
            let seq = [(ControlLeft, true), (AltLeft, true), (Tab, true), (ArrowLeft, true), (ControlLeft, false), (Tab, false), (ShiftLeft, true), (Home, true), (AltLeft, false), (ArrowLeft, false), (Home, false), (ShiftLeft, false)];
            let mut down = std::collections::HashSet::new();
            for (key, d) in press(&mut m, &seq) {
                if d { down.insert(key); } else { down.remove(&key); }
            }
            assert!(down.is_empty(), "{map:?}: still down {down:?}");
        }
    }

    #[test]
    fn same_system_is_untouched() {
        let mut m = ShortcutMapper::new(ShortcutMap::natural(crate::Os::Windows, crate::Os::Windows));
        assert_eq!(press(&mut m, &[(ControlLeft, true), (ArrowLeft, true)]), [(ControlLeft, true), (ArrowLeft, true)]);
        assert_eq!(ShortcutMap::natural(crate::Os::Windows, crate::Os::MacOs), ShortcutMap::WindowsToMac);
    }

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
