//! Edge-crossing logic for the shared keyboard/mouse, independent of any OS.

use tether_proto::{Edge, InputEvent, Key};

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

    /// Fraction (0..1) along `edge` for point (x, y).
    pub fn along(&self, edge: Edge, x: f64, y: f64) -> f32 {
        let f = match edge {
            Edge::Left | Edge::Right => (y - self.y) / self.h.max(1.0),
            Edge::Top | Edge::Bottom => (x - self.x) / self.w.max(1.0),
        };
        f.clamp(0.0, 1.0) as f32
    }

    /// The point just inside `edge` at fraction `pos`, `inset` pixels in.
    pub fn point_on(&self, edge: Edge, pos: f32, inset: f64) -> (f64, f64) {
        let p = pos.clamp(0.0, 1.0) as f64;
        match edge {
            Edge::Left => (self.x + inset, self.y + p * (self.h - 1.0)),
            Edge::Right => (self.right() - inset, self.y + p * (self.h - 1.0)),
            Edge::Top => (self.x + p * (self.w - 1.0), self.y + inset),
            Edge::Bottom => (self.x + p * (self.w - 1.0), self.bottom() - inset),
        }
    }

    pub fn at_edge(&self, edge: Edge, x: f64, y: f64) -> bool {
        match edge {
            Edge::Left => x <= self.x,
            Edge::Right => x >= self.right(),
            Edge::Top => y <= self.y,
            Edge::Bottom => y >= self.bottom(),
        }
    }
}

pub fn opposite(e: Edge) -> Edge {
    match e {
        Edge::Left => Edge::Right,
        Edge::Right => Edge::Left,
        Edge::Top => Edge::Bottom,
        Edge::Bottom => Edge::Top,
    }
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

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Tell the peer the pointer is entering its screen at `edge`, `pos`.
    Enter { edge: Edge, pos: f32 },
    /// Send an input event to the peer.
    Forward(InputEvent),
    /// Start or stop swallowing local input.
    Grab(bool),
    /// Put the local pointer here.
    Warp(f64, f64),
    /// Control came back without the peer asking (hotkey); tell it.
    Leave,
}

/// The machine whose keyboard and mouse are being shared.
pub struct Controller {
    pub edge: Edge,
    pub desktop: Rect,
    remote: bool,
    held: Vec<Key>,
    /// Pointer must leave the edge before it can cross again, so a cursor
    /// resting against the edge after returning doesn't bounce straight back.
    armed: bool,
}

impl Controller {
    pub fn new(edge: Edge, desktop: Rect) -> Self {
        Self { edge, desktop, remote: false, held: Vec::new(), armed: true }
    }

    pub fn is_remote(&self) -> bool {
        self.remote
    }

    pub fn on_hook(&mut self, ev: HookEvent) -> Vec<Action> {
        if !self.remote {
            if let HookEvent::Move { x, y, .. } = ev {
                let at = self.desktop.at_edge(self.edge, x, y);
                if !at {
                    self.armed = true;
                } else if self.armed {
                    self.remote = true;
                    self.armed = false;
                    self.held.clear();
                    let pos = self.desktop.along(self.edge, x, y);
                    return vec![Action::Grab(true), Action::Enter { edge: opposite(self.edge), pos }];
                }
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
                    if RETURN_HOTKEY.iter().all(|k| self.held.contains(k)) {
                        let mut out = vec![Action::Forward(InputEvent::ReleaseAll), Action::Leave];
                        out.extend(self.come_back(0.5));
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

    /// The peer handed control back at `pos` along our shared edge.
    pub fn on_peer_leave(&mut self, pos: f32) -> Vec<Action> {
        if !self.remote {
            return vec![];
        }
        self.come_back(pos)
    }

    fn come_back(&mut self, pos: f32) -> Vec<Action> {
        self.remote = false;
        self.held.clear();
        let (x, y) = self.desktop.point_on(self.edge, pos, 3.0);
        vec![Action::Grab(false), Action::Warp(x, y)]
    }
}

/// The machine receiving the shared keyboard and mouse.
pub struct Receiver {
    pub desktop: Rect,
    entry: Option<Edge>,
}

impl Receiver {
    pub fn new(desktop: Rect) -> Self {
        Self { desktop, entry: None }
    }

    pub fn is_active(&self) -> bool {
        self.entry.is_some()
    }

    /// Returns where to put the pointer.
    pub fn on_enter(&mut self, edge: Edge, pos: f32) -> (f64, f64) {
        self.entry = Some(edge);
        self.desktop.point_on(edge, pos, 3.0)
    }

    /// Call after applying a `MouseDelta` with the new pointer position.
    /// Returns `Some(pos)` when the pointer went back out through the entry
    /// edge and control should return to the other machine.
    pub fn after_move(&mut self, x: f64, y: f64, dx: i32, dy: i32) -> Option<f32> {
        let edge = self.entry?;
        let outward = match edge {
            Edge::Left => dx < 0,
            Edge::Right => dx > 0,
            Edge::Top => dy < 0,
            Edge::Bottom => dy > 0,
        };
        if outward && self.desktop.at_edge(edge, x, y) {
            self.entry = None;
            return Some(self.desktop.along(edge, x, y));
        }
        None
    }

    pub fn stop(&mut self) {
        self.entry = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> Rect {
        Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 }
    }

    fn mv(x: f64, y: f64) -> HookEvent {
        HookEvent::Move { x, y, dx: 0.0, dy: 0.0 }
    }

    #[test]
    fn crossing_right_edge_enters_peer_from_left() {
        let mut c = Controller::new(Edge::Right, screen());
        assert!(c.on_hook(mv(1000.0, 540.0)).is_empty());
        let a = c.on_hook(mv(1919.0, 540.0));
        assert_eq!(a[0], Action::Grab(true));
        match a[1] {
            Action::Enter { edge: Edge::Left, pos } => assert!((pos - 0.5).abs() < 0.01),
            ref o => panic!("{o:?}"),
        }
        assert!(c.is_remote());
        let a = c.on_hook(HookEvent::Move { x: 960.0, y: 540.0, dx: 5.0, dy: -2.0 });
        assert_eq!(a, vec![Action::Forward(InputEvent::MouseDelta { dx: 5, dy: -2 })]);
    }

    #[test]
    fn peer_leave_returns_control_and_requires_rearm() {
        let mut c = Controller::new(Edge::Right, screen());
        c.on_hook(mv(1919.0, 100.0));
        let a = c.on_peer_leave(0.25);
        assert_eq!(a[0], Action::Grab(false));
        assert!(!c.is_remote());
        // Still at the edge: must not bounce back immediately.
        assert!(c.on_hook(mv(1919.0, 270.0)).is_empty());
        c.on_hook(mv(1800.0, 270.0));
        assert!(!c.on_hook(mv(1919.0, 270.0)).is_empty());
    }

    #[test]
    fn hotkey_returns_control() {
        let mut c = Controller::new(Edge::Left, screen());
        c.on_hook(mv(0.0, 10.0));
        for k in RETURN_HOTKEY {
            let a = c.on_hook(HookEvent::Input(InputEvent::Key { key: k, down: true }));
            if k == Key::Escape {
                assert!(a.contains(&Action::Leave));
                assert!(a.contains(&Action::Grab(false)));
            }
        }
        assert!(!c.is_remote());
    }

    #[test]
    fn receiver_hands_back_when_leaving_through_entry_edge() {
        let mut r = Receiver::new(screen());
        let (x, _) = r.on_enter(Edge::Left, 0.5);
        assert_eq!(x, 3.0);
        assert_eq!(r.after_move(100.0, 500.0, -10, 0), None);
        // At the left edge but moving right: stay.
        assert_eq!(r.after_move(0.0, 500.0, 4, 0), None);
        let pos = r.after_move(0.0, 540.0, -4, 0).unwrap();
        assert!((pos - 0.5).abs() < 0.01);
        assert!(!r.is_active());
    }

    #[test]
    fn union_of_displays() {
        let u = Rect::union(&[screen(), Rect { x: 1920.0, y: -200.0, w: 1440.0, h: 900.0 }]).unwrap();
        assert_eq!(u, Rect { x: 0.0, y: -200.0, w: 3360.0, h: 1280.0 });
    }
}
