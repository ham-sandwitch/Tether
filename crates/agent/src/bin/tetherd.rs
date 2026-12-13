//! Headless Tether agent with a line-based console, plus the viewer entry
//! points the agent launches.
//!
//! ```text
//! tetherd [--config DIR] [--listen ADDR] [--no-discovery | --no-mdns]
//! tetherd --viewer ADDR TOKEN                 # the remote-desktop window
//! tetherd --headless-viewer ADDR TOKEN N      # test viewer: decode N frames, then quit
//! ```

use anyhow::{Context, Result};
use std::path::PathBuf;
use tether_agent::{Agent, AgentConfig};
use tether_proto::SystemAction;
use tokio::io::{AsyncBufReadExt, BufReader};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--viewer") {
        return tether_viewer::run(args.get(2).context("addr")?, args.get(3).context("token")?);
    }
    if args.get(1).map(String::as_str) == Some("--headless-viewer") {
        let n: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(5);
        return headless_viewer(args.get(2).context("addr")?, args.get(3).context("token")?, n);
    }
    tracing_subscriber::fmt().with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into())).init();
    tokio::runtime::Runtime::new()?.block_on(run(args))
}

/// Decodes `n` frames, asks for a window half the size and waits for frames
/// at that size; if the host has several screens, switches to another one
/// and waits for its picture. Then sends one key press and closes. Prints a
/// summary.
fn headless_viewer(addr: &str, token: &str, n: usize) -> Result<()> {
    use tether_codec::VideoDecoder;
    use tether_viewer::{read_msg, write_msg, FromViewer, ToViewer};
    let mut s = std::net::TcpStream::connect(addr)?;
    write_msg(&mut s, &FromViewer::Hello { token: token.into() })?;
    let mut dec = tether_codec::StripedDecoder::new()?;
    let mut decoded = 0;
    let mut size = (0, 0);
    let mut resized: Option<(u32, u32)> = None;
    let mut screens: Vec<u32> = Vec::new();
    let mut current = 0;
    // The screen we switched to, and the picture size before.
    let mut switch: Option<(u32, (u32, u32))> = None;
    let mut switched = false;
    loop {
        let resize_done = resized.is_some_and(|r| size.0 <= r.0 && size.1 <= r.1);
        if decoded >= n && resize_done {
            match switch {
                None if screens.len() > 1 => {
                    let to = *screens.iter().find(|&&id| id != current).unwrap_or(&current);
                    write_msg(&mut s, &FromViewer::SwitchDisplay { id: to })?;
                    switch = Some((to, size));
                }
                Some((to, before)) if current == to && size != before => {
                    switched = true;
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        if decoded == n && resized.is_none() {
            let r = (size.0 / 2, size.1 / 2);
            write_msg(&mut s, &FromViewer::Resize { width: r.0, height: r.1 })?;
            resized = Some(r);
        }
        if decoded > n + 300 {
            anyhow::bail!("the host never streamed at the new window size or screen");
        }
        match read_msg::<_, ToViewer>(&mut s)? {
            Some(ToViewer::Frame { data, .. }) => {
                // Like the real viewer: a frame that can't be decoded (one it
                // depends on was lost) means asking for a fresh keyframe.
                match dec.decode(&data) {
                    Ok(Some(img)) => {
                        size = (img.width, img.height);
                        decoded += 1;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("decode error: {e}; asking for a keyframe");
                        write_msg(&mut s, &FromViewer::RequestKeyframe)?;
                    }
                }
            }
            Some(ToViewer::Start { .. }) => {}
            Some(ToViewer::Status(note)) => eprintln!("status: {note:?}"),
            Some(ToViewer::Displays { list, current: c }) => {
                screens = list.into_iter().map(|(id, _)| id).collect();
                current = c;
            }
            Some(ToViewer::End { reason }) => anyhow::bail!("ended early: {reason}"),
            None => anyhow::bail!("agent closed"),
        }
    }
    let key = tether_proto::InputEvent::Key { key: tether_proto::Key::KeyA, down: true };
    write_msg(&mut s, &FromViewer::Input(key))?;
    write_msg(&mut s, &FromViewer::Input(tether_proto::InputEvent::MouseMove { x: 0.5, y: 0.5 }))?;
    std::thread::sleep(std::time::Duration::from_millis(300));
    write_msg(&mut s, &FromViewer::Closed)?;
    println!("decoded {decoded} frames at {}x{}{}", size.0, size.1, if switched { " after switching screens" } else { "" });
    Ok(())
}

async fn run(args: Vec<String>) -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut cfg = AgentConfig::desktop(Some((exe, vec!["--viewer".into()])))?;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                cfg.config_dir = PathBuf::from(args.get(i + 1).context("--config DIR")?);
                i += 1;
            }
            "--listen" => {
                cfg.listen = args.get(i + 1).context("--listen ADDR")?.parse()?;
                i += 1;
            }
            "--no-discovery" => cfg.discovery = None,
            // Find peers with the broadcast beacon only.
            "--no-mdns" => {
                if let Some(d) = cfg.discovery.as_mut() {
                    d.mdns = false;
                }
            }
            o => anyhow::bail!("unknown argument {o}"),
        }
        i += 1;
    }
    let agent = Agent::start(cfg).await?;
    println!("Tether {} listening on {}", agent.device_id(), agent.local_addr()?);
    let lan: Vec<String> = agent.local_addresses().iter().map(|a| a.to_string()).collect();
    println!("reachable at: {}", lan.join(", "));
    println!("commands: peers | open-pairing | pair <id|addr> <code> | connect <addr> | send <peer> <path> | view <peer> | stop <peer> | allow <peer> remote|system|kvm-left|kvm-right | lock <peer> | wake <peer> | quit");

    let mut events = agent.subscribe();
    tokio::spawn(async move {
        while let Ok(e) = events.recv().await {
            if !matches!(e, tether_agent::AgentEvent::PeersChanged | tether_agent::AgentEvent::FileProgress { .. }) {
                println!("event: {}", serde_json::to_string(&e).unwrap_or_default());
            }
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let w: Vec<&str> = line.split_whitespace().collect();
        let r: Result<()> = async {
            match w.as_slice() {
                ["peers"] => {
                    for p in agent.peers() {
                        println!("{} {:<20} paired={} online={}", p.id, p.name, p.paired, p.online);
                    }
                }
                ["open-pairing"] => println!("pairing code: {}", agent.open_pairing()),
                ["pair", target, code] => {
                    let p = agent.pair(target, code).await?;
                    println!("paired with {}", p.name);
                }
                ["connect", addr] => agent.connect(addr.parse()?).await?,
                ["send", peer, path] => {
                    agent.send_files(peer, vec![PathBuf::from(path)])?;
                }
                ["view", peer] => agent.start_remote(peer, None).await?,
                ["stop", peer] => agent.stop_remote(peer),
                ["allow", peer, what] => {
                    let mut p = agent
                        .peers()
                        .into_iter()
                        .find(|p| p.id == *peer)
                        .and_then(|p| p.permissions)
                        .context("not paired")?;
                    match *what {
                        "remote" => p.remote_control = tether_net::RemotePolicy::AlwaysAllow,
                        "system" => p.system_actions = true,
                        "kvm-left" => (p.kvm, p.kvm_edge) = (true, Some(tether_proto::Edge::Left)),
                        "kvm-right" => (p.kvm, p.kvm_edge) = (true, Some(tether_proto::Edge::Right)),
                        _ => anyhow::bail!("allow <peer> remote|system|kvm-left|kvm-right"),
                    }
                    agent.set_permissions(peer, p)?;
                }
                ["lock", peer] => agent.system_action(peer, SystemAction::Lock).await?,
                ["wake", peer] => agent.wake(peer).await?,
                ["quit"] => std::process::exit(0),
                [] => {}
                _ => println!("unknown command"),
            }
            Ok(())
        }
        .await;
        if let Err(e) = r {
            println!("error: {e:#}");
        }
    }
    Ok(())
}
