//! A screen that exists only in software, so a Mac with its lid closed has
//! something to show and stream.
//!
//! macOS: `CGVirtualDisplay`, a private CoreGraphics class (the one DeskPad
//! and BetterDisplay use). It needs no driver or admin rights, but Apple
//! could change it in any update, so every call here fails softly.

use anyhow::Result;

/// A virtual screen, removed when dropped.
pub struct VirtualDisplay {
    #[cfg(target_os = "macos")]
    inner: imp::Display,
}

impl VirtualDisplay {
    /// Make a `width`×`height` screen (real pixels, 60 Hz).
    pub fn create(width: u32, height: u32) -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self { inner: imp::Display::create(width, height)? })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height);
            anyhow::bail!("virtual screens are only available on a Mac")
        }
    }

    /// Its display id (`CGDirectDisplayID`), as screen capture lists it.
    pub fn id(&self) -> u32 {
        #[cfg(target_os = "macos")]
        {
            self.inner.id
        }
        #[cfg(not(target_os = "macos"))]
        {
            0
        }
    }

    /// Change its resolution.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            self.inner.resize(width, height)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height);
            Ok(())
        }
    }

    pub fn size(&self) -> (u32, u32) {
        #[cfg(target_os = "macos")]
        {
            self.inner.size
        }
        #[cfg(not(target_os = "macos"))]
        {
            (0, 0)
        }
    }
}

/// Keep a requested size within what a virtual screen and the encoder take:
/// even numbers, 800×600 up to 3840×2400. (macOS shows screens much smaller
/// than that at half size.)
pub fn clamp_size(width: u32, height: u32) -> (u32, u32) {
    let w = width.clamp(800, 3840) & !1;
    let h = height.clamp(600, 2400) & !1;
    (w, h)
}

#[cfg(target_os = "macos")]
mod imp {
    use anyhow::{bail, Context, Result};
    use objc2::encode::{Encode, Encoding};
    use objc2::msg_send;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::{NSArray, NSString};
    use std::ffi::{c_char, c_void};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDisplayBounds(display: u32) -> CGRect;
        fn CGDisplayCopyAllDisplayModes(display: u32, options: *const c_void) -> *const c_void;
        fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
        fn CGBeginDisplayConfiguration(config: *mut *mut c_void) -> i32;
        fn CGConfigureDisplayWithDisplayMode(config: *mut c_void, display: u32, mode: *const c_void, options: *const c_void) -> i32;
        fn CGCompleteDisplayConfiguration(config: *mut c_void, option: u32) -> i32;
        fn CGCancelDisplayConfiguration(config: *mut c_void) -> i32;
        fn CGGetOnlineDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
        fn CGDisplayIsBuiltin(display: u32) -> u32;
        fn CGDisplayMirrorsDisplay(display: u32) -> u32;
        fn CGConfigureDisplayMirrorOfDisplay(config: *mut c_void, display: u32, master: u32) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFRelease(object: *const c_void);
    }
    extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut AnyObject;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    unsafe impl Encode for CGSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    /// The largest size a display made here can be switched to later.
    const MAX: (u32, u32) = (3840, 2400);

    pub struct Display {
        obj: Retained<AnyObject>,
        pub id: u32,
        pub size: (u32, u32),
    }

    fn class(name: &str) -> Result<&'static AnyClass> {
        AnyClass::get(&std::ffi::CString::new(name)?).with_context(|| format!("{name} is missing (macOS too old or changed)"))
    }

    fn queue() -> *mut AnyObject {
        // One serial queue for every display's callbacks, kept for good.
        static Q: OnceLock<usize> = OnceLock::new();
        *Q.get_or_init(|| unsafe { dispatch_queue_create(c"app.tether.vdisplay".as_ptr(), std::ptr::null()) as usize }) as *mut AnyObject
    }

    /// Whether the desktop on `id` is this size now.
    fn is_size(id: u32, width: u32, height: u32) -> bool {
        let b = unsafe { CGDisplayBounds(id) };
        b.width as u32 == width && b.height as u32 == height
    }

    /// Switch to the `width`×`height` mode if macOS lists it yet. Lasts as
    /// long as this process, like the screen itself.
    fn pick_mode(id: u32, width: u32, height: u32) {
        unsafe {
            let modes = CGDisplayCopyAllDisplayModes(id, std::ptr::null());
            if modes.is_null() {
                return;
            }
            let mode = (0..CFArrayGetCount(modes))
                .map(|i| CFArrayGetValueAtIndex(modes, i))
                .find(|m| CGDisplayModeGetPixelWidth(*m) == width as usize && CGDisplayModeGetPixelHeight(*m) == height as usize);
            let mut config = std::ptr::null_mut();
            if let Some(mode) = mode {
                if CGBeginDisplayConfiguration(&mut config) == 0 {
                    if CGConfigureDisplayWithDisplayMode(config, id, mode, std::ptr::null()) == 0 {
                        const FOR_APP_ONLY: u32 = 0;
                        CGCompleteDisplayConfiguration(config, FOR_APP_ONLY);
                    } else {
                        CGCancelDisplayConfiguration(config);
                    }
                }
            }
            CFRelease(modes);
        }
    }

    /// macOS offers a new mode but doesn't always use it: 2560×1440 and
    /// 3840×2160 stay at 1920×1080 until asked. Wait for the mode to be
    /// listed, switch to it, and check that it held. Needs the app's main
    /// event loop to be running, or this process never sees the new modes.
    fn switch_mode(id: u32, width: u32, height: u32) -> bool {
        let start = Instant::now();
        let mut since: Option<Instant> = None;
        while start.elapsed() < Duration::from_secs(3) {
            if is_size(id, width, height) {
                // The size can be the old one for a moment after a change.
                if since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(300) {
                    return true;
                }
            } else {
                since = None;
                pick_mode(id, width, height);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Make the built-in screen mirror `master`, so the whole desktop is on
    /// the virtual screen at its size instead of beside it as an extended
    /// one. For this app only: macOS undoes it when Tether quits, and it
    /// ends when the virtual screen is removed.
    fn mirror_builtin_onto(master: u32) {
        unsafe {
            let mut ids = [0u32; 16];
            let mut n = 0u32;
            if CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) != 0 {
                return;
            }
            for &id in &ids[..n as usize] {
                if id == master || CGDisplayIsBuiltin(id) == 0 || CGDisplayMirrorsDisplay(id) == master {
                    continue;
                }
                let mut config = std::ptr::null_mut();
                if CGBeginDisplayConfiguration(&mut config) != 0 {
                    continue;
                }
                if CGConfigureDisplayMirrorOfDisplay(config, id, master) == 0 {
                    const FOR_APP_ONLY: u32 = 0;
                    let rc = CGCompleteDisplayConfiguration(config, FOR_APP_ONLY);
                    tracing::info!(builtin = id, master, rc, "built-in screen now mirrors the virtual one");
                } else {
                    CGCancelDisplayConfiguration(config);
                    tracing::warn!(builtin = id, "could not mirror the built-in screen");
                }
            }
        }
    }

    impl Display {
        pub fn create(width: u32, height: u32) -> Result<Self> {
            autoreleasepool(|_| unsafe {
                let desc_cls = class("CGVirtualDisplayDescriptor")?;
                let disp_cls = class("CGVirtualDisplay")?;
                let desc: Retained<AnyObject> = msg_send![desc_cls, new];
                let name = NSString::from_str("Tether");
                let _: () = msg_send![&*desc, setQueue: queue()];
                let _: () = msg_send![&*desc, setName: &*name];
                let _: () = msg_send![&*desc, setMaxPixelsWide: MAX.0.max(width)];
                let _: () = msg_send![&*desc, setMaxPixelsHigh: MAX.1.max(height)];
                // About 110 pixels per inch, like a typical monitor.
                let mm = CGSize { width: MAX.0 as f64 * 25.4 / 110.0, height: MAX.1 as f64 * 25.4 / 110.0 };
                let _: () = msg_send![&*desc, setSizeInMillimeters: mm];
                let _: () = msg_send![&*desc, setVendorID: 0x7465u32];
                let _: () = msg_send![&*desc, setProductID: 0x7468u32];
                let _: () = msg_send![&*desc, setSerialNum: 0x0001u32];
                let alloc: *mut AnyObject = msg_send![disp_cls, alloc];
                let obj: *mut AnyObject = msg_send![alloc, initWithDescriptor: &*desc];
                let obj = Retained::from_raw(obj).context("macOS refused to create a virtual screen")?;
                let id: u32 = msg_send![&*obj, displayID];
                if id == 0 {
                    bail!("macOS made a virtual screen without an id");
                }
                let mut d = Display { obj, id, size: (0, 0) };
                d.resize(width, height)?;
                mirror_builtin_onto(id);
                // Mirroring can bring the built-in screen's size along.
                if !switch_mode(id, width, height) {
                    tracing::warn!("virtual screen lost its {width}x{height} size when mirrored");
                }
                tracing::info!(id, width, height, "virtual screen created");
                Ok(d)
            })
        }

        pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
            autoreleasepool(|_| unsafe {
                let settings_cls = class("CGVirtualDisplaySettings")?;
                let mode_cls = class("CGVirtualDisplayMode")?;
                let settings: Retained<AnyObject> = msg_send![settings_cls, new];
                let _: () = msg_send![&*settings, setHiDPI: 0u32];
                let alloc: *mut AnyObject = msg_send![mode_cls, alloc];
                let mode: *mut AnyObject = msg_send![alloc, initWithWidth: width, height: height, refreshRate: 60.0f64];
                let mode = Retained::from_raw(mode).context("macOS refused the screen mode")?;
                let modes = NSArray::from_retained_slice(&[mode]);
                let _: () = msg_send![&*settings, setModes: &*modes];
                let ok: Bool = msg_send![&*self.obj, applySettings: &*settings];
                if !ok.as_bool() {
                    bail!("macOS refused {width}x{height} for the virtual screen");
                }
                if !switch_mode(self.id, width, height) {
                    let b = CGDisplayBounds(self.id);
                    tracing::warn!("asked for a {width}x{height} virtual screen, macOS is using {}x{}", b.width, b.height);
                }
                self.size = (width, height);
                Ok(())
            })
        }
    }

    impl Drop for Display {
        fn drop(&mut self) {
            tracing::info!(id = self.id, "virtual screen removed");
        }
    }
}
