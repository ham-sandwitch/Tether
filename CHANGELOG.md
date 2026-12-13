# Changelog

Each release's notes are taken from its section here and shown on the
release page and in Tether's update banner. Write them for the person using
Tether: what they'll notice, and anything they need to do.

## 0.1.4

- **Sharper picture when viewing a screen.** When the screen stops changing, Tether keeps refining it for a couple of seconds until it's sharp. Higher quality settings now sharpen faster and stay sharper while things move.
- **Full detail on Retina Macs.** A Mac viewing another computer now asks for video at its screen's real resolution instead of half.
- **Mac screen recording stays allowed.** The Mac app is now signed with Tether's own certificate, so macOS keeps the Screen Recording and Accessibility permissions across updates. After installing 0.1.4, click **Fix** next to Screen Recording in Settings once, then **Restart Tether**.
- **Fewer dropped connections on the Mac.** Tether no longer gets slowed down by macOS App Nap when its window is hidden, which could leave both computers showing each other as offline.
- **Help when a device is offline.** Its card shows why the last connection attempt failed, with **Reconnect** and **Connect by address…** buttons. Tether also starts reconnecting a second after it opens.
- **Log file kept across restarts** (Settings → Show log file), so problems can be diagnosed after the fact.

## 0.1.3

- **Updates install from inside Tether.** When a new version is out, the banner offers **Install and restart**: Tether downloads it, checks its signature and restarts. This version itself has to be installed by hand once.
- **Update check fixed.** It no longer says you have the latest version when it couldn't see the releases.

## 0.1.2

Both computers need 0.1.2 or later to view each other's screens.

- **Much sharper screen sharing.** Fixed washed-out colours and smeared text, scaling is smoother, and the picture no longer drops to the lowest quality after a few lost frames.
- **Connection speed test and quality setting.** Each device card has **Screen quality** (Auto, or a fixed 4–50 Mbit/s) and a **Test speed** button. Auto uses the measured speed.
- **Fix for Mac permissions.** Settings shows **Fix** next to Screen Recording and Accessibility when macOS refuses Tether, then **Restart Tether**.
- **Always allow trusted devices.** The screen-sharing request has **Always allow … without asking**, and each card has **May view & control this computer**.

## 0.1.1

- **Pairing no longer crashes.**
- **Devices find each other more reliably**, with a second discovery method alongside mDNS, and **Connect by address** when discovery is blocked.
- **Windows Firewall helper:** an **Allow Tether** button when the firewall could block other devices.
- **Viewing a screen works:** fixed requests that the other computer could never answer.
- **Update check** against GitHub releases (Settings → Check for updates).
- **Log file** for diagnosing problems (Settings → Show log file).

## 0.1.0

First release: remote desktop both ways, notification sync, clipboard sync, file transfer, shared keyboard and mouse, and Wake-on-LAN and power actions between Windows and Mac computers on the same network.
