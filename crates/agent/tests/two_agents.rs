//! Two agents on loopback, with fake OS backends, exercising every feature
//! end to end over real QUIC connections.

use anyhow::Result;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tether_agent::{Agent, AgentConfig, AgentEvent, Backends};
use tether_capture::{DisplayGeometry, ScreenSource, TestPattern};
use tether_clipboard::ClipboardBackend;
use tether_input::InputInjector;
use tether_net::RemotePolicy;
use tether_proto::{ClipboardContent, DisplayInfo, InputEvent, Key, SystemAction};

#[derive(Clone, Default)]
struct Fakes {
    clipboard: Arc<Mutex<Option<ClipboardContent>>>,
    /// Files on the fake clipboard (copied in a file manager).
    clip_files: Arc<Mutex<Option<Vec<PathBuf>>>>,
    injected: Arc<Mutex<Vec<InputEvent>>>,
    actions: Arc<Mutex<Vec<SystemAction>>>,
    /// Pretend input can't be injected (macOS without Accessibility).
    no_inject: Arc<std::sync::atomic::AtomicBool>,
    /// Give the computer a second, wider screen (id 1).
    two_screens: bool,
    /// The screens input was aimed at.
    targets: Arc<Mutex<Vec<DisplayGeometry>>>,
}

struct SharedClipboard(Arc<Mutex<Option<ClipboardContent>>>, Arc<Mutex<Option<Vec<PathBuf>>>>);
impl ClipboardBackend for SharedClipboard {
    fn read(&mut self) -> Result<Option<ClipboardContent>> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn write(&mut self, c: &ClipboardContent) -> Result<()> {
        *self.0.lock().unwrap() = Some(c.clone());
        *self.1.lock().unwrap() = None;
        Ok(())
    }
    fn read_files(&mut self) -> Result<Option<Vec<PathBuf>>> {
        Ok(self.1.lock().unwrap().clone())
    }
    fn write_files(&mut self, paths: &[PathBuf]) -> Result<()> {
        *self.1.lock().unwrap() = Some(paths.to_vec());
        Ok(())
    }
}

struct SharedInjector(Arc<Mutex<Vec<InputEvent>>>, Arc<Mutex<Vec<DisplayGeometry>>>);
impl InputInjector for SharedInjector {
    fn inject(&mut self, ev: InputEvent) -> Result<()> {
        self.0.lock().unwrap().push(ev);
        Ok(())
    }
    fn set_target(&mut self, geo: DisplayGeometry) {
        self.1.lock().unwrap().push(geo);
    }
}

fn backends(f: &Fakes) -> Backends {
    let (cb, inj, act) = (f.clipboard.clone(), f.injected.clone(), f.actions.clone());
    let files = f.clip_files.clone();
    let no_inject = f.no_inject.clone();
    let (two, targets) = (f.two_screens, f.targets.clone());
    Backends {
        clipboard: Some(Arc::new(move || Ok(Box::new(SharedClipboard(cb.clone(), files.clone())) as Box<dyn ClipboardBackend>))),
        injector: Arc::new(move || Ok(Box::new(SharedInjector(inj.clone(), targets.clone())) as Box<dyn InputInjector>)),
        screen: Arc::new(|display, fps| {
            let (w, h) = if display == Some(1) { (400, 160) } else { (320, 240) };
            Ok(Box::new(TestPattern::new(w, h, fps)) as Box<dyn ScreenSource>)
        }),
        displays: Arc::new(move || {
            let mut d = vec![(
                DisplayInfo { id: 0, name: "Test".into(), width: 640, height: 480, primary: true, frame: tether_proto::Frame { x: 0, y: 0, w: 640, h: 480 } },
                DisplayGeometry { x: 0, y: 0, width: 640, height: 480 },
            )];
            if two {
                d.push((
                    DisplayInfo { id: 1, name: "Wide".into(), width: 400, height: 160, primary: false, frame: tether_proto::Frame { x: 640, y: 0, w: 400, h: 160 } },
                    DisplayGeometry { x: 640, y: 0, width: 400, height: 160 },
                ));
            }
            d
        }),
        notifications: false,
        show_notification: Arc::new(|_, _| {}),
        system_action: Arc::new(move |a| {
            act.lock().unwrap().push(a);
            Ok(())
        }),
        kvm_hook: false,
        audio: false,
        can_inject: Arc::new(move || !no_inject.load(std::sync::atomic::Ordering::SeqCst)),
    }
}

async fn agent(dir: &std::path::Path, f: &Fakes) -> Agent {
    let viewer = PathBuf::from(env!("CARGO_BIN_EXE_tetherd"));
    let cfg = AgentConfig {
        config_dir: dir.to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        discovery: None,
        viewer_command: Some((viewer, vec!["--headless-viewer".into()])),
        backends: backends(f),
    };
    let a = Agent::start(cfg).await.unwrap();
    let mut s = a.settings();
    s.download_dir = dir.join("downloads");
    a.set_settings(s).unwrap();
    a
}

async fn wait_for<F: Fn() -> bool>(what: &str, f: F) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn next_event<F: Fn(&AgentEvent) -> bool>(rx: &mut tokio::sync::broadcast::Receiver<AgentEvent>, f: F) -> AgentEvent {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Ok(e) if f(&e) => return e,
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await
    .expect("event did not arrive")
}

fn online(a: &Agent, id: &str) -> bool {
    a.peers().iter().any(|p| p.id == id && p.online)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_and_use_every_feature() {
    let _ = tracing_subscriber::fmt().with_test_writer().with_env_filter("info").try_init();
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (fa, fb) = (Fakes::default(), Fakes::default());
    *fa.clipboard.lock().unwrap() = Some(ClipboardContent::Text("a-start".into()));
    *fb.clipboard.lock().unwrap() = Some(ClipboardContent::Text("b-start".into()));
    let a = agent(da.path(), &fa).await;
    let b = agent(db.path(), &fb).await;
    let (ida, idb) = (a.device_id(), b.device_id());
    let b_addr = b.local_addr().unwrap().to_string();

    // --- Pairing: a wrong code fails, the right one works.
    let code = b.open_pairing();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    assert!(a.pair(&b_addr, wrong).await.is_err());
    let peer = a.pair(&b_addr, &code).await.unwrap();
    assert_eq!(peer.id, idb);
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;

    // Unpaired devices are refused.
    let stranger_dir = tempfile::tempdir().unwrap();
    let stranger = agent(stranger_dir.path(), &Fakes::default()).await;
    assert!(stranger.connect(b.local_addr().unwrap()).await.is_err());

    // --- Clipboard: A copies, B receives, nothing echoes back.
    tokio::time::sleep(Duration::from_millis(700)).await; // let both prime their startup content
    *fa.clipboard.lock().unwrap() = Some(ClipboardContent::Text("hello from A".into()));
    wait_for("clipboard sync", || fb.clipboard.lock().unwrap().as_ref() == Some(&ClipboardContent::Text("hello from A".into()))).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(fa.clipboard.lock().unwrap().as_ref(), Some(&ClipboardContent::Text("hello from A".into())));

    // --- File transfer A → B.
    let mut ev_b = b.subscribe();
    let src = da.path().join("notes.txt");
    std::fs::write(&src, b"tether file transfer test").unwrap();
    a.send_files(&idb, vec![src]).unwrap();
    let done = next_event(&mut ev_b, |e| matches!(e, AgentEvent::FileFinished { incoming: true, .. })).await;
    let AgentEvent::FileFinished { path: Some(path), error: None, transfer_id, .. } = done else { panic!("{done:?}") };
    assert!(transfer_id < 1 << 53, "ids must survive JavaScript numbers");
    assert_eq!(std::fs::read(path).unwrap(), b"tether file transfer test");

    // --- System actions are refused until allowed.
    let mut ev_a = a.subscribe();
    a.system_action(&idb, SystemAction::Lock).await.unwrap();
    let r = next_event(&mut ev_a, |e| matches!(e, AgentEvent::SystemActionResult { .. })).await;
    assert!(matches!(r, AgentEvent::SystemActionResult { ok: false, .. }));
    let mut perms = b.peers().into_iter().find(|p| p.id == ida).unwrap().permissions.unwrap();
    perms.system_actions = true;
    b.set_permissions(&ida, perms.clone()).unwrap();
    a.system_action(&idb, SystemAction::Lock).await.unwrap();
    let r = next_event(&mut ev_a, |e| matches!(e, AgentEvent::SystemActionResult { .. })).await;
    assert!(matches!(r, AgentEvent::SystemActionResult { ok: true, .. }));
    wait_for("lock performed", || fb.actions.lock().unwrap().as_slice() == [SystemAction::Lock]).await;

    // --- Remote desktop A views B; B is asked first.
    let mut ev_b = b.subscribe();
    a.start_remote(&idb, None).await.unwrap();
    let req = next_event(&mut ev_b, |e| matches!(e, AgentEvent::RemoteRequest { .. })).await;
    let AgentEvent::RemoteRequest { request_id, .. } = req else { unreachable!() };
    assert!(request_id < 1 << 53, "ids must survive JavaScript numbers");
    b.answer_remote_request(request_id, true);
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::RemoteRequestClosed { request_id: r } if *r == request_id)).await;
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::Hosting { active: true, .. })).await;
    // The headless viewer decodes frames, sends a key press and a click position, then closes.
    let ended = next_event(&mut ev_a, |e| matches!(e, AgentEvent::Viewing { active: false, .. })).await;
    assert!(matches!(&ended, AgentEvent::Viewing { reason: Some(r), .. } if r.contains("closed")), "{ended:?}");
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::Hosting { active: false, .. })).await;
    // Input is injected on its own thread, so the final release can land
    // just after the session reports that it ended.
    wait_for("keys released", || fb.injected.lock().unwrap().contains(&InputEvent::ReleaseAll)).await;
    let injected = fb.injected.lock().unwrap().clone();
    assert!(injected.contains(&InputEvent::Key { key: Key::KeyA, down: true }), "{injected:?}");
    assert!(injected.contains(&InputEvent::MouseMove { x: 0.5, y: 0.5 }));

    // --- Denied when the host's policy says so.
    perms.remote_control = RemotePolicy::Deny;
    b.set_permissions(&ida, perms.clone()).unwrap();
    a.start_remote(&idb, None).await.unwrap();
    let r = next_event(&mut ev_a, |e| matches!(e, AgentEvent::Viewing { active: false, .. })).await;
    assert!(matches!(&r, AgentEvent::Viewing { reason: Some(r), .. } if r.contains("declined")), "{r:?}");

    // --- And works the other way round (B views A), with "always allow".
    let mut pa = a.peers().into_iter().find(|p| p.id == idb).unwrap().permissions.unwrap();
    pa.remote_control = RemotePolicy::AlwaysAllow;
    a.set_permissions(&idb, pa).unwrap();
    let mut ev_b = b.subscribe();
    b.start_remote(&ida, None).await.unwrap();
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::Viewing { active: true, .. })).await;
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::Viewing { active: false, .. })).await;
    assert!(fa.injected.lock().unwrap().contains(&InputEvent::Key { key: Key::KeyA, down: true }));

    // --- Unpairing drops the connection and stops reconnection.
    a.unpair(&idb).unwrap();
    wait_for("disconnect", || !online(&b, &ida)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_requires_open_window() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = agent(da.path(), &Fakes::default()).await;
    let b = agent(db.path(), &Fakes::default()).await;
    let err = a.pair(&b.local_addr().unwrap().to_string(), "123456").await.unwrap_err();
    assert!(err.to_string().contains("not accepting pairing"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnects_after_restart() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let idb = b.device_id();
    wait_for("connection", || online(&a, &idb)).await;
    a.shutdown().await;
    wait_for("disconnect", || !online(&b, &a.device_id())).await;
    // A fresh agent with the same identity (same config dir).
    let cfg = AgentConfig {
        config_dir: da.path().to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        discovery: None,
        viewer_command: None,
        backends: backends(&fakes),
    };
    let a2 = Agent::start(cfg).await.unwrap();
    assert_eq!(a2.device_id(), a.device_id());
    a2.connect(b.local_addr().unwrap()).await.unwrap();
    wait_for("reconnect", || online(&a2, &idb)).await;
}

/// A UI calls the synchronous methods from its own main thread, outside any
/// Tokio runtime. None of them may panic there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_methods_work_outside_the_runtime() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let idb = b.device_id();
    wait_for("connection", || online(&a, &idb)).await;
    let file = da.path().join("x.txt");
    std::fs::write(&file, b"x").unwrap();

    let (a2, idb2) = (a.clone(), idb.clone());
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        let code = a2.open_pairing();
        assert_eq!(code.len(), 6);
        a2.close_pairing();
        a2.set_settings(a2.settings()).unwrap();
        let perms = a2.peers().into_iter().find(|p| p.id == idb2).unwrap().permissions.unwrap();
        a2.set_permissions(&idb2, perms).unwrap();
        a2.send_files(&idb2, vec![file]).unwrap();
        a2.stop_remote(&idb2);
        a2.stop_hosting(&idb2);
        a2.answer_remote_request(1, false);
        a2.unpair(&idb2).unwrap();
    })
    .join()
    .expect("a synchronous method panicked outside the runtime");
}

/// The viewer gives up while the host is still being asked: the host's
/// prompt closes, and a fresh request afterwards works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_request_closes_the_prompt() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;

    let mut ev_a = a.subscribe();
    let mut ev_b = b.subscribe();
    a.start_remote(&idb, None).await.unwrap();
    assert!(a.peers().into_iter().find(|p| p.id == idb).unwrap().viewing, "pending request shows as viewing");
    let req = next_event(&mut ev_b, |e| matches!(e, AgentEvent::RemoteRequest { .. })).await;
    let AgentEvent::RemoteRequest { request_id, .. } = req else { unreachable!() };
    a.stop_remote(&idb);
    next_event(&mut ev_a, |e| matches!(e, AgentEvent::Viewing { active: false, .. })).await;
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::RemoteRequestClosed { request_id: r } if *r == request_id)).await;
    assert!(!a.peers().into_iter().find(|p| p.id == idb).unwrap().viewing);

    // A new request is asked afresh and works.
    a.start_remote(&idb, None).await.unwrap();
    let req = next_event(&mut ev_b, |e| matches!(e, AgentEvent::RemoteRequest { .. })).await;
    let AgentEvent::RemoteRequest { request_id: id2, .. } = req else { unreachable!() };
    assert_ne!(id2, request_id);
    b.answer_remote_request(id2, true);
    next_event(&mut ev_a, |e| matches!(e, AgentEvent::Viewing { active: true, .. })).await;
    a.stop_remote(&idb);
    next_event(&mut ev_b, |e| matches!(e, AgentEvent::Hosting { active: false, .. })).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn speed_test_measures_and_is_remembered() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let idb = b.device_id();
    wait_for("connection", || online(&a, &idb)).await;

    let mut ev = a.subscribe();
    let link = a.speed_test(&idb).await.unwrap();
    assert!(link.down_mbps > 10.0 && link.up_mbps > 10.0, "{link:?}");
    let e = next_event(&mut ev, |e| matches!(e, AgentEvent::SpeedTest { .. })).await;
    assert!(matches!(e, AgentEvent::SpeedTest { result: Some(_), error: None, .. }), "{e:?}");
    let view = a.peers().into_iter().find(|p| p.id == idb).unwrap();
    assert_eq!(view.link, Some(link));
    // A second test right after works too (the responder is free again).
    a.speed_test(&idb).await.unwrap();
}

/// One computer's Tether is killed and started again, so it never says
/// goodbye. The other must take it back at once, not call it a duplicate of
/// the dead connection until that times out (15 s), and a speed test caught
/// in between must finish on the new connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_peer_is_taken_back_at_once() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let a_addr = a.local_addr().unwrap();
    // B runs on its own runtime, so it can vanish without closing anything.
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let (dir, f) = (db.path().to_path_buf(), fakes.clone());
    let b = rt.spawn(async move { agent(&dir, &f).await }).await.unwrap();
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;

    rt.shutdown_background();
    std::mem::forget(b);
    assert!(online(&a, &idb), "A can't know yet");
    let a = Arc::new(a);
    let test = tokio::spawn({
        let (a, idb) = (a.clone(), idb.clone());
        async move { a.speed_test(&idb).await }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let b2 = agent(db.path(), &fakes).await;
    let t = std::time::Instant::now();
    // B also dials by itself soon after starting; whichever attempt loses
    // reports an error, so only the outcome counts.
    let _ = b2.connect(a_addr).await;
    wait_for("B back online", || online(&b2, &ida)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(online(&a, &idb) && online(&b2, &ida), "dropped after reconnecting");
    assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
    let link = tokio::time::timeout(Duration::from_secs(12), test).await.expect("speed test hung").unwrap().unwrap();
    assert!(link.down_mbps > 10.0 && link.up_mbps > 10.0, "{link:?}");
}

/// Both devices connect to each other at the same moment (e.g. both just
/// restarted). They must settle on one connection, not drop both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_connects_settle_on_one_connection() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let start = |dir: PathBuf| {
        let fakes = &fakes;
        async move {
            Agent::start(AgentConfig {
                config_dir: dir,
                listen: "127.0.0.1:0".parse().unwrap(),
                discovery: None,
                viewer_command: None,
                backends: backends(fakes),
            })
            .await
            .unwrap()
        }
    };
    let mut a = start(da.path().to_path_buf()).await;
    let mut b = start(db.path().to_path_buf()).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("paired", || online(&a, &idb) && online(&b, &ida)).await;
    for round in 0..8 {
        a.shutdown().await;
        b.shutdown().await;
        a = start(da.path().to_path_buf()).await;
        b = start(db.path().to_path_buf()).await;
        let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let (ra, rb) = tokio::join!(a.connect(ba), b.connect(aa));
        let _ = (ra, rb);
        let t = std::time::Instant::now();
        wait_for(&format!("round {round}: both online"), || online(&a, &idb) && online(&b, &ida)).await;
        // Well before the 10 s reconnect timer could have rescued it.
        assert!(t.elapsed() < Duration::from_secs(3), "round {round}: took {:?}", t.elapsed());
        // And they stay online (nothing closes the surviving connection).
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(online(&a, &idb) && online(&b, &ida), "round {round}: dropped after settling");
    }
}

/// An offline device shows why it couldn't be reached, and Reconnect brings
/// it back as soon as it's there again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_peers_explain_and_reconnect() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let b_addr = b.local_addr().unwrap();
    let code = b.open_pairing();
    a.pair(&b_addr.to_string(), &code).await.unwrap();
    let idb = b.device_id();
    wait_for("connection", || online(&a, &idb)).await;
    let view = |a: &Agent| a.peers().into_iter().find(|p| p.id == idb).unwrap();
    assert_eq!(view(&a).last_addr.as_deref(), Some(b_addr.to_string().as_str()));
    assert!(view(&a).last_error.is_none());

    b.shutdown().await;
    wait_for("disconnect", || !online(&a, &idb)).await;
    assert!(a.reconnect(&idb).await.is_err());
    assert!(view(&a).last_error.is_some(), "{:?}", view(&a));

    // Back on a new address: connecting there clears the error, and
    // Reconnect now has a working address.
    let b2 = Agent::start(AgentConfig {
        config_dir: db.path().to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        discovery: None,
        viewer_command: None,
        backends: backends(&fakes),
    })
    .await
    .unwrap();
    a.connect(b2.local_addr().unwrap()).await.unwrap();
    wait_for("reconnect", || online(&a, &idb)).await;
    assert!(view(&a).last_error.is_none());
    assert_eq!(view(&a).last_addr, Some(b2.local_addr().unwrap().to_string()));
    a.reconnect(&idb).await.unwrap();
    drop(b2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arranged_screens_mirror_on_the_other_computer() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;

    // Each side sees the other's screens, with their place in its coordinates.
    let peer = a.peers().into_iter().find(|p| p.id == idb).unwrap();
    assert_eq!(peer.displays.len(), 1);
    assert_eq!(peer.displays[0].frame, tether_proto::Frame { x: 0, y: 0, w: 640, h: 480 });
    assert_eq!(a.displays()[0].frame.w, 640);

    // B to the right of A and a little lower; on B, A is to the left and higher.
    let mut perms = peer.permissions.unwrap();
    perms.kvm = true;
    perms.layout = Some(tether_net::Layout { dx: 640, dy: 100 });
    a.set_permissions(&idb, perms).unwrap();
    let mirrored = || b.peers().into_iter().find(|p| p.id == ida).and_then(|p| p.permissions).and_then(|p| p.layout);
    wait_for("layout on B", || mirrored().is_some()).await;
    assert_eq!(mirrored(), Some(tether_net::Layout { dx: -640, dy: -100 }));
    // Sharing stays B's own choice.
    assert!(!b.peers().into_iter().find(|p| p.id == ida).unwrap().permissions.unwrap().kvm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copied_files_paste_on_the_other_computer() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (fa, fb) = (Fakes::default(), Fakes::default());
    *fa.clipboard.lock().unwrap() = Some(ClipboardContent::Text("start".into()));
    *fb.clipboard.lock().unwrap() = Some(ClipboardContent::Text("start".into()));
    let a = agent(da.path(), &fa).await;
    let b = agent(db.path(), &fb).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;
    tokio::time::sleep(Duration::from_millis(700)).await; // first clipboard poll

    // A folder with a subfolder, and a loose file, copied in A's file manager.
    let src = da.path().join("src");
    std::fs::create_dir_all(src.join("Holiday/raw")).unwrap();
    let big: Vec<u8> = (0..700_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(src.join("Holiday/beach.jpg"), &big).unwrap();
    std::fs::write(src.join("Holiday/raw/beach.cr3"), b"raw bytes").unwrap();
    std::fs::write(src.join("notes.txt"), b"remember sunscreen").unwrap();
    let mut events = b.subscribe();
    *fa.clip_files.lock().unwrap() = Some(vec![src.join("Holiday"), src.join("notes.txt")]);

    let done = next_event(&mut events, |e| matches!(e, AgentEvent::FileFinished { name, .. } if name.starts_with("Clipboard"))).await;
    let AgentEvent::FileFinished { name, error, incoming, .. } = done else { unreachable!() };
    assert_eq!((name.as_str(), error, incoming), ("Clipboard: 3 files", None, true));
    wait_for("files on B's clipboard", || fb.clip_files.lock().unwrap().is_some()).await;
    let pasted = fb.clip_files.lock().unwrap().clone().unwrap();
    assert_eq!(pasted.len(), 2);
    assert!(pasted[0].ends_with("Holiday") && pasted[1].ends_with("notes.txt"), "{pasted:?}");
    assert!(!pasted[0].starts_with(da.path()), "B pastes its own copies");
    assert_eq!(std::fs::read(pasted[0].join("beach.jpg")).unwrap(), big);
    assert_eq!(std::fs::read(pasted[0].join("raw/beach.cr3")).unwrap(), b"raw bytes");
    assert_eq!(std::fs::read(&pasted[1]).unwrap(), b"remember sunscreen");

    // B doesn't offer them back to A.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(fa.clip_files.lock().unwrap().as_ref().unwrap()[0], src.join("Holiday"));
    assert!(!std::fs::read_dir(da.path()).unwrap().any(|e| e.unwrap().file_name() == "clipboard-cache"));

    // Over the size limit: nothing is fetched, and B says why.
    let mut s = b.settings();
    s.clipboard_files_max_mb = 1;
    b.set_settings(s).unwrap();
    std::fs::write(src.join("other.txt"), vec![0u8; 1_500_000]).unwrap();
    *fa.clip_files.lock().unwrap() = Some(vec![src.join("other.txt")]);
    let e = next_event(&mut events, |e| matches!(e, AgentEvent::Error { .. })).await;
    assert!(format!("{e:?}").contains("too big"), "{e:?}");

    // With files turned off for A, copies from A aren't fetched.
    let mut p = b.peers().into_iter().find(|p| p.id == ida).unwrap().permissions.unwrap();
    p.files = false;
    b.set_permissions(&ida, p).unwrap();
    let mut s = b.settings();
    s.clipboard_files_max_mb = 500;
    b.set_settings(s).unwrap();
    std::fs::write(src.join("third.txt"), b"y").unwrap();
    *fa.clip_files.lock().unwrap() = Some(vec![src.join("third.txt")]);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(fb.clip_files.lock().unwrap().as_ref().unwrap()[0].ends_with("Holiday"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_dragged_across_land_in_downloads_and_are_shown() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fakes = Fakes::default();
    let a = agent(da.path(), &fakes).await;
    let b = agent(db.path(), &fakes).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;

    let src = da.path().join("src");
    std::fs::create_dir_all(src.join("Report")).unwrap();
    std::fs::write(src.join("Report/draft.docx"), b"draft").unwrap();
    std::fs::write(src.join("Report/figure.png"), b"png").unwrap();
    let mut events = b.subscribe();
    a.drag_files_to(&idb, vec![src.join("Report")]);
    let shown = next_event(&mut events, |e| matches!(e, AgentEvent::Reveal { .. })).await;
    let AgentEvent::Reveal { path } = shown else { unreachable!() };
    let folder = db.path().join("downloads").join("Report");
    assert_eq!(PathBuf::from(&path), folder);
    assert_eq!(std::fs::read(folder.join("draft.docx")).unwrap(), b"draft");
    assert_eq!(std::fs::read(folder.join("figure.png")).unwrap(), b"png");
    let done = next_event(&mut events, |e| matches!(e, AgentEvent::FileFinished { .. })).await;
    assert!(matches!(done, AgentEvent::FileFinished { ref name, error: None, .. } if name == "2 files"), "{done:?}");

    // With files from A turned off, B refuses and A says why.
    let mut p = b.peers().into_iter().find(|p| p.id == ida).unwrap().permissions.unwrap();
    p.files = false;
    b.set_permissions(&ida, p).unwrap();
    let mut a_events = a.subscribe();
    a.drag_files_to(&idb, vec![src.join("Report/draft.docx")]);
    let e = next_event(&mut a_events, |e| matches!(e, AgentEvent::Error { .. })).await;
    assert!(format!("{e:?}").contains("turned off"), "{e:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn viewer_is_told_when_the_host_cannot_be_controlled() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (fa, fb) = (Fakes::default(), Fakes::default());
    fb.no_inject.store(true, std::sync::atomic::Ordering::SeqCst);
    let a = agent(da.path(), &fa).await;
    let b = agent(db.path(), &fb).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;
    let mut perms = b.peers().into_iter().find(|p| p.id == ida).unwrap().permissions.unwrap();
    perms.remote_control = RemotePolicy::AlwaysAllow;
    b.set_permissions(&ida, perms).unwrap();

    let (mut ev_a, mut ev_b) = (a.subscribe(), b.subscribe());
    a.start_remote(&idb, None).await.unwrap();
    // The viewer hears why its clicks do nothing; the host is told how to fix it.
    let e = next_event(&mut ev_a, |e| matches!(e, AgentEvent::Error { .. })).await;
    assert!(format!("{e:?}").contains("Accessibility"), "{e:?}");
    let e = next_event(&mut ev_b, |e| matches!(e, AgentEvent::Error { .. })).await;
    assert!(format!("{e:?}").contains("click Fix"), "{e:?}");
    next_event(&mut ev_a, |e| matches!(e, AgentEvent::Viewing { active: false, .. })).await;
}

/// The host has two screens: the viewer switches to the second, and its
/// clicks then land there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn viewer_switches_to_the_other_screen() {
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let fa = Fakes::default();
    let fb = Fakes { two_screens: true, ..Fakes::default() };
    let a = agent(da.path(), &fa).await;
    let b = agent(db.path(), &fb).await;
    let code = b.open_pairing();
    a.pair(&b.local_addr().unwrap().to_string(), &code).await.unwrap();
    let (ida, idb) = (a.device_id(), b.device_id());
    wait_for("connection", || online(&a, &idb) && online(&b, &ida)).await;
    let mut perms = b.peers().into_iter().find(|p| p.id == ida).unwrap().permissions.unwrap();
    perms.remote_control = RemotePolicy::AlwaysAllow;
    b.set_permissions(&ida, perms).unwrap();

    let mut ev_a = a.subscribe();
    a.start_remote(&idb, None).await.unwrap();
    // The headless viewer switches screens, waits for the new picture, then
    // clicks and closes.
    let ended = next_event(&mut ev_a, |e| matches!(e, AgentEvent::Viewing { active: false, .. })).await;
    assert!(matches!(&ended, AgentEvent::Viewing { reason: Some(r), .. } if r.contains("closed")), "{ended:?}");
    wait_for("input", || fb.injected.lock().unwrap().contains(&InputEvent::MouseMove { x: 0.5, y: 0.5 })).await;
    let targets = fb.targets.lock().unwrap().clone();
    assert_eq!(targets.last().map(|g| g.width), Some(400), "input goes to the screen being shown: {targets:?}");
}
