//! Notification sync: read notifications other apps post on this machine,
//! and show notifications that came from a peer.
//!
//! * Windows: `UserNotificationListener` (needs package identity, which the
//!   MSIX build provides, and the user's OK under Settings › Privacy ›
//!   Notifications).
//! * macOS: there is no public API, so this reads Notification Center's
//!   own database (needs Full Disk Access). Best effort: Apple can change
//!   the format in any release.

use anyhow::Result;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use tether_proto::Notification;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEvent {
    Posted(Notification),
    Removed { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerStatus {
    Running,
    /// The user has to grant access; the message says where.
    NeedsPermission(String),
    Unsupported(String),
}

/// Start watching for notifications in a background thread.
pub fn start_listener(tx: mpsc::Sender<LocalEvent>) -> ListenerStatus {
    imp::start(tx)
}

/// Show a notification that came from `device`.
pub fn show(device: &str, n: &Notification) -> Result<()> {
    let mut nn = notify_rust::Notification::new();
    let title = if n.title.is_empty() { n.app.clone() } else { n.title.clone() };
    nn.summary(&title);
    let body = if n.title.is_empty() { n.body.clone() } else { format!("{}\n{}", n.app, n.body) };
    nn.body(body.trim());
    nn.subtitle(&format!("from {device}"));
    remember_shown(&title, &body);
    nn.show()?;
    Ok(())
}

/// Notifications [`show`] posted lately, as (title, body, when). The listener
/// sees those too; sending them on would bounce each one between the
/// computers forever.
static SHOWN: Mutex<Vec<(String, String, Instant)>> = Mutex::new(Vec::new());

/// How long after showing a notification the listener may come across it.
const SHOWN_FOR: Duration = Duration::from_secs(60);

/// The systems lay out line breaks differently, so compare words only.
fn words(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn remember_shown(title: &str, body: &str) {
    let mut shown = SHOWN.lock().unwrap();
    shown.retain(|(_, _, at)| at.elapsed() < SHOWN_FOR);
    shown.push((words(title), words(body), Instant::now()));
}

/// Whether [`show`] posted this one. Each shown notification matches once.
fn shown_by_us(n: &Notification) -> bool {
    let (title, body) = (words(&n.title), words(&n.body));
    let mut shown = SHOWN.lock().unwrap();
    shown.retain(|(_, _, at)| at.elapsed() < SHOWN_FOR);
    // Windows puts the "from …" line in front of the body.
    match shown.iter().position(|(t, b, _)| *t == title && body.ends_with(b.as_str())) {
        Some(i) => {
            shown.remove(i);
            true
        }
        None => false,
    }
}

/// Tracks which ids have been seen so each poll reports only what changed.
#[derive(Default)]
pub struct Diff {
    seen: std::collections::HashSet<String>,
    primed: bool,
}

impl Diff {
    /// Feed the full current list; get back new and removed notifications.
    /// The first call only records what's already there, so a fresh start
    /// doesn't replay old notifications.
    pub fn update(&mut self, current: Vec<Notification>) -> Vec<LocalEvent> {
        let ids: std::collections::HashSet<String> = current.iter().map(|n| n.id.clone()).collect();
        let mut out = Vec::new();
        if self.primed {
            for n in current {
                if !self.seen.contains(&n.id) && !shown_by_us(&n) {
                    out.push(LocalEvent::Posted(n));
                }
            }
            for id in self.seen.difference(&ids) {
                out.push(LocalEvent::Removed { id: id.clone() });
            }
        }
        self.seen = ids;
        self.primed = true;
        out
    }
}

#[allow(dead_code)]
const POLL: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
    use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds, UserNotification};
    use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

    fn read(n: &UserNotification) -> windows::core::Result<Notification> {
        let id = n.Id()?.to_string();
        let app = n.AppInfo().and_then(|a| a.DisplayInfo()).and_then(|d| d.DisplayName()).map(|s| s.to_string()).unwrap_or_default();
        let binding = n.Notification()?.Visual()?.GetBinding(&KnownNotificationBindings::ToastGeneric()?)?;
        let texts: Vec<String> = binding.GetTextElements()?.into_iter().filter_map(|t| t.Text().ok()).map(|s| s.to_string()).collect();
        // DateTime is 100 ns ticks since 1601-01-01.
        let ticks = n.CreationTime()?.UniversalTime;
        let ms = (ticks / 10_000).saturating_sub(11_644_473_600_000).max(0) as u64;
        Ok(Notification {
            id,
            app,
            title: texts.first().cloned().unwrap_or_default(),
            body: texts.get(1..).map(|t| t.join("\n")).unwrap_or_default(),
            icon_png: None,
            timestamp_ms: ms,
        })
    }

    pub fn start(tx: mpsc::Sender<LocalEvent>) -> ListenerStatus {
        let listener = match UserNotificationListener::Current() {
            Ok(l) => l,
            Err(e) => {
                return ListenerStatus::Unsupported(format!(
                    "notification access needs the installed (MSIX) build of Tether: {e}"
                ))
            }
        };
        let mut status = listener.GetAccessStatus().unwrap_or(UserNotificationListenerAccessStatus::Unspecified);
        if status != UserNotificationListenerAccessStatus::Allowed {
            if let Ok(op) = listener.RequestAccessAsync() {
                status = op.join().unwrap_or(status);
            }
        }
        if status != UserNotificationListenerAccessStatus::Allowed {
            return ListenerStatus::NeedsPermission(
                "Allow Tether under Settings › Privacy & security › Notifications › Let apps access your notifications".into(),
            );
        }
        // Report a listener that can't read as such, rather than as running.
        match spawn_reader(tx).recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Err(e)) => ListenerStatus::Unsupported(format!("Windows didn't let Tether read notifications: {e}")),
            _ => ListenerStatus::Running,
        }
    }

    /// Poll for notifications on a thread of its own, and report how the
    /// first read went. The listener can only be used from the COM apartment
    /// it was created in, and the caller may be a UI thread (a single-threaded
    /// apartment), so the thread creates its own.
    fn spawn_reader(tx: mpsc::Sender<LocalEvent>) -> mpsc::Receiver<windows::core::Result<()>> {
        let (first_tx, first_rx) = mpsc::channel();
        std::thread::spawn(move || {
            // SAFETY: called once, at the start of a thread we own.
            let listener = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.and_then(|_| UserNotificationListener::Current()) {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!("reading notifications failed: {e}");
                    let _ = first_tx.send(Err(e));
                    return;
                }
            };
            let fetch = || -> windows::core::Result<Vec<Notification>> {
                let list = listener.GetNotificationsAsync(NotificationKinds::Toast)?.join()?;
                Ok(list.into_iter().filter_map(|n| read(&n).ok()).collect())
            };
            let mut first = fetch();
            // Windows may still be starting up when Tether starts at login.
            for _ in 0..3 {
                if first.is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
                first = fetch();
            }
            let mut diff = Diff::default();
            match first {
                Ok(list) => {
                    diff.update(list);
                    let _ = first_tx.send(Ok(()));
                }
                Err(e) => {
                    tracing::warn!("reading notifications failed: {e}");
                    let _ = first_tx.send(Err(e));
                    return;
                }
            }
            // Log a failure once, not on every poll.
            let mut failing = false;
            loop {
                std::thread::sleep(POLL);
                match fetch() {
                    Ok(list) => {
                        failing = false;
                        for ev in diff.update(list) {
                            if tx.send(ev).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        if !failing {
                            tracing::warn!("reading notifications failed: {e}");
                        }
                        failing = true;
                    }
                }
            }
        });
        first_rx
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED;

        /// The desktop app starts the listener on its UI thread.
        #[test]
        fn reads_when_started_from_a_ui_thread() {
            let first = std::thread::spawn(|| {
                unsafe { RoInitialize(RO_INIT_SINGLETHREADED) }.unwrap();
                spawn_reader(mpsc::channel().0).recv_timeout(std::time::Duration::from_secs(30)).expect("no answer")
            })
            .join()
            .unwrap();
            // Reading may not be allowed on this machine, but the listener
            // must never be used from the wrong thread.
            const RPC_E_WRONG_THREAD: windows::core::HRESULT = windows::core::HRESULT(0x8001010Eu32 as i32);
            if let Err(e) = first {
                assert_ne!(e.code(), RPC_E_WRONG_THREAD, "{e}");
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::path::PathBuf;

    /// Seconds between 1970 and 2001 (Core Data's epoch).
    const MAC_EPOCH: f64 = 978_307_200.0;

    fn db_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        // macOS 15 and later
        let new = home.join("Library/Group Containers/group.com.apple.usernoted/db2/db");
        if new.exists() {
            return Some(new);
        }
        // macOS 14 and earlier
        let out = std::process::Command::new("getconf").arg("DARWIN_USER_DIR").output().ok()?;
        let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let old = dir.join("com.apple.notificationcenter/db2/db");
        old.exists().then_some(old)
    }

    fn app_name(bundle: &str) -> String {
        // "com.apple.mail" -> "Mail"
        let last = bundle.rsplit('.').next().unwrap_or(bundle);
        let mut c = last.chars();
        match c.next() {
            Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            None => bundle.to_string(),
        }
    }

    fn parse(rec_id: i64, bundle: &str, data: &[u8], delivered: f64) -> Option<Notification> {
        let v: plist::Value = plist::from_bytes(data).ok()?;
        let req = v.as_dictionary()?.get("req")?.as_dictionary()?;
        let s = |k: &str| req.get(k).and_then(|v| v.as_string()).unwrap_or("").to_string();
        let (title, sub, body) = (s("titl"), s("subt"), s("body"));
        let body = if sub.is_empty() { body } else { format!("{sub}\n{body}") };
        Some(Notification {
            id: rec_id.to_string(),
            app: app_name(bundle),
            title,
            body,
            icon_png: None,
            timestamp_ms: ((delivered + MAC_EPOCH) * 1000.0) as u64,
        })
    }

    fn read_all(path: &PathBuf) -> Result<Vec<Notification>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut stmt = conn.prepare(
            "SELECT r.rec_id, a.identifier, r.data, r.delivered_date FROM record r JOIN app a ON a.app_id = r.app_id \
             ORDER BY r.rec_id DESC LIMIT 200",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Vec<u8>>(2)?, row.get::<_, f64>(3).unwrap_or(0.0)))
        })?;
        Ok(rows.filter_map(|r| r.ok()).filter_map(|(id, b, d, t)| parse(id, &b, &d, t)).collect())
    }

    pub fn start(tx: mpsc::Sender<LocalEvent>) -> ListenerStatus {
        let Some(path) = db_path() else {
            return ListenerStatus::Unsupported("could not find the Notification Center database on this macOS version".into());
        };
        if let Err(e) = read_all(&path) {
            tracing::info!("notification database not readable: {e}");
            return ListenerStatus::NeedsPermission(
                "Allow Tether under System Settings › Privacy & Security › Full Disk Access to sync notifications".into(),
            );
        }
        std::thread::spawn(move || {
            let mut diff = Diff::default();
            loop {
                match read_all(&path) {
                    Ok(list) => {
                        for ev in diff.update(list) {
                            if tx.send(ev).is_err() {
                                return;
                            }
                        }
                    }
                    Err(e) => tracing::warn!("reading notifications failed: {e}"),
                }
                std::thread::sleep(POLL);
            }
        });
        ListenerStatus::Running
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn start(_tx: mpsc::Sender<LocalEvent>) -> ListenerStatus {
        ListenerStatus::Unsupported("reading notifications is only available on Windows and macOS".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(id: &str) -> Notification {
        Notification { id: id.into(), app: "A".into(), title: "t".into(), body: "b".into(), icon_png: None, timestamp_ms: 0 }
    }

    #[test]
    fn notifications_from_the_other_computer_are_not_sent_back() {
        let mut d = Diff::default();
        d.update(vec![]);
        remember_shown("Lunch?", "Messages\nAt noon");
        let read = |id: &str| Notification {
            id: id.into(),
            app: "Windows PowerShell".into(),
            title: "Lunch?".into(),
            body: "from Mac\nMessages\nAt noon".into(),
            icon_png: None,
            timestamp_ms: 0,
        };
        assert!(d.update(vec![read("1")]).is_empty());
        // Only the one we showed is held back.
        assert_eq!(d.update(vec![read("1"), read("2")]), vec![LocalEvent::Posted(read("2"))]);
    }

    #[test]
    fn diff_reports_only_changes_after_first_poll() {
        let mut d = Diff::default();
        assert!(d.update(vec![n("1"), n("2")]).is_empty());
        let ev = d.update(vec![n("2"), n("3")]);
        assert!(ev.contains(&LocalEvent::Posted(n("3"))));
        assert!(ev.contains(&LocalEvent::Removed { id: "1".into() }));
        assert_eq!(ev.len(), 2);
        assert!(d.update(vec![n("2"), n("3")]).is_empty());
    }
}
