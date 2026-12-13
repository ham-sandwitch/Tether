# Tether

Tether links your Windows and Mac computers on the same network:

- **Remote desktop, both ways.** View and control the other computer's screen from either side.
- **Notification sync.** Notifications on one computer appear on the other.
- **Clipboard sync.** Copy on one computer, paste on the other: text, images, and files and folders copied in Explorer or Finder (fetched in the background, up to a size you choose in Settings).
- **File transfer.** Drop files on a device to send them. Interrupted transfers resume, and every file is checked with SHA-256 when it arrives.
- **Shared keyboard and mouse.** Arrange both computers' screens the way they sit on your desk, then move the pointer across to control the other computer with this keyboard and mouse, like a software KVM switch.
- **Drag files across (experimental).** With shared keyboard & mouse, drag files to the screen edge that leads to the other computer and drop them on the blue bar that appears: the pointer moves across and the files arrive in its Tether downloads folder, shown in Explorer or Finder.
- **Natural shortcuts.** Ctrl+C on a PC keyboard becomes ⌘C on the Mac (and back), along with word jumps, Home/End, Alt+Tab and Alt+F4. Scroll direction and pointer speed can be set per device.
- **Wake-on-LAN and power actions.** Wake, lock, sleep, restart or shut down the other computer.
- **Sound.** While you view the other computer, you hear what it plays (Windows, and macOS 14.6 or later, which asks for System Audio Recording the first time). Either end can turn it off in Settings.
- **Media and links.** A device card has play/pause, skip and volume buttons for the other computer, and a box that opens a link in its browser or puts text on its clipboard.
- **Privacy mode.** **Cover its screen while I view it** on a Windows PC's card blacks out that PC's own monitors while you view it; you still see and control its desktop (Windows 10 2004 or later).
- **Recording.** **Record what I view** on a device card saves each viewing session as an MP4 in `Recordings` in the downloads folder.

Each feature can be turned on or off separately for each paired device. Remote control asks first by default. To skip the question for a device you trust, tick **Always allow … without asking** in the request, or set **May view & control this computer** to **Always allow** on its card.

**Screen quality.** Each device card has a **Screen quality** choice (Auto, or a fixed 4/10/25/50/100 Mbit/s) and a **Test speed** button that measures the connection both ways. In Auto, Tether uses 60% of the measured speed (up to 100 Mbit/s) as the ceiling and runs a quick test the first time you view a device; it starts at half and adapts to lost frames. A fixed quality starts at full rate. When the screen stops changing, the host keeps re-encoding it for up to 2 seconds so a still screen sharpens fully.

**Screen size.** **Fit to window** streams at exactly the size of the viewer window (it adjusts a moment after you resize it), so the picture is scaled once, on the other computer, and never again. **Actual size** shows every pixel of the other screen as one pixel here; push the pointer against the window's edge to scroll. H.264 stores colour at half resolution, so thin coloured text can look a little soft even at full quality. Screens wider than 3840 pixels (5K and up) are streamed at 3840 wide.

**Shared keyboard and mouse hotkeys.** Ctrl+Alt+L locks the pointer to this computer (again to unlock). Ctrl+Alt+F2 jumps to the other computer; Ctrl+Alt+F1 or Ctrl+Alt+Esc comes back. Settings can require Shift or Ctrl to cross, keep the corners from crossing, and stop crossing while a full-screen app is in front (on by default). Settings can also run a command when the other computer takes over this one and when it hands back, and keep this screen on while it is viewed or controlled (on by default).

**Several screens.** When the other computer has more than one screen, the viewer window shows a bar under the picture with a button for each; click one to switch. The window title names the screen being shown.

**Pointer.** The other computer's pointer isn't drawn into the picture: you see your own, which moves without waiting for the network.

**Speed.** Each frame is cut into horizontal stripes, encoded side by side and decoded the same way at the other end; stripes that didn't change aren't encoded or sent. Each stripe uses the hardware encoder when there is one (VideoToolbox on a Mac, in low-latency mode; Media Foundation on Windows: NVENC, Quick Sync or AMF), and OpenH264 otherwise. A Mac viewer also decodes on VideoToolbox. Set `TETHER_SOFTWARE_VIDEO=1` to force OpenH264. Every 8 video datagrams carry one parity datagram, so one lost datagram in 8 is rebuilt instead of costing a keyframe. `cargo run --release -p tether-codec --example pipeline -- 2940 1912` times the encoder and decoder at a given size.

## How it works

Every install runs the same agent. It serves this computer to its paired devices and connects to theirs, so every feature works in both directions.

```
crates/
  proto      wire messages and framing (postcard), video chunking
  net        device identity, pinned-certificate QUIC (quinn), SPAKE2 pairing, mDNS discovery
  files      resumable, verified file transfer
  clipboard  clipboard sync with loop prevention (arboard)
  system     Wake-on-LAN, lock/sleep/restart/shutdown
  notify     notification listener (Windows) / Notification Center reader (macOS), toasts
  capture    screen capture: xcap (ScreenCaptureKit on macOS, DXGI/WGC on Windows)
  codec      H.264 encode/decode in parallel stripes, MP4 recording
  hwcodec    hardware H.264 (VideoToolbox, Media Foundation); no C build step
  audio      system sound capture (loopback) and playback (cpal)
  input      input injection (SendInput / CGEvent) and physical key maps
  viewer     the remote-desktop window (winit + softbuffer), run as a child process
  kvm        global input hooks and edge-crossing logic
  agent      the service tying it together, plus `tetherd` (headless agent)
app/         Tauri v2 desktop app: tray icon, settings window (plain HTML/JS in app/ui)
```

- **Security.** Each device has its own self-signed certificate. Pairing uses a 6-digit code with SPAKE2: both certificate fingerprints are bound into the exchange, so a man-in-the-middle can't pair. After pairing, each device pins the other's fingerprint and refuses connections from any other certificate. All traffic is TLS 1.3 over QUIC.
- **Transport.** There is one QUIC connection per device pair. Control messages, input, clipboard and each file use separate streams, so a large file never delays the mouse. Video goes in unreliable datagrams. When a frame is lost, the viewer asks for a keyframe. The host lowers the bitrate when more than a few frames are lost and raises it again while delivery is clean, within the limit the viewer asked for.
- **Discovery.** Devices find each other with mDNS (`_tether._udp`), on UDP port 47800 when it's free. If discovery is blocked on the network, use **Connect by address** instead.
- **Internet access later.** Connection setup sits behind a `Connector` trait (`crates/net/src/transport.rs`). A relay or hole-punching connector can be added without changing any feature code.

## Building

You need Rust (stable) and Node.js 18+.

```bash
cd app && npm install
```

```bash
npx tauri build
```

This produces an `.msi` and a setup `.exe` on Windows, and a `.app` and `.dmg` on macOS, under `target/release/bundle/`. For a development run:

```bash
npx tauri dev
```

To run the tests:

```bash
cargo test
```

The tests cover the protocol, pairing (including wrong codes and mismatched certificates), the QUIC transport, file resume and corruption handling, clipboard loop prevention, the H.264 round trip, key maps, KVM edge logic, and an end-to-end test that runs two agents over loopback and exercises every feature in both directions with fake OS backends.

GitHub Actions (`.github/workflows/ci.yml`) runs the tests on Linux, Windows and macOS, then builds the Windows installers and a universal macOS `.dmg`.

### Releasing

The app checks `https://api.github.com/repos/ham-sandwitch/Tether/releases/latest` once a day (and from **Settings → Check for updates**). When the latest release is newer than the running version, it shows a banner with **Install and restart**: the app downloads the installer for its platform, checks it against the signing key built into the app (Tauri's updater), installs it and restarts. The update files and their signatures are listed in `latest.json` on each release.

CI signs the update files with the key in the repository secrets `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`; the matching public key is `plugins.updater.pubkey` in `tauri.conf.json`. Without the secrets the installers are still built, but the release can't be installed from inside the app. Keep a copy of the private key somewhere safe: installed copies only accept updates signed with it. To publish a release, set the same new version in `Cargo.toml` (`workspace.package.version`) and `app/src-tauri/tauri.conf.json`, then push to `main`. When that version has no release yet, CI builds the installers and publishes them as release `v<version>`, creating the tag (it takes 15–30 minutes). Pushing a `v*` tag, or creating a release on github.com, also works; CI refuses if the tag doesn't match the app version.

`tetherd` is a headless agent with a text console, useful for debugging:

```bash
cargo run --bin tetherd -- --config /tmp/tether-a
```

## Permissions each OS asks for

| | macOS | Windows |
|---|---|---|
| Let others view this screen | Screen Recording | nothing extra |
| Let others control this computer, shared keyboard and mouse | Accessibility | nothing extra |
| Sync this computer's notifications | Full Disk Access (see the limitations below) | Settings › Privacy › Notifications, and the MSIX build (see the limitations below) |
| Network | Local Network (prompted on first run) | Windows Firewall: the app offers an **Allow Tether** button, which adds a firewall rule after an administrator prompt |

The Settings tab shows what's missing and opens the right System Settings page.

**macOS: the switch is on but Tether is still refused.** macOS ties Screen Recording and Accessibility to the app's code signature. In Tether's **Settings**, click **Fix** next to the permission: Tether clears the old entry and asks again. Switch Tether on in the list that opens, then click **Restart Tether**.

CI signs the Mac app with a self-signed certificate from the repository secrets `MACOS_CERTIFICATE` (the `.p12`, base64) and `MACOS_CERTIFICATE_PASSWORD`. Because every build carries the same certificate, macOS keeps the permissions across updates (one **Fix** is needed when moving from an earlier build). Without the secrets the app is signed ad hoc, and macOS asks again after every update. The certificate isn't from Apple, so Gatekeeper still needs right-click › Open the first time.

**A device shows Offline.** Tether retries every 10 seconds. The device's card shows why the last attempt failed, with **Reconnect** and **Connect by address…** (prefilled with its last address). **Unpair** (under *What else this device may do*) moves it back to Nearby to pair again. The log (**Settings → Show log file**) is kept across restarts.

Devices find each other with mDNS (`_tether._udp`) and, because routers and OS mDNS services sometimes get in the way, also with a UDP broadcast beacon on port 47801. If neither works, **Connect by address** pairs with a typed IP address. The app writes a log to `tether.log` in its config folder (**Settings → Show log file**).

## Known limitations

- **Notification reading on macOS is best effort.** macOS has no public API for reading other apps' notifications, so Tether reads Notification Center's own database. That needs Full Disk Access, and a macOS update may break it. Showing notifications that come from the other computer works normally.
- **Notification reading on Windows needs package identity.** `UserNotificationListener` only works for packaged apps. The `.msi` and `.exe` installers don't have package identity, so with them the app reports that notification reading is unavailable. Everything else works, including showing notifications from the Mac. Shipping an MSIX, or a sparse package alongside the installer, is the next packaging step.
- **Hardware video needs a hardware encoder.** Windows PCs without NVENC, Quick Sync or AMF, and virtual machines, use OpenH264 in stripes. Windows viewers still decode with OpenH264.
- **H.264 patent licensing.** OpenH264 is compiled from source here, and Cisco's royalty-free H.264 patent coverage only applies to Cisco's own prebuilt binaries. Check this before distributing builds publicly. Alternatives are loading Cisco's binary at runtime (the `openh264` crate's `libloading` feature) or using the OS hardware encoders.
- **Controlling a Mac needs Accessibility.** Without it macOS ignores remote input. Tether now says so in the viewer's title and on the Mac, with a **Fix** button.
- **Reserved shortcuts stay local.** While viewing, shortcuts the local OS reserves (Cmd+Tab, the Windows key, Ctrl+Alt+Del) act on the local computer. On Windows, the UAC secure desktop cannot be controlled remotely.
- **Shared keyboard and mouse.** Only one linked device at a time. The return hotkey is Ctrl+Alt+Esc. The pointer crosses only where the arranged screens touch, as between monitors of one computer. Screen sizes are in each system's own pointer units, so a Mac's screen can look smaller than it is next to a high-resolution PC monitor.
- **Sound from a Mac needs macOS 14.6.** Earlier versions have no way to capture system sound. Sound goes uncompressed (about 1.5 Mbit/s), which is fine on a LAN.
- **Privacy mode is Windows-only.** macOS has no way to hide a window from screen capture that recent versions respect.
- **Dragging across.** While a mouse button is held, the pointer stays on this computer's screens (as when moving a window between monitors); only files dropped on the edge bar go across. They land in the downloads folder rather than in the app under the pointer.
- **Pasting files.** Files copied on the other computer can be pasted once they have arrived; the Transfers tab shows progress. More than 2,000 files in one copy are not offered. Use Send files for very large copies.
- **LAN only.** There is no internet relay yet (see "Internet access later" above).
- **No Apple or Microsoft signature.** The Mac app is signed with Tether's own certificate (see above), not an Apple Developer ID, so Gatekeeper needs right-click › Open the first time. Windows SmartScreen also shows a warning. Removing those warnings needs an Apple Developer ID (and notarization) and a Windows code-signing certificate.
- **Key storage.** The device key is stored in the app's config folder (only your user account can read it), not in the OS keychain.
