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
/// even numbers, 640×480 up to 3840×2400.
pub fn clamp_size(width: u32, height: u32) -> (u32, u32) {
    let w = width.clamp(640, 3840) & !1;
    let h = height.clamp(480, 2400) & !1;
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

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {}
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
