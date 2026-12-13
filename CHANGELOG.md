# Changelog

Each release's notes are taken from its section here and shown on the
release page and in Tether's update banner. Write them for the person using
Tether: what they'll notice, and anything they need to do.

## 0.1.11

0.1.11 connects to 0.1.10, so you can update one computer at a time. Only the Mac needs 0.1.11 for lid-closed use.

- **Use a MacBook with its lid closed.** Turn on "Keep running with the lid closed" in Settings on the Mac (it asks for your password once). While the other computer is connected, closing the lid no longer puts the Mac to sleep, and the screen you view becomes one the size of your viewer window, so going full screen matches your PC's resolution. Opening the lid switches back to the built-in screen. Keep the Mac on its charger.

## 0.1.10

0.1.10 connects to 0.1.8 and 0.1.9, so you can update one computer at a time. Sound, media buttons and link sharing need both on 0.1.10.

- Faster screen sharing: Tether now encodes on the computer's hardware video encoder (on a Mac, and on Windows PCs with NVIDIA, Intel or AMD graphics), and a Mac viewer decodes on it too. Computers without one keep using the previous encoder.
- Smoother viewing on Wi-Fi: a lost network packet is now usually rebuilt instead of costing a full refresh of the picture.
- Sound: while you view the other computer, you hear what it plays (on a Mac, macOS 14.6 or later; it asks for System Audio Recording the first time). If a Mac sends only silence (usually because that permission is off), Tether shows a banner with a button to the right settings. Turn sound sharing off in Settings.
- Shared keyboard and mouse: Ctrl+Alt+L locks the pointer to this computer, Ctrl+Alt+F2 jumps across and Ctrl+Alt+F1 comes back. Settings can require Shift or Ctrl to cross, keep the corners from crossing, and stop crossing while a full-screen app is in front. You can also run a command when the other computer takes over and when it hands back.
- The screen stays on while it is being viewed or controlled from the other computer.
- Device cards have play/pause, skip and volume buttons for the other computer, and a box to open a link in its browser or put text on its clipboard.
- Privacy mode: "Cover its screen while I view it" blacks out a Windows PC's own monitors while you view it.
- "Record what I view" saves each viewing session as an MP4 in Recordings in the downloads folder.

## 0.1.9

Update both computers to get every fix. 0.1.9 still connects to 0.1.8, so you can update one at a time.

- **Windows notifications sync again.** Tether couldn't read notifications on Windows, so none were sent to the other computer. If Windows doesn't allow it, Settings now says so. Notifications that came from the other computer are no longer sent back to it.
- **Faster reconnect after Tether restarts or crashes.** The other computer could refuse the restarted one for up to 15 seconds because it was still holding the old connection. It now notices and switches within about a second. A speed test interrupted this way finishes on the new connection.
- **Opening Tether on a Mac shows its window again.** After closing the window, clicking Tether in the Dock brought it forward with no window.
- **Tether's own window is visible when you view a Mac.** It was left out of the picture, although clicks there still reached it.

## 0.1.8

Update both computers: 0.1.8 can't connect to 0.1.7 or older.

- Less delay when viewing a screen. Each frame is now split into stripes that are encoded and decoded on several processor cores at once, and parts of the screen that didn't change aren't re-sent. On a Retina Mac screen this makes each frame about two to three times quicker to encode and about twice as quick to decode, with the same sharpness at the higher quality settings.
- Colour conversion, which took almost as long as the video encoding itself, is now three to six times faster on both ends.
- The Mac's pointer is no longer drawn into the picture when you view a Mac. You see only your own pointer, which moves instantly instead of trailing behind.
- When the other computer has two or more screens, a bar under the picture has a button for each. Click one to switch, and the window title shows which screen you're on. Clicks then go to that screen.
- Viewing a 5K or larger screen now works; it streams at 3840 pixels wide.
- Tip: with the faster encoding, Settings › Remote desktop frame rate › 60 fps is worth trying for smoother movement, especially when a Mac is sharing its screen.

## 0.1.7

- Device cards now use the window's full width. With two or more devices they sit side by side when there's room.
- Each device's settings are grouped under short headings (When I view it, Sharing, When it uses this computer, Power), and every label fits on one line.
- Running Test speed again right after it finishes no longer fails with "sending stopped by peer".
- View screen no longer gives up with "connection lost" when the connection is re-established while it's starting; it carries on over the new connection.
- Your settings carry over, and 0.1.7 works with 0.1.6 on the other computer.

## 0.1.6

**Update both computers to 0.1.6:** they won't connect to 0.1.5.

- **Control the Mac again, and know when you can't.** macOS ignores remote mouse and keyboard until Tether is allowed under Accessibility, which is why clicks did nothing on the Mac. The viewer window's title now says when that's the problem, the Mac shows a banner with a **Fix** button, and shared keyboard & mouse explains instead of doing nothing. On the Mac, click **Fix** and switch Tether on in the list that opens (if it's already on, remove it with **−** and add it again).
- **Actual size view.** Set **Screen size when I view it** to **Actual size (pixel for pixel)** on a device card. The other screen is shown at its full resolution, one pixel per pixel. Push the pointer against the window's edge to scroll around it.
- **Sharper Fit to window.** The other computer now streams at exactly the size of your viewer window and adjusts a moment after you resize it, so the picture is no longer scaled twice.
- **Up to 100 Mbit/s.** A new **Maximum · 100 Mbit/s** quality for fast home networks, and Auto now goes up to 100 Mbit/s too. A fixed quality starts at full rate instead of building up to it.

## 0.1.5

**Update both computers to 0.1.5:** they won't connect to older versions. Installing the update on one and then the other through the banner is enough.

- **Arrange screens.** Under **What else this device may do**, **Arrange screens…** shows both computers' monitors. Drag the other computer's screens to where they sit on your desk. The pointer then moves across wherever the screens touch, with any number of monitors of any size, and the other computer gets the same arrangement. Older left/right settings carry over.
- **Natural shortcuts between Windows and Mac.** When a PC keyboard controls a Mac (or the other way round), Ctrl+C becomes ⌘C, Home/End jump to line ends, Ctrl+←/→ jumps words, Alt+Tab switches apps and Alt+F4 quits. This works both in the remote screen window and with shared keyboard & mouse. Choose **Exactly as typed** per device to turn it off.
- **Scroll direction and pointer speed** can be set for each device that controls this computer.
- **Copy and paste files.** Copy files or folders in Explorer or Finder, then paste them on the other computer. They are fetched in the background (progress is in Transfers) and Tether tells you when they're ready to paste. The size limit (500 MB by default) is in Settings.
- **Drag files across (experimental).** With shared keyboard & mouse, drag files to the edge that leads to the other computer and drop them on the blue bar. The pointer moves across, and the files arrive in that computer's Tether downloads folder, shown in Explorer or Finder. Can be turned off in Settings.
- **The pointer stays put while you drag.** Holding a mouse button no longer sends the pointer to the other computer, so moving windows and selecting text near the edge behave normally.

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
