//! Platform backends (swappable for tests) and the long-running feature
//! threads: clipboard, notifications and input injection.

use crate::{AgentEvent, Inner};
use anyhow::Result;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tether_capture::{DisplayGeometry, ScreenSource};
use tether_clipboard::{ClipboardBackend, ClipboardSync, Copied};
use tether_input::InputInjector;
use tether_proto::{ClipboardContent, ClipboardItem, Control, DisplayInfo, InputEvent, Notification, SystemAction};

type Factory<T> = Arc<dyn Fn() -> Result<T> + Send + Sync>;
type ScreenFactory = Arc<dyn Fn(Option<u32>, u32) -> Result<Box<dyn ScreenSource>> + Send + Sync>;
type DisplayList = Arc<dyn Fn() -> Vec<(DisplayInfo, DisplayGeometry)> + Send + Sync>;
type ShowNotification = Arc<dyn Fn(&str, &Notification) + Send + Sync>;

/// Everything that touches the OS, so tests can substitute fakes.
#[derive(Clone)]
pub struct Backends {
    pub clipboard: Option<Factory<Box<dyn ClipboardBackend>>>,
    pub injector: Factory<Box<dyn InputInjector>>,
    pub screen: ScreenFactory,
    pub displays: DisplayList,
    /// Start the OS notification listener.
    pub notifications: bool,
    pub show_notification: ShowNotification,
    pub system_action: Arc<dyn Fn(SystemAction) -> Result<()> + Send + Sync>,
    /// Install global input hooks for the shared keyboard/mouse.
    pub kvm_hook: bool,
    /// Whether injected input reaches the OS (macOS: Accessibility allowed).
    pub can_inject: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Capture and play system audio with remote desktop.
    pub audio: bool,
}

impl Backends {
    /// The real OS integrations.
    pub fn system() -> Self {
        Self {
            clipboard: Some(Arc::new(|| {
                Ok(Box::new(tether_clipboard::SystemClipboard::new()?) as Box<dyn ClipboardBackend>)
            })),
            injector: Arc::new(tether_input::system_injector),
            screen: Arc::new(tether_capture::open),
            displays: Arc::new(|| tether_capture::displays().unwrap_or_default()),
            notifications: true,
            show_notification: Arc::new(|from, n| {
                if let Err(e) = tether_notify::show(from, n) {
                    tracing::warn!("showing notification failed: {e}");
                }
            }),
            system_action: Arc::new(tether_system::perform),
            kvm_hook: cfg!(any(target_os = "windows", target_os = "macos")),
            can_inject: Arc::new(tether_input::has_permission),
            audio: true,
        }
    }
}

/// A request for the injector thread.
pub struct InjectMsg {
    pub ev: InputEvent,
    pub target: Option<DisplayGeometry>,
    /// Runs on the injector thread right after the event is injected.
    pub after: Option<Box<dyn FnOnce() + Send>>,
}

/// Messages for the clipboard thread.
pub enum ClipIn {
    /// Text or an image from a peer.
    Item(ClipboardItem),
    /// A peer copied files and they're being fetched.
    Expect([u8; 32]),
    /// Those files arrived here: put them on the clipboard, unless something
    /// else was copied in the meantime.
    Files { hash: [u8; 32], paths: Vec<std::path::PathBuf> },
}

#[derive(Default)]
pub struct FeatureHandles {
    pub clipboard_in: Mutex<Option<mpsc::Sender<ClipIn>>>,
    /// Files copied here, for peers to fetch.
    pub offered: crate::clipfiles::Offered,
    pub inject: Mutex<Option<mpsc::Sender<InjectMsg>>>,
}

impl FeatureHandles {
    pub fn inject(&self, msg: InjectMsg) {
        if let Some(tx) = self.inject.lock().unwrap().as_ref() {
            let _ = tx.send(msg);
        }
    }

    pub fn apply_clipboard(&self, item: ClipboardItem) {
        self.clipboard(ClipIn::Item(item));
    }

    pub fn clipboard(&self, m: ClipIn) {
        if let Some(tx) = self.clipboard_in.lock().unwrap().as_ref() {
            let _ = tx.send(m);
        }
    }
}

pub fn start_features(inner: &Arc<Inner>) {
    let rt = tokio::runtime::Handle::current();
    start_injector(inner);
    if let Some(factory) = inner.backends.clipboard.clone() {
        start_clipboard(inner, factory, rt.clone());
    }
    if inner.backends.notifications {
        start_notifications(inner);
    }
}

fn start_injector(inner: &Arc<Inner>) {
    let (tx, rx) = mpsc::channel::<InjectMsg>();
    *inner.features.inject.lock().unwrap() = Some(tx);
    let factory = inner.backends.injector.clone();
    std::thread::Builder::new()
        .name("tether-inject".into())
        .spawn(move || {
            let mut inj = match factory() {
                Ok(i) => i,
                Err(e) => {
                    tracing::error!("input injection unavailable: {e}");
                    return;
                }
            };
            for msg in rx {
                if let Some(t) = msg.target {
                    inj.set_target(t);
                }
                if let Err(e) = inj.inject(msg.ev) {
                    tracing::debug!("inject failed: {e}");
                }
                if let Some(f) = msg.after {
                    f();
                }
            }
        })
        .expect("spawn injector thread");
}

fn start_clipboard(inner: &Arc<Inner>, factory: Factory<Box<dyn ClipboardBackend>>, rt: tokio::runtime::Handle) {
    let (tx, rx) = mpsc::channel::<ClipIn>();
    *inner.features.clipboard_in.lock().unwrap() = Some(tx);
    let weak = Arc::downgrade(inner);
    std::thread::Builder::new()
        .name("tether-clipboard".into())
        .spawn(move || {
            let mut cb = match factory() {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("clipboard unavailable: {e}");
                    return;
                }
            };
            let mut sync = ClipboardSync::new();
            // Files being fetched from a peer, and what this clipboard held then.
            let mut expecting: Option<([u8; 32], Option<[u8; 32]>)> = None;
            loop {
                match rx.recv_timeout(Duration::from_millis(300)) {
                    Ok(ClipIn::Item(item)) => {
                        expecting = None;
                        if let Err(e) = sync.apply(cb.as_mut(), &item) {
                            tracing::debug!("applying clipboard failed: {e}");
                        }
                        continue;
                    }
                    Ok(ClipIn::Expect(hash)) => {
                        expecting = Some((hash, sync.last()));
                        continue;
                    }
                    Ok(ClipIn::Files { hash, paths }) => {
                        if expecting == Some((hash, sync.last())) {
                            if let Err(e) = sync.apply_files(cb.as_mut(), &paths) {
                                tracing::warn!("putting files on the clipboard failed: {e}");
                            }
                        }
                        expecting = None;
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let copied = match sync.poll(cb.as_mut()) {
                    Ok(Some(c)) => c,
                    Ok(None) => continue,
                    Err(e) => {
                        tracing::debug!("reading clipboard failed: {e}");
                        continue;
                    }
                };
                let Some(inner) = weak.upgrade() else { return };
                let item = match copied {
                    Copied::Item(item) => item,
                    // Copies fetched from a peer stay with this computer.
                    Copied::Files { paths, .. } if paths.iter().any(|p| crate::clipfiles::is_cached(&inner, p)) => continue,
                    Copied::Files { hash, paths } => match tether_clipboard::list_files(&paths, crate::clipfiles::MAX_FILES) {
                        Ok(list) if !list.entries.is_empty() => {
                            inner.features.offered.add(hash, list.sources, None);
                            ClipboardItem { hash, content: ClipboardContent::Files(list.entries) }
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            tracing::info!("not offering copied files: {e:#}");
                            continue;
                        }
                    },
                };
                for s in crate::session::all(&inner) {
                    if inner.permissions(&s.peer_id).clipboard {
                        let item = item.clone();
                        let s = s.clone();
                        rt.spawn(async move {
                            if let Err(e) = s.send_clipboard(&item).await {
                                tracing::debug!("sending clipboard failed: {e}");
                            }
                        });
                    }
                }
            }
        })
        .expect("spawn clipboard thread");
}

fn start_notifications(inner: &Arc<Inner>) {
    let (tx, rx) = mpsc::channel();
    let status = tether_notify::start_listener(tx);
    let (s, detail) = match &status {
        tether_notify::ListenerStatus::Running => ("running", None),
        tether_notify::ListenerStatus::NeedsPermission(d) => ("needs_permission", Some(d.clone())),
        tether_notify::ListenerStatus::Unsupported(d) => ("unsupported", Some(d.clone())),
    };
    *inner.notifications_status.lock().unwrap() = Some((s.into(), detail.clone()));
    inner.emit(AgentEvent::NotificationsStatus { status: s.into(), detail });
    if status != tether_notify::ListenerStatus::Running {
        return;
    }
    let weak = Arc::downgrade(inner);
    std::thread::Builder::new()
        .name("tether-notify".into())
        .spawn(move || {
            for ev in rx {
                let Some(inner) = weak.upgrade() else { return };
                let msg = match ev {
                    tether_notify::LocalEvent::Posted(n) => {
                        if inner.settings.lock().unwrap().is_muted(&n.app) {
                            continue;
                        }
                        Control::Notify(n)
                    }
                    tether_notify::LocalEvent::Removed { id } => Control::NotifyDismissed { id },
                };
                for s in crate::session::all(&inner) {
                    if inner.permissions(&s.peer_id).notifications {
                        let _ = s.send(msg.clone());
                    }
                }
            }
        })
        .expect("spawn notification thread");
}
