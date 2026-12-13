//! Shared keyboard/mouse glue between the hook, the edge logic and peers.

use crate::backends::InjectMsg;
use crate::session::PeerSession;
use crate::{AgentEvent, Inner};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use tether_capture::DisplayGeometry;
use tether_kvm::{Action, Controller, HookEvent, Rect, Receiver};
use tether_proto::{Control, Edge, InputEvent, ShortcutMapper};

enum Cmd {
    Hook(HookEvent),
    PeerLeave { peer: String, pos: f32 },
    PeerGone(String),
    Reconfigure,
}

#[derive(Default)]
pub struct KvmState {
    cmd: Mutex<Option<mpsc::Sender<Cmd>>>,
    /// Peer we are currently driving.
    active: Mutex<Option<String>>,
    /// Peer driving us, and the receiver logic.
    receiving: Arc<Mutex<Option<(String, Receiver)>>>,
}

impl KvmState {
    pub fn active_peer(&self) -> Option<String> {
        self.active
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.receiving.lock().unwrap().as_ref().map(|(p, _)| p.clone()))
    }

    fn send(&self, c: Cmd) {
        if let Some(tx) = self.cmd.lock().unwrap().as_ref() {
            let _ = tx.send(c);
        }
    }
}

fn desktop(inner: &Inner) -> Rect {
    let rects: Vec<Rect> = (inner.backends.displays)()
        .iter()
        .map(|(_, g)| Rect { x: g.x as f64, y: g.y as f64, w: g.width as f64, h: g.height as f64 })
        .collect();
    Rect::union(&rects).unwrap_or(Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 })
}

fn as_geometry(r: Rect) -> DisplayGeometry {
    DisplayGeometry { x: r.x as i32, y: r.y as i32, width: r.w as u32, height: r.h as u32 }
}

/// The paired peer this machine shares its keyboard/mouse with, if any.
fn configured(inner: &Inner) -> Option<(String, Edge)> {
    inner
        .store
        .lock()
        .unwrap()
        .all()
        .iter()
        .find_map(|p| if p.permissions.kvm { p.permissions.kvm_edge.map(|e| (p.id.clone(), e)) } else { None })
}

pub fn start(inner: &Arc<Inner>) {
    if !inner.backends.kvm_hook {
        return;
    }
    let (tx, rx) = mpsc::channel();
    *inner.kvm.cmd.lock().unwrap() = Some(tx.clone());
    let weak = Arc::downgrade(inner);
    std::thread::Builder::new().name("tether-kvm".into()).spawn(move || run(weak, rx, tx)).expect("spawn kvm thread");
    refresh(inner);
}

/// Re-read the configuration (call after permissions or sessions change).
pub fn refresh(inner: &Inner) {
    inner.kvm.send(Cmd::Reconfigure);
}

pub fn peer_gone(inner: &Inner, peer_id: &str) {
    inner.kvm.send(Cmd::PeerGone(peer_id.to_string()));
    let mut r = inner.kvm.receiving.lock().unwrap();
    if r.as_ref().map(|(p, _)| p == peer_id).unwrap_or(false) {
        *r = None;
        drop(r);
        inner.features.inject(InjectMsg { ev: InputEvent::ReleaseAll, target: None, after: None });
        inner.emit(AgentEvent::Kvm { peer_id: peer_id.to_string(), active: false });
    }
}

pub fn on_peer_leave(inner: &Inner, peer_id: &str, pos: f32) {
    inner.kvm.send(Cmd::PeerLeave { peer: peer_id.to_string(), pos });
}

fn run(weak: Weak<Inner>, rx: mpsc::Receiver<Cmd>, tx: mpsc::Sender<Cmd>) {
    let mut hook: Option<tether_kvm::InputHook> = None;
    // The peer being controlled, the edge logic, and its shortcut translation.
    let mut ctl: Option<(String, Controller, ShortcutMapper)> = None;
    for cmd in rx {
        let Some(inner) = weak.upgrade() else { return };
        match cmd {
            Cmd::Reconfigure => {
                let want = configured(&inner).filter(|(p, _)| inner.session(p).is_some());
                let busy = ctl.as_ref().map(|(_, c, _)| c.is_remote()).unwrap_or(false);
                if busy {
                    continue;
                }
                ctl = want.map(|(p, e)| {
                    let map = ShortcutMapper::new(inner.shortcut_map(&p));
                    (p, Controller::new(e, desktop(&inner)), map)
                });
                if ctl.is_some() && hook.is_none() {
                    match tether_kvm::start_hook() {
                        Ok((h, hrx)) => {
                            // Relay hook events into this thread's command queue.
                            let htx = tx.clone();
                            hook = Some(h);
                            std::thread::spawn(move || {
                                for ev in hrx {
                                    if htx.send(Cmd::Hook(ev)).is_err() {
                                        return;
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            inner.emit(AgentEvent::Error { message: format!("shared keyboard/mouse: {e}") });
                            ctl = None;
                        }
                    }
                }
            }
            Cmd::Hook(ev) => {
                let Some((peer, c, m)) = ctl.as_mut() else { continue };
                let actions = c.on_hook(ev);
                execute(&inner, hook.as_ref(), peer, m, actions);
            }
            Cmd::PeerLeave { peer, pos } => {
                if let Some((p, c, m)) = ctl.as_mut() {
                    if *p == peer {
                        let actions = c.on_peer_leave(pos);
                        execute(&inner, hook.as_ref(), p, m, actions);
                    }
                }
            }
            Cmd::PeerGone(peer) => {
                if let Some((p, c, m)) = ctl.as_mut() {
                    if *p == peer && c.is_remote() {
                        let actions = c.on_peer_leave(0.5);
                        execute(&inner, hook.as_ref(), p, m, actions);
                    }
                }
            }
        }
    }
}

fn execute(inner: &Inner, hook: Option<&tether_kvm::InputHook>, peer: &str, shortcuts: &mut ShortcutMapper, actions: Vec<Action>) {
    let s = inner.session(peer);
    for a in actions {
        match a {
            Action::Grab(g) => {
                if let Some(h) = hook {
                    h.set_grab(g);
                }
                if !g {
                    // Control came back: nothing typed there stays held.
                    shortcuts.map(InputEvent::ReleaseAll);
                }
                *inner.kvm.active.lock().unwrap() = g.then(|| peer.to_string());
                inner.emit(AgentEvent::Kvm { peer_id: peer.to_string(), active: g });
            }
            Action::Enter { edge, pos } => {
                if let Some(s) = &s {
                    let _ = s.send(Control::KvmEnter { edge, pos });
                }
            }
            Action::Forward(ev) => {
                if let Some(s) = &s {
                    for ev in shortcuts.map(ev) {
                        s.send_input(ev);
                    }
                }
            }
            Action::Warp(x, y) => tether_input::warp_cursor(x, y),
            Action::Leave => {
                if let Some(s) = &s {
                    let _ = s.send(Control::KvmLeave { pos: 0.5 });
                }
            }
        }
    }
}

// ----------------------------------------------------------- receiving side

pub fn on_enter(inner: &Arc<Inner>, s: &Arc<PeerSession>, edge: Edge, pos: f32) {
    let d = desktop(inner);
    let mut r = Receiver::new(d);
    let (x, y) = r.on_enter(edge, pos);
    *inner.kvm.receiving.lock().unwrap() = Some((s.peer_id.clone(), r));
    s.kvm_in.store(true, Ordering::SeqCst);
    tether_input::warp_cursor(x, y);
    inner.emit(AgentEvent::Kvm { peer_id: s.peer_id.clone(), active: true });
}

pub fn on_input(inner: &Arc<Inner>, s: &Arc<PeerSession>, ev: InputEvent) {
    let target = Some(as_geometry(desktop(inner)));
    let after: Option<Box<dyn FnOnce() + Send>> = match ev {
        InputEvent::MouseDelta { dx, dy } => {
            let receiving = inner.kvm.receiving.clone();
            let weak_s = Arc::downgrade(s);
            let weak_i = Arc::downgrade(inner);
            Some(Box::new(move || {
                let Some((x, y)) = tether_input::cursor_position() else { return };
                let mut r = receiving.lock().unwrap();
                let Some((_, rec)) = r.as_mut() else { return };
                if let Some(pos) = rec.after_move(x, y, dx, dy) {
                    *r = None;
                    drop(r);
                    if let (Some(s), Some(inner)) = (weak_s.upgrade(), weak_i.upgrade()) {
                        s.kvm_in.store(false, Ordering::SeqCst);
                        let _ = s.send(Control::KvmLeave { pos });
                        inner.features.inject(InjectMsg { ev: InputEvent::ReleaseAll, target: None, after: None });
                        inner.emit(AgentEvent::Kvm { peer_id: s.peer_id.clone(), active: false });
                    }
                }
            }))
        }
        _ => None,
    };
    inner.features.inject(InjectMsg { ev, target, after });
}
