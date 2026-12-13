//! Edge-crossing logic for the shared keyboard/mouse, independent of any OS.
//!
//! Each computer's screens are rectangles in its own pointer coordinates.
//! The other computer's screens are placed in the same space (the layout the
//! user arranged), and the pointer crosses wherever the two touch — like
//! moving between monitors of one computer.

use tether_proto::{Edge, Frame, InputEvent, Key};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn right(&self) -> f64 {
        self.x + self.w - 1.0
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h - 1.0
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn offset(&self, dx: f64, dy: f64) -> Rect {
        Rect { x: self.x + dx, y: self.y + dy, ..*self }
    }

    /// The point inside this rectangle nearest to (x, y), at least `inset`
    /// pixels from its sides.
    pub fn clamp(&self, x: f64, y: f64, inset: f64) -> (f64, f64) {
        let ix = inset.min((self.w - 1.0) / 2.0);
        let iy = inset.min((self.h - 1.0) / 2.0);
        (x.clamp(self.x + ix, self.right() - ix), y.clamp(self.y + iy, self.bottom() - iy))
    }

    fn distance(&self, x: f64, y: f64) -> f64 {
        let (cx, cy) = self.clamp(x, y, 0.0);
        (cx - x).hypot(cy - y)
    }

    /// Bounding box of several rectangles (the whole desktop).
    pub fn union(rects: &[Rect]) -> Option<Rect> {
        let first = *rects.first()?;
        let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.x + first.w, first.y + first.h);
        for r in &rects[1..] {
            x0 = x0.min(r.x);
            y0 = y0.min(r.y);
            x1 = x1.max(r.x + r.w);
            y1 = y1.max(r.y + r.h);
        }
        Some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    }
}

impl From<Frame> for Rect {
    fn from(f: Frame) -> Rect {
        Rect { x: f.x as f64, y: f.y as f64, w: f.w as f64, h: f.h as f64 }
    }
}

impl From<Rect> for Frame {
    fn from(r: Rect) -> Frame {
        Frame { x: r.x.round() as i32, y: r.y.round() as i32, w: r.w.round() as u32, h: r.h.round() as u32 }
    }
}

/// The point in `rects` nearest to (x, y), `inset` pixels inside a screen.
pub fn nearest_point(rects: &[Rect], x: f64, y: f64, inset: f64) -> (f64, f64) {
    rects
        .iter()
        .min_by(|a, b| a.distance(x, y).total_cmp(&b.distance(x, y)))
        .map(|r| r.clamp(x, y, inset))
        .unwrap_or((x, y))
}

/// Where to put the other computer's screens so they sit next to `edge` of
/// ours, centred. Returns the offset to add to their coordinates. Used for
/// settings made before screens could be arranged freely.
pub fn beside(edge: Edge, local: &[Rect], peer: &[Rect]) -> (f64, f64) {
    let (Some(l), Some(p)) = (Rect::union(local), Rect::union(peer)) else { return (0.0, 0.0) };
    let cx = l.x + (l.w - p.w) / 2.0 - p.x;
    let cy = l.y + (l.h - p.h) / 2.0 - p.y;
    let (dx, dy) = match edge {
        Edge::Right => (l.x + l.w - p.x, cy),
        Edge::Left => (l.x - p.w - p.x, cy),
        Edge::Bottom => (cx, l.y + l.h - p.y),
        Edge::Top => (cx, l.y - p.h - p.y),
    };
    (dx.round(), dy.round())
}

/// How far into the other screen the pointer lands, so it doesn't bounce back.
const INSET: f64 = 3.0;

/// If the pointer at (x, y), moving by (dx, dy), is pushing against the side
/// of a `here` screen that touches a `there` screen, where it lands there.
fn crossing(here: &[Rect], there: &[Rect], x: f64, y: f64, dx: f64, dy: f64) -> Option<(f64, f64)> {
    if !here.iter().any(|r| r.contains(x, y)) {
        // Some systems report the position before keeping it on screen.
        return there.iter().find(|r| r.contains(x, y)).map(|r| r.clamp(x, y, INSET));
    }
    let moving = dx != 0.0 || dy != 0.0;
    for (sx, sy) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
        if moving && sx * dx + sy * dy <= 0.0 {
            continue;
        }
        for step in 1..=3 {
            let (px, py) = (x + sx * step as f64, y + sy * step as f64);
            if here.iter().any(|r| r.contains(px, py)) {
                break;
            }
            if let Some(r) = there.iter().find(|r| r.contains(px, py)) {
                return Some(r.clamp(px + sx * INSET, py + sy * INSET, INSET));
            }
        }
    }
    None
}

/// What the local input hook saw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HookEvent {
    /// Pointer moved to (x, y) by (dx, dy).
    Move { x: f64, y: f64, dx: f64, dy: f64 },
    Input(InputEvent),
}

/// Pressing these together takes control back from the other machine.
pub const RETURN_HOTKEY: [Key; 3] = [Key::ControlLeft, Key::AltLeft, Key::Escape];
/// Ctrl+Alt+F1 also comes home, as in Mouse Without Borders.
pub const HOME_HOTKEY: [Key; 3] = [Key::ControlLeft, Key::AltLeft, Key::F1];
/// Ctrl+Alt+F2 jumps to the other computer without moving to the edge.
pub const SWITCH_HOTKEY: [Key; 3] = [Key::ControlLeft, Key::AltLeft, Key::F2];
/// Ctrl+Alt+L locks the pointer to this computer, or unlocks it.
pub const LOCK_HOTKEY: [Key; 3] = [Key::ControlLeft, Key::AltLeft, Key::KeyL];

/// How far from a screen corner a crossing is ignored, with `block_corners`.
pub const CORNER: f64 = 24.0;

/// A key that must be held for the pointer to cross.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrossModifier {
    #[default]
    None,
    Shift,
    Ctrl,
}

/// When the pointer may cross to the other computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CrossRules {
    pub modifier: CrossModifier,
    /// Ignore the last [`CORNER`] pixels of an edge, so flicking the pointer
    /// into a corner (hot corners, the Start button) doesn't cross.
    pub block_corners: bool,
}

/// Either side of a key (left or right) counts.
fn same_key(a: Key, b: Key) -> bool {
    let side = |k: Key| match k {
        Key::ControlRight => Key::ControlLeft,
        Key::AltRight => Key::AltLeft,
        Key::ShiftRight => Key::ShiftLeft,
        Key::MetaRight => Key::MetaLeft,
        k => k,
    };
    side(a) == side(b)
}

fn chord(held: &[Key], keys: &[Key]) -> bool {
    keys.iter().all(|k| held.iter().any(|h| same_key(*h, *k)))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Tell the peer the pointer is entering its screen at (x, y), in this
    /// computer's coordinates (the glue converts).
    Enter { x: f64, y: f64 },
    /// Send an input event to the peer.
    Forward(InputEvent),
    /// Start or stop swallowing local input.
    Grab(bool),
    /// Put the local pointer here.
    Warp(f64, f64),
    /// Control came back without the peer asking (hotkey); tell it.
    Leave,
    /// The pointer was locked to this computer (true) or unlocked.
    Locked(bool),
    /// Something is being dragged against the edge at (x, y) while a button
    /// is held (no crossing then). `vertical` says the edge runs up and down.
    /// Files dropped there can go across.
    EdgeDrag { x: f64, y: f64, vertical: bool },
    /// That drag ended or moved away from the edge.
    EdgeDragEnd,
}

/// The machine whose keyboard and mouse are being shared.
pub struct Controller {
    /// This computer's screens.
    pub local: Vec<Rect>,
    /// The other computer's screens, placed in this computer's coordinates.
    pub peer: Vec<Rect>,
    remote: bool,
    held: Vec<Key>,
    /// Pointer must leave the edge before it can cross again, so a cursor
    /// resting against the edge after returning doesn't bounce straight back.
    armed: bool,
    /// Where the pointer left, to put it back after the hotkey.
    left_at: (f64, f64),
    /// Mouse buttons held down here (no crossing while dragging).
    buttons: Vec<tether_proto::MouseButton>,
    /// A drag is against the edge: where the pointer is, and where it would
    /// land on the other computer.
    edge_drag: Option<((f64, f64), (f64, f64))>,
    /// Keys held here while not driving the other computer.
    local_held: Vec<Key>,
    /// Where the pointer last was here.
    pos: (f64, f64),
    /// Locked to this computer by the hotkey.
    locked: bool,
    /// A full-screen app is in front (no crossing).
    fullscreen: bool,
    pub rules: CrossRules,
}

impl Controller {
    pub fn new(local: Vec<Rect>, peer: Vec<Rect>) -> Self {
        Self {
            local,
            peer,
            remote: false,
            held: Vec::new(),
            armed: true,
            left_at: (0.0, 0.0),
            buttons: Vec::new(),
            edge_drag: None,
            local_held: Vec::new(),
            pos: (0.0, 0.0),
            locked: false,
            fullscreen: false,
            rules: CrossRules::default(),
        }
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
    }

    /// Say whether a full-screen app is in front here; while one is, the
    /// pointer doesn't cross at the edge (the switch hotkey still works).
    pub fn set_fullscreen(&mut self, on: bool) {
        self.fullscreen = on;
    }

    /// Whether the edge may be crossed at (x, y) right now.
    fn may_cross(&self, x: f64, y: f64) -> bool {
        if self.locked || self.fullscreen {
            return false;
        }
        let modifier_ok = match self.rules.modifier {
            CrossModifier::None => true,
            CrossModifier::Shift => self.local_held.iter().any(|k| same_key(*k, Key::ShiftLeft)),
            CrossModifier::Ctrl => self.local_held.iter().any(|k| same_key(*k, Key::ControlLeft)),
        };
        if !modifier_ok {
            return false;
        }
        if self.rules.block_corners {
            let near_corner = self.local.iter().any(|r| {
                let near_x = (x - r.x).abs() < CORNER || (x - r.right()).abs() < CORNER;
                let near_y = (y - r.y).abs() < CORNER || (y - r.bottom()).abs() < CORNER;
                near_x && near_y
            });
            if near_corner {
                return false;
            }
        }
        true
    }

    /// Go to the other computer now, landing in the middle of its first screen.
    fn jump_across(&mut self) -> Vec<Action> {
        let Some(target) = self.peer.first().copied() else { return vec![] };
        self.remote = true;
        self.armed = false;
        self.held.clear();
        self.edge_drag = None;
        self.left_at = nearest_point(&self.local, self.pos.0, self.pos.1, INSET);
        vec![Action::Grab(true), Action::Enter { x: target.x + target.w / 2.0, y: target.y + target.h / 2.0 }]
    }

    pub fn is_remote(&self) -> bool {
        self.remote
    }

    pub fn on_hook(&mut self, ev: HookEvent) -> Vec<Action> {
        if !self.remote {
            if let HookEvent::Move { x, y, .. } = ev {
                self.pos = (x, y);
            }
            match ev {
                HookEvent::Input(InputEvent::Key { key, down }) => {
                    if !down {
                        self.local_held.retain(|k| *k != key);
                        return vec![];
                    }
                    if !self.local_held.contains(&key) {
                        self.local_held.push(key);
                    }
                    if chord(&self.local_held, &LOCK_HOTKEY) {
                        self.locked = !self.locked;
                        return vec![Action::Locked(self.locked)];
                    }
                    if chord(&self.local_held, &SWITCH_HOTKEY) {
                        // The chord's keys go up over there; nothing stays held.
                        self.local_held.clear();
                        let mut out = self.jump_across();
                        out.push(Action::Forward(InputEvent::ReleaseAll));
                        return out;
                    }
                }
                HookEvent::Input(InputEvent::Button { button, down }) => {
                    self.buttons.retain(|b| *b != button);
                    if down {
                        self.buttons.push(button);
                    } else if self.buttons.is_empty() && self.edge_drag.take().is_some() {
                        return vec![Action::EdgeDragEnd];
                    }
                }
                // Held back here: locked, full screen, no modifier, a corner.
                HookEvent::Move { x, y, .. } if self.buttons.is_empty() && !self.may_cross(x, y) => {
                    self.armed = true;
                }
                HookEvent::Move { x, y, dx, dy } => match crossing(&self.local, &self.peer, x, y, dx, dy) {
                    None => {
                        self.armed = true;
                        // Moving along the edge doesn't count as leaving it.
                        let near = self.edge_drag.map(|((ex, ey), _)| (ex - x).abs().max((ey - y).abs()) < 40.0).unwrap_or(false);
                        if !near && self.edge_drag.take().is_some() {
                            return vec![Action::EdgeDragEnd];
                        }
                    }
                    // Like moving a window between monitors: dragging stays here.
                    Some(to) if !self.buttons.is_empty() => {
                        if self.buttons == [tether_proto::MouseButton::Left] && self.edge_drag.is_none() {
                            self.edge_drag = Some(((x, y), to));
                            return vec![Action::EdgeDrag { x, y, vertical: (to.0 - x).abs() > (to.1 - y).abs() }];
                        }
                    }
                    Some((px, py)) if self.armed => {
                        self.remote = true;
                        self.armed = false;
                        self.held.clear();
                        self.left_at = nearest_point(&self.local, x, y, INSET);
                        return vec![Action::Grab(true), Action::Enter { x: px, y: py }];
                    }
                    Some(_) => {}
                },
                _ => {}
            }
            return vec![];
        }
        match ev {
            HookEvent::Move { dx, dy, .. } => {
                if dx == 0.0 && dy == 0.0 {
                    return vec![];
                }
                vec![Action::Forward(InputEvent::MouseDelta { dx: dx.round() as i32, dy: dy.round() as i32 })]
            }
            HookEvent::Input(InputEvent::Key { key, down }) => {
                if down {
                    if !self.held.contains(&key) {
                        self.held.push(key);
                    }
                    if chord(&self.held, &RETURN_HOTKEY) || chord(&self.held, &HOME_HOTKEY) {
                        let mut out = vec![Action::Forward(InputEvent::ReleaseAll), Action::Leave];
                        out.extend(self.come_back(self.left_at));
                        return out;
                    }
                } else {
                    self.held.retain(|k| *k != key);
                }
                vec![Action::Forward(InputEvent::Key { key, down })]
            }
            HookEvent::Input(e) => vec![Action::Forward(e)],
        }
    }

    /// Files were dropped on the edge during a drag: go across with them.
    /// Empty if no drag is against the edge.
    pub fn drop_across(&mut self) -> Vec<Action> {
        let Some(((x, y), (px, py))) = self.edge_drag.take() else { return vec![] };
        if self.remote {
            return vec![];
        }
        self.remote = true;
        self.armed = false;
        self.held.clear();
        // The button is still down here; its release goes across harmlessly.
        self.buttons.clear();
        self.left_at = nearest_point(&self.local, x, y, INSET);
        vec![Action::EdgeDragEnd, Action::Grab(true), Action::Enter { x: px, y: py }]
    }

    /// The peer handed control back; the pointer left it at (x, y) in this
    /// computer's coordinates.
    pub fn on_peer_leave(&mut self, x: f64, y: f64) -> Vec<Action> {
        if !self.remote {
            return vec![];
        }
        self.come_back(nearest_point(&self.local, x, y, INSET))
    }

    /// The peer went away: take control back where the pointer left.
    pub fn on_peer_gone(&mut self) -> Vec<Action> {
        if !self.remote {
            return vec![];
        }
        self.come_back(self.left_at)
    }

    fn come_back(&mut self, (x, y): (f64, f64)) -> Vec<Action> {
        self.remote = false;
        self.local_held.clear();
        self.held.clear();
        self.buttons.clear();
        vec![Action::Grab(false), Action::Warp(x, y)]
    }
}

/// The machine receiving the shared keyboard and mouse.
pub struct Receiver {
    /// This computer's screens.
    pub local: Vec<Rect>,
    /// The controlling computer's screens, in this computer's coordinates.
    home: Vec<Rect>,
    active: bool,
}

impl Receiver {
    pub fn new(local: Vec<Rect>) -> Self {
        Self { local, home: Vec::new(), active: false }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Returns where to put the pointer.
    pub fn on_enter(&mut self, x: f64, y: f64, home: Vec<Rect>) -> (f64, f64) {
        self.active = true;
        self.home = home;
        nearest_point(&self.local, x, y, INSET)
    }

    /// Call after applying a `MouseDelta` with the new pointer position.
    /// Returns where the pointer went (in this computer's coordinates) when
    /// it was pushed into the controlling computer's screens.
    pub fn after_move(&mut self, x: f64, y: f64, dx: i32, dy: i32) -> Option<(f64, f64)> {
        if !self.active || (dx == 0 && dy == 0) {
            return None;
        }
        let p = crossing(&self.local, &self.home, x, y, dx as f64, dy as f64)?;
        self.active = false;
        Some(p)
    }

    pub fn stop(&mut self) {
        self.active = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    fn screen() -> Rect {
        r(0.0, 0.0, 1920.0, 1080.0)
    }

    fn mv(x: f64, y: f64) -> HookEvent {
        HookEvent::Move { x, y, dx: 0.0, dy: 0.0 }
    }

    fn push(x: f64, y: f64, dx: f64, dy: f64) -> HookEvent {
        HookEvent::Move { x, y, dx, dy }
    }

    fn enter_point(a: &[Action]) -> (f64, f64) {
        assert_eq!(a[0], Action::Grab(true));
        match a[1] {
            Action::Enter { x, y } => (x, y),
            ref o => panic!("{o:?}"),
        }
    }

    #[test]
    fn crossing_right_edge_enters_peer_from_left() {
        // A Mac laptop to the right, a bit lower.
        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 200.0, 1512.0, 982.0)]);
        assert!(c.on_hook(mv(1000.0, 540.0)).is_empty());
        let (x, y) = enter_point(&c.on_hook(push(1919.0, 540.0, 4.0, 0.0)));
        assert_eq!((x, y), (1923.0, 540.0));
        assert!(c.is_remote());
        let a = c.on_hook(push(960.0, 540.0, 5.0, -2.0));
        assert_eq!(a, vec![Action::Forward(InputEvent::MouseDelta { dx: 5, dy: -2 })]);
    }

    #[test]
    fn no_crossing_where_screens_dont_touch() {
        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 200.0, 1512.0, 600.0)]);
        // Above the other computer's screen: the edge is a wall, as with monitors.
        assert!(c.on_hook(push(1919.0, 100.0, 5.0, 0.0)).is_empty());
        assert!(c.on_hook(push(1919.0, 900.0, 5.0, 0.0)).is_empty());
        // Moving along the edge, not into it.
        assert!(c.on_hook(push(1919.0, 500.0, 0.0, 5.0)).is_empty());
        assert!(!c.is_remote());
        assert!(!c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
    }

    #[test]
    fn crossing_between_uneven_monitors() {
        // Two local monitors side by side, the right one taller, peer above the right one.
        let local = vec![screen(), r(1920.0, -360.0, 2560.0, 1440.0)];
        let peer = vec![r(2400.0, -1260.0, 1600.0, 900.0)];
        let mut c = Controller::new(local, peer);
        // Moving between local monitors never crosses.
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
        // Top of the left monitor: nothing above it.
        assert!(c.on_hook(push(500.0, 0.0, 0.0, -5.0)).is_empty());
        // Top of the right monitor under the peer's screen.
        let (x, y) = enter_point(&c.on_hook(push(3000.0, -360.0, 0.0, -5.0)));
        assert_eq!((x, y), (3000.0, -364.0));
    }

    #[test]
    fn reported_off_screen_position_counts() {
        let mut c = Controller::new(vec![screen()], vec![r(-1440.0, 0.0, 1440.0, 900.0)]);
        let (x, y) = enter_point(&c.on_hook(mv(-2.0, 300.0)));
        assert_eq!((x, y), (-4.0, 300.0));
    }

    #[test]
    fn peer_leave_returns_control_and_requires_rearm() {
        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 0.0, 1920.0, 1080.0)]);
        c.on_hook(push(1919.0, 100.0, 1.0, 0.0));
        let a = c.on_peer_leave(1919.0, 270.0);
        assert_eq!(a, vec![Action::Grab(false), Action::Warp(1916.0, 270.0)]);
        assert!(!c.is_remote());
        // Still at the edge: must not bounce back immediately.
        assert!(c.on_hook(mv(1919.0, 270.0)).is_empty());
        c.on_hook(mv(1800.0, 270.0));
        assert!(!c.on_hook(mv(1919.0, 270.0)).is_empty());
    }

    #[test]
    fn hotkey_returns_control_where_it_left() {
        let mut c = Controller::new(vec![screen()], vec![r(-1920.0, 0.0, 1920.0, 1080.0)]);
        c.on_hook(push(0.0, 10.0, -3.0, 0.0));
        let mut last = vec![];
        for k in RETURN_HOTKEY {
            last = c.on_hook(HookEvent::Input(InputEvent::Key { key: k, down: true }));
        }
        assert!(last.contains(&Action::Leave));
        assert!(last.contains(&Action::Warp(3.0, 10.0)));
        assert!(!c.is_remote());
    }

    #[test]
    fn receiver_hands_back_where_home_screens_are() {
        let mut r0 = Receiver::new(vec![r(0.0, 0.0, 1512.0, 982.0)]);
        // The controller's screen sits to the left, a bit higher.
        let home = vec![r(-1920.0, -200.0, 1920.0, 1080.0)];
        assert_eq!(r0.on_enter(-1.0, 500.0, home), (3.0, 500.0));
        assert_eq!(r0.after_move(100.0, 500.0, -10, 0), None);
        // At the left edge but moving right: stay.
        assert_eq!(r0.after_move(0.0, 500.0, 4, 0), None);
        // Left edge below the controller's screen: a wall.
        assert_eq!(r0.after_move(0.0, 950.0, -4, 0), None);
        assert_eq!(r0.after_move(0.0, 540.0, -4, 0), Some((-4.0, 540.0)));
        assert!(!r0.is_active());
    }

    #[test]
    fn a_round_trip_through_both_sides() {
        // PC on the left, Mac on the right; the Mac's own coordinates start at 0.
        let pc = vec![screen()];
        let mac = vec![r(0.0, 0.0, 1512.0, 982.0)];
        let (dx, dy) = beside(Edge::Right, &pc, &mac);
        assert_eq!((dx, dy), (1920.0, 49.0));
        let mac_in_pc: Vec<Rect> = mac.iter().map(|m| m.offset(dx, dy)).collect();
        let pc_in_mac: Vec<Rect> = pc.iter().map(|p| p.offset(-dx, -dy)).collect();

        let mut c = Controller::new(pc, mac_in_pc);
        let mut rcv = Receiver::new(mac);
        let (x, y) = enter_point(&c.on_hook(push(1919.0, 600.0, 2.0, 0.0)));
        let (mx, my) = rcv.on_enter(x - dx, y - dy, pc_in_mac);
        assert_eq!((mx, my), (3.0, 551.0));
        let back = rcv.after_move(0.0, 551.0, -2, 0).unwrap();
        let a = c.on_peer_leave(back.0 + dx, back.1 + dy);
        assert_eq!(a, vec![Action::Grab(false), Action::Warp(1916.0, 600.0)]);
    }

    #[test]
    fn beside_centres_on_every_edge() {
        let l = [screen()];
        let p = [r(100.0, 100.0, 1000.0, 500.0)];
        assert_eq!(beside(Edge::Left, &l, &p), (-1100.0, 190.0));
        assert_eq!(beside(Edge::Top, &l, &p), (360.0, -600.0));
        assert_eq!(beside(Edge::Bottom, &l, &p), (360.0, 980.0));
    }

    #[test]
    fn union_of_displays() {
        let u = Rect::union(&[screen(), r(1920.0, -200.0, 1440.0, 900.0)]).unwrap();
        assert_eq!(u, r(0.0, -200.0, 3360.0, 1280.0));
    }

    fn button(down: bool) -> HookEvent {
        HookEvent::Input(InputEvent::Button { button: tether_proto::MouseButton::Left, down })
    }

    #[test]
    fn dragging_stays_here_and_files_can_go_across() {
        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 0.0, 1512.0, 982.0)]);
        c.on_hook(mv(1000.0, 500.0));
        c.on_hook(button(true));
        // Dragging something to the edge doesn't cross; it offers a drop spot.
        let a = c.on_hook(push(1919.0, 500.0, 5.0, 0.0));
        assert_eq!(a, vec![Action::EdgeDrag { x: 1919.0, y: 500.0, vertical: true }]);
        assert!(c.on_hook(push(1919.0, 510.0, 5.0, 1.0)).is_empty());
        assert!(!c.is_remote());
        // Dropping files there goes across where the pointer is.
        let a = c.drop_across();
        assert_eq!(a, vec![Action::EdgeDragEnd, Action::Grab(true), Action::Enter { x: 1923.0, y: 500.0 }]);
        assert!(c.is_remote());
        assert!(c.drop_across().is_empty());
        // The button's release is forwarded like any other input.
        assert_eq!(c.on_hook(button(false)), vec![Action::Forward(InputEvent::Button { button: tether_proto::MouseButton::Left, down: false })]);
    }

    #[test]
    fn a_drag_that_ends_or_leaves_the_edge_hides_the_drop_spot() {
        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 0.0, 1512.0, 982.0)]);
        c.on_hook(button(true));
        assert!(!c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
        assert_eq!(c.on_hook(button(false)), vec![Action::EdgeDragEnd]);
        // Released: crossing works again.
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).contains(&Action::Grab(true)));

        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 0.0, 1512.0, 982.0)]);
        c.on_hook(button(true));
        c.on_hook(push(1919.0, 500.0, 5.0, 0.0));
        assert_eq!(c.on_hook(push(1700.0, 500.0, -50.0, 0.0)), vec![Action::EdgeDragEnd]);
        assert!(c.drop_across().is_empty());
        // Right-button drags don't offer a drop spot, and don't cross.
        let mut c = Controller::new(vec![screen()], vec![r(1920.0, 0.0, 1512.0, 982.0)]);
        c.on_hook(HookEvent::Input(InputEvent::Button { button: tether_proto::MouseButton::Right, down: true }));
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
    }

    fn key(k: Key, down: bool) -> HookEvent {
        HookEvent::Input(InputEvent::Key { key: k, down })
    }

    fn two_screens() -> Controller {
        Controller::new(vec![screen()], vec![r(1920.0, 0.0, 1920.0, 1080.0)])
    }

    #[test]
    fn lock_hotkey_keeps_the_pointer_here() {
        let mut c = two_screens();
        for k in LOCK_HOTKEY {
            let a = c.on_hook(key(k, true));
            if k == Key::KeyL {
                assert_eq!(a, vec![Action::Locked(true)]);
            }
        }
        for k in LOCK_HOTKEY {
            c.on_hook(key(k, false));
        }
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
        assert!(!c.is_remote());
        // Unlocking lets it cross again.
        for k in LOCK_HOTKEY {
            c.on_hook(key(k, true));
        }
        assert!(!c.is_locked());
        for k in LOCK_HOTKEY {
            c.on_hook(key(k, false));
        }
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).contains(&Action::Grab(true)));
    }

    #[test]
    fn switch_hotkey_jumps_to_the_middle_and_f1_comes_home() {
        let mut c = two_screens();
        c.on_hook(mv(300.0, 400.0));
        let mut out = vec![];
        for k in SWITCH_HOTKEY {
            out = c.on_hook(key(k, true));
        }
        assert!(c.is_remote());
        assert!(out.contains(&Action::Enter { x: 2880.0, y: 540.0 }));
        let mut back = vec![];
        for k in HOME_HOTKEY {
            back = c.on_hook(key(k, true));
        }
        assert!(!c.is_remote());
        assert!(back.contains(&Action::Leave));
        assert!(back.contains(&Action::Warp(300.0, 400.0)));
    }

    #[test]
    fn modifier_full_screen_and_corners_hold_the_pointer_back() {
        let mut c = two_screens();
        c.rules.modifier = CrossModifier::Shift;
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
        c.on_hook(key(Key::ShiftRight, true));
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).contains(&Action::Grab(true)));

        let mut c = two_screens();
        c.set_fullscreen(true);
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).is_empty());
        c.set_fullscreen(false);

        c.rules.block_corners = true;
        assert!(c.on_hook(push(1919.0, 5.0, 5.0, 0.0)).is_empty());
        assert!(c.on_hook(push(1919.0, 500.0, 5.0, 0.0)).contains(&Action::Grab(true)));
    }
}
