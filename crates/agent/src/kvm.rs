//! Shared keyboard/mouse glue between the hook, the edge logic and peers.

use crate::backends::InjectMsg;
use crate::session::PeerSession;
use crate::{AgentEvent, Inner};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use tether_capture::DisplayGeometry;
use tether_kvm::{Action, Controller, HookEvent, Rect, Receiver};
use tether_net::Permissions;
use tether_proto::{Control, Frame, InputEvent, ShortcutMapper};

enum Cmd {
    Hook(HookEvent),
    /// The peer handed control back at (x, y) in its own coordinates.
    PeerLeave { peer: String, x: f64, y: f64 },
    PeerGone(String),
    Reconfigure,
    /// Files were dropped on the edge drop spot.
    DropAcross(Vec<std::path::PathBuf>),
    /// Twice a second while the hook runs: check for a full-screen app.
    Tick,
}

#[derive(Default)]
pub struct KvmState {
    cmd: Mutex<Option<mpsc::Sender<Cmd>>>,
    /// Peer we are currently driving.
    active: Mutex<Option<String>>,
    /// Peer driving us, and the receiver logic.
    receiving: Arc<Mutex<Option<(String, Receiver)>>>,
    /// Keeps the screen on while another computer drives this one.
    awake: Arc<Mutex<Option<tether_system::AwakeGuard>>>,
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

/// This computer's screens, in pointer coordinates.
fn local_screens(inner: &Inner) -> Vec<Rect> {
    let rects: Vec<Rect> = (inner.backends.displays)()
        .iter()
        .map(|(_, g)| Rect { x: g.x as f64, y: g.y as f64, w: g.width as f64, h: g.height as f64 })
        .collect();
    if rects.is_empty() {
        vec![Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 }]
    } else {
        rects
    }
}

fn as_geometry(r: Rect) -> DisplayGeometry {
    DisplayGeometry { x: r.x as i32, y: r.y as i32, width: r.w as u32, height: r.h as u32 }
}

/// Where `peer`'s screens sit among this computer's: the arranged layout,
/// or next to the edge chosen in older versions.
pub fn peer_offset(perms: &Permissions, local: &[Rect], peer: &[Rect]) -> Option<(f64, f64)> {
    if let Some(l) = perms.layout {
        return Some((l.dx as f64, l.dy as f64));
    }
    perms.kvm_edge.map(|e| tether_kvm::beside(e, local, peer))
}

/// The connected peer this machine shares its keyboard/mouse with, its
/// screens placed among ours, and the offset used to place them.
fn configured(inner: &Inner) -> Option<(String, Vec<Rect>, (f64, f64))> {
    let local = local_screens(inner);
    let peers = inner.store.lock().unwrap().all().to_vec();
    peers.iter().filter(|p| p.permissions.kvm).find_map(|p| {
        let s = inner.session(&p.id)?;
        let theirs: Vec<Rect> = s.displays().into_iter().map(|d| Rect::from(d.frame)).filter(|r| r.w > 0.0).collect();
        if theirs.is_empty() {
            return None;
        }
        let (dx, dy) = peer_offset(&p.permissions, &local, &theirs)?;
        Some((p.id.clone(), theirs.iter().map(|r| r.offset(dx, dy)).collect(), (dx, dy)))
    })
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
    stop_receiving(inner, peer_id);
}

fn stop_receiving(inner: &Inner, peer_id: &str) {
    let mut r = inner.kvm.receiving.lock().unwrap();
    if r.as_ref().map(|(p, _)| p == peer_id).unwrap_or(false) {
        *r = None;
        drop(r);
        inner.features.inject(InjectMsg { ev: InputEvent::ReleaseAll, target: None, after: None });
        receiving_ended(inner, peer_id);
    }
}

/// Another computer's keyboard and mouse took over this one.
fn receiving_started(inner: &Inner) {
    let (awake, cmd) = {
        let st = inner.settings.lock().unwrap();
        (st.keep_awake, st.on_kvm_enter.clone())
    };
    if awake {
        *inner.kvm.awake.lock().unwrap() = tether_system::keep_awake("Tether: shared keyboard and mouse");
    }
    tether_system::run_hook_command(&cmd);
}

/// They went back.
fn receiving_ended(inner: &Inner, peer_id: &str) {
    *inner.kvm.awake.lock().unwrap() = None;
    let cmd = inner.settings.lock().unwrap().on_kvm_leave.clone();
    tether_system::run_hook_command(&cmd);
    inner.emit(AgentEvent::Kvm { peer_id: peer_id.to_string(), active: false });
}

/// The crossing rules from Settings.
fn rules(inner: &Inner) -> (tether_kvm::CrossRules, bool) {
    let st = inner.settings.lock().unwrap();
    (tether_kvm::CrossRules { modifier: st.kvm_cross_modifier, block_corners: st.kvm_block_corners }, st.kvm_fullscreen_guard)
}

pub fn drop_across(inner: &Inner, paths: Vec<std::path::PathBuf>) {
    inner.kvm.send(Cmd::DropAcross(paths));
}

pub fn on_peer_leave(inner: &Inner, peer_id: &str, x: f64, y: f64) {
    inner.kvm.send(Cmd::PeerLeave { peer: peer_id.to_string(), x, y });
    // The hotkey on the other computer also ends our side of it.
    stop_receiving(inner, peer_id);
}

/// The peer being driven right now.
struct Driving {
    peer: String,
    ctl: Controller,
    shortcuts: ShortcutMapper,
    /// Added to the peer's coordinates to place its screens among ours.
    offset: (f64, f64),
}

fn run(weak: Weak<Inner>, rx: mpsc::Receiver<Cmd>, tx: mpsc::Sender<Cmd>) {
    let mut hook: Option<tether_kvm::InputHook> = None;
    let mut cur: Option<Driving> = None;
    for cmd in rx {
        let Some(inner) = weak.upgrade() else { return };
        match cmd {
            Cmd::Reconfigure => {
                if cur.as_ref().map(|d| d.ctl.is_remote()).unwrap_or(false) {
                    continue;
                }
                let locked = cur.as_ref().is_some_and(|d| d.ctl.is_locked());
                cur = configured(&inner).map(|(peer, theirs, offset)| {
                    let mut ctl = Controller::new(local_screens(&inner), theirs);
                    ctl.rules = rules(&inner).0;
                    // A lock stays across reconfiguring.
                    ctl.set_locked(locked);
                    Driving { shortcuts: ShortcutMapper::new(inner.shortcut_map(&peer)), ctl, peer, offset }
                });
                if cur.is_some() && hook.is_none() {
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
                            let ttx = tx.clone();
                            std::thread::spawn(move || {
                                while ttx.send(Cmd::Tick).is_ok() {
                                    std::thread::sleep(std::time::Duration::from_millis(500));
                                }
                            });
                        }
                        Err(e) => {
                            inner.emit(AgentEvent::Error { message: format!("shared keyboard/mouse: {e}") });
                            cur = None;
                        }
                    }
                }
            }
            Cmd::Tick => {
                let Some(d) = cur.as_mut() else { continue };
                if !d.ctl.is_remote() {
                    let guard = rules(&inner).1;
                    d.ctl.set_fullscreen(guard && tether_kvm::fullscreen_app_in_front());
                }
            }
            Cmd::Hook(ev) => {
                let Some(d) = cur.as_mut() else { continue };
                let actions = d.ctl.on_hook(ev);
                execute(&inner, hook.as_ref(), d, actions);
            }
            Cmd::PeerLeave { peer, x, y } => {
                if let Some(d) = cur.as_mut().filter(|d| d.peer == peer) {
                    let actions = d.ctl.on_peer_leave(x + d.offset.0, y + d.offset.1);
                    execute(&inner, hook.as_ref(), d, actions);
                }
            }
            Cmd::DropAcross(paths) => {
                let Some(d) = cur.as_mut() else { continue };
                let actions = d.ctl.drop_across();
                if actions.is_empty() {
                    continue;
                }
                // Cancel the drag here, then go across and send the files.
                for down in [true, false] {
                    inner.features.inject(InjectMsg { ev: InputEvent::Key { key: tether_proto::Key::Escape, down }, target: None, after: None });
                }
                execute(&inner, hook.as_ref(), d, actions);
                crate::clipfiles::send_drag(&inner, &d.peer, paths);
            }
            Cmd::PeerGone(peer) => {
                if let Some(d) = cur.as_mut().filter(|d| d.peer == peer) {
                    let actions = d.ctl.on_peer_gone();
                    execute(&inner, hook.as_ref(), d, actions);
                }
            }
        }
    }
}

fn execute(inner: &Inner, hook: Option<&tether_kvm::InputHook>, d: &mut Driving, actions: Vec<Action>) {
    let peer = d.peer.as_str();
    let s = inner.session(peer);
    for a in actions {
        match a {
            Action::Grab(g) => {
                if let Some(h) = hook {
                    h.set_grab(g);
                }
                if !g {
                    // Control came back: nothing typed there stays held.
                    d.shortcuts.map(InputEvent::ReleaseAll);
                }
                *inner.kvm.active.lock().unwrap() = g.then(|| peer.to_string());
                inner.emit(AgentEvent::Kvm { peer_id: peer.to_string(), active: g });
            }
            Action::Enter { x, y } => {
                if let Some(s) = &s {
                    // Everything in the peer's own coordinates.
                    let (ox, oy) = d.offset;
                    let home = d.ctl.local.iter().map(|r| r.offset(-ox, -oy).into()).collect();
                    let _ = s.send(Control::KvmEnter { x: x - ox, y: y - oy, home });
                }
            }
            Action::Forward(ev) => {
                if let Some(s) = &s {
                    for ev in d.shortcuts.map(ev) {
                        s.send_input(ev);
                    }
                }
            }
            Action::Warp(x, y) => tether_input::warp_cursor(x, y),
            Action::EdgeDrag { x, y, vertical } => {
                if inner.settings.lock().unwrap().drag_files {
                    inner.emit(AgentEvent::DragEdge { show: true, x, y, vertical });
                }
            }
            Action::Locked(locked) => inner.emit(AgentEvent::KvmLocked { locked }),
            Action::EdgeDragEnd => inner.emit(AgentEvent::DragEdge { show: false, x: 0.0, y: 0.0, vertical: false }),
            Action::Leave => {
                if let Some(s) = &s {
                    let _ = s.send(Control::KvmLeave { x: 0.0, y: 0.0 });
                }
            }
        }
    }
}

// ----------------------------------------------------------- receiving side

pub fn on_enter(inner: &Arc<Inner>, s: &Arc<PeerSession>, x: f64, y: f64, home: Vec<Frame>) {
    if !(inner.backends.can_inject)() {
        // macOS would silently drop everything: say why, and hand control back.
        let me = inner.device_info().name;
        let _ = s.send(Control::Error(format!("can't control {me} yet: on it, open Tether Settings and click Fix next to Accessibility")));
        let _ = s.send(Control::KvmLeave { x, y });
        inner.emit(AgentEvent::Error { message: crate::remote::accessibility_help(&s.name()) });
        return;
    }
    let mut r = Receiver::new(local_screens(inner));
    let (x, y) = r.on_enter(x, y, home.into_iter().map(Rect::from).collect());
    *inner.kvm.receiving.lock().unwrap() = Some((s.peer_id.clone(), r));
    s.kvm_in.store(true, Ordering::SeqCst);
    tether_input::warp_cursor(x, y);
    receiving_started(inner);
    inner.emit(AgentEvent::Kvm { peer_id: s.peer_id.clone(), active: true });
}

pub fn on_input(inner: &Arc<Inner>, s: &Arc<PeerSession>, ev: InputEvent) {
    let target = Rect::union(&local_screens(inner)).map(as_geometry);
    let after: Option<Box<dyn FnOnce() + Send>> = match ev {
        InputEvent::MouseDelta { dx, dy } => {
            let receiving = inner.kvm.receiving.clone();
            let weak_s = Arc::downgrade(s);
            let weak_i = Arc::downgrade(inner);
            Some(Box::new(move || {
                let Some((x, y)) = tether_input::cursor_position() else { return };
                let mut r = receiving.lock().unwrap();
                let Some((_, rec)) = r.as_mut() else { return };
                if let Some((x, y)) = rec.after_move(x, y, dx, dy) {
                    *r = None;
                    drop(r);
                    if let (Some(s), Some(inner)) = (weak_s.upgrade(), weak_i.upgrade()) {
                        s.kvm_in.store(false, Ordering::SeqCst);
                        let _ = s.send(Control::KvmLeave { x, y });
                        inner.features.inject(InjectMsg { ev: InputEvent::ReleaseAll, target: None, after: None });
                        receiving_ended(&inner, &s.peer_id);
                    }
                }
            }))
        }
        _ => None,
    };
    inner.features.inject(InjectMsg { ev, target, after });
}
