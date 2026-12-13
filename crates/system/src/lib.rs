//! Wake-on-LAN and power actions (lock, sleep, restart, shut down), keeping
//! the display awake, running the user's hook commands, and using a Mac
//! with its lid closed.

mod awake;
mod lid;
mod vdisplay;
mod privacy;
pub use privacy::{cover_screens, PrivacyCover};
pub use awake::{keep_awake, open_url, run_hook_command, AwakeGuard};
pub use lid::{install_sleep_switch, lid_closed, set_sleep_disabled, sleep_disabled, sleep_switch_installed};
pub use vdisplay::{clamp_size as clamp_virtual_size, VirtualDisplay};

use anyhow::{bail, Result};
use tether_proto::SystemAction;

/// The 102-byte Wake-on-LAN "magic packet": 6×0xFF then the MAC 16 times.
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut p = [0xFFu8; 102];
    for i in 0..16 {
        p[6 + i * 6..12 + i * 6].copy_from_slice(&mac);
    }
    p
}

/// Broadcast a magic packet on UDP ports 9 and 7.
pub async fn wake(mac: [u8; 6]) -> Result<()> {
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await?;
    sock.set_broadcast(true)?;
    let p = magic_packet(mac);
    for port in [9u16, 7] {
        sock.send_to(&p, ("255.255.255.255", port)).await?;
    }
    Ok(())
}

pub fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// MAC addresses of this machine's network interfaces, for peers to wake it.
pub fn local_macs() -> Vec<[u8; 6]> {
    let mut out: Vec<[u8; 6]> = Vec::new();
    if let Ok(iter) = mac_address::MacAddressIterator::new() {
        for m in iter {
            let b = m.bytes();
            if b != [0; 6] && !out.contains(&b) {
                out.push(b);
            }
        }
    }
    out
}

/// Run a power action on this machine.
pub fn perform(action: SystemAction) -> Result<()> {
    tracing::info!(?action, "performing system action");
    imp::perform(action)
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let status = std::process::Command::new(cmd).args(args).status()?;
    if !status.success() {
        bail!("{cmd} exited with {status}");
    }
    Ok(())
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    pub fn perform(action: SystemAction) -> Result<()> {
        match action {
            SystemAction::Lock => run("rundll32.exe", &["user32.dll,LockWorkStation"]),
            // SetSuspendState(hibernate=0, force=1, disableWake=0)
            SystemAction::Sleep => run("rundll32.exe", &["powrprof.dll,SetSuspendState", "0,1,0"]),
            SystemAction::Restart => run("shutdown.exe", &["/r", "/t", "0"]),
            SystemAction::Shutdown => run("shutdown.exe", &["/s", "/t", "0"]),
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    pub fn perform(action: SystemAction) -> Result<()> {
        match action {
            // Sleeping the display locks the Mac when "require password
            // immediately" is on (the default).
            SystemAction::Lock => run("pmset", &["displaysleepnow"]),
            SystemAction::Sleep => run("pmset", &["sleepnow"]),
            SystemAction::Restart => run("osascript", &["-e", "tell application \"System Events\" to restart"]),
            SystemAction::Shutdown => run("osascript", &["-e", "tell application \"System Events\" to shut down"]),
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod imp {
    use super::*;
    pub fn perform(action: SystemAction) -> Result<()> {
        match action {
            SystemAction::Lock => run("loginctl", &["lock-session"]),
            SystemAction::Sleep => run("systemctl", &["suspend"]),
            SystemAction::Restart => run("systemctl", &["reboot"]),
            SystemAction::Shutdown => run("systemctl", &["poweroff"]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_layout() {
        let mac = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
        let p = magic_packet(mac);
        assert_eq!(&p[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&p[6 + i * 6..12 + i * 6], &mac);
        }
        assert_eq!(format_mac(&mac), "00:11:22:33:44:55");
    }

    #[tokio::test]
    async fn magic_packet_is_received_over_udp() {
        // Loopback stand-in for a broadcast.
        let rx = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mac = [1, 2, 3, 4, 5, 6];
        tx.send_to(&magic_packet(mac), rx.local_addr().unwrap()).await.unwrap();
        let mut buf = [0u8; 200];
        let n = rx.recv(&mut buf).await.unwrap();
        assert_eq!(n, 102);
        assert_eq!(&buf[6..12], &mac);
    }
}
