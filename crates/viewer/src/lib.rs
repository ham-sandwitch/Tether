//! The remote-desktop viewer window.
//!
//! It runs in its own process (the app re-launches itself with `--viewer`),
//! because a window's event loop must own the main thread and the Tauri app
//! already has one. The agent and the viewer talk over a loopback TCP socket
//! using [`ToViewer`] / [`FromViewer`] frames; the first thing the viewer
//! sends is the one-time token it was given on the command line.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tether_codec::{H264Decoder, RgbaImage, VideoDecoder};
use tether_proto::{InputEvent, Key, MouseButton, ShortcutMap, ShortcutMapper};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ToViewer {
    /// `shortcuts` translates keys typed in the window for the other system.
    Start { title: String, width: u32, height: u32, shortcuts: ShortcutMap },
    Frame { data: Vec<u8>, keyframe: bool },
    End { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FromViewer {
    Hello { token: String },
    Input(InputEvent),
    RequestKeyframe,
    Closed,
}

pub fn write_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let b = postcard::to_stdvec(msg)?;
    w.write_all(&(b.len() as u32).to_be_bytes())?;
    w.write_all(&b)?;
    w.flush()?;
    Ok(())
}

pub fn read_msg<R: Read, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > tether_proto::MAX_FRAME {
        bail!("viewer frame too large");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(postcard::from_bytes(&buf)?))
}

/// Map a winit physical key to our key enum. winit's `KeyCode` names follow
/// the same W3C `code` names, except Meta is called Super.
pub fn map_key(code: winit::keyboard::KeyCode) -> Option<Key> {
    let name = format!("{code:?}");
    let name = match name.as_str() {
        "SuperLeft" => "MetaLeft",
        "SuperRight" => "MetaRight",
        n => n,
    };
    Key::from_code(name)
}

/// Where the remote image is drawn inside the window (letterboxed).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub fn place(img_w: u32, img_h: u32, win_w: u32, win_h: u32) -> Placement {
    if img_w == 0 || img_h == 0 || win_w == 0 || win_h == 0 {
        return Placement { x: 0, y: 0, w: win_w, h: win_h };
    }
    let scale = (win_w as f64 / img_w as f64).min(win_h as f64 / img_h as f64);
    let w = ((img_w as f64 * scale).round() as u32).clamp(1, win_w);
    let h = ((img_h as f64 * scale).round() as u32).clamp(1, win_h);
    Placement { x: (win_w - w) / 2, y: (win_h - h) / 2, w, h }
}

impl Placement {
    /// Window pixel → normalized remote position, if inside the image.
    pub fn normalize(&self, px: f64, py: f64) -> Option<(f32, f32)> {
        let nx = (px - self.x as f64) / self.w as f64;
        let ny = (py - self.y as f64) / self.h as f64;
        if (0.0..=1.0).contains(&nx) && (0.0..=1.0).contains(&ny) {
            Some((nx as f32, ny as f32))
        } else {
            None
        }
    }
}

/// Scales frames to the window with a proper filter, reusing its buffers.
#[derive(Default)]
pub struct Blitter {
    scaler: tether_codec::Scaler,
    scaled: Vec<u8>,
}

impl Blitter {
    /// Draw `img` letterboxed into a softbuffer (0RGB u32 pixels).
    pub fn blit(&mut self, img: &RgbaImage, buf: &mut [u32], win_w: u32, win_h: u32) -> Placement {
        let p = place(img.width, img.height, win_w, win_h);
        buf.fill(0x0010_1014);
        if p.w == 0 || p.h == 0 {
            return p;
        }
        let src: &[u8] = if (p.w, p.h) == (img.width, img.height) {
            &img.data
        } else {
            self.scaled.resize((p.w * p.h * 4) as usize, 0);
            if self.scaler.resize_into(img, &mut self.scaled, p.w, p.h).is_err() {
                return p;
            }
            &self.scaled
        };
        for y in 0..p.h as usize {
            let srow = &src[y * p.w as usize * 4..][..p.w as usize * 4];
            let row = &mut buf[(p.y as usize + y) * win_w as usize + p.x as usize..][..p.w as usize];
            for (d, s) in row.iter_mut().zip(srow.chunks_exact(4)) {
                *d = (s[0] as u32) << 16 | (s[1] as u32) << 8 | s[2] as u32;
            }
        }
        p
    }
}

enum UserEvent {
    Start { title: String, width: u32, height: u32, shortcuts: ShortcutMap },
    Frame(RgbaImage),
    End(String),
}

struct App {
    out: Arc<Mutex<TcpStream>>,
    window: Option<Rc<winit::window::Window>>,
    surface: Option<softbuffer::Surface<Rc<winit::window::Window>, Rc<winit::window::Window>>>,
    frame: Option<RgbaImage>,
    placement: Placement,
    blitter: Blitter,
    title: String,
    size: (u32, u32),
    shortcuts: ShortcutMapper,
    scroll_px: (f64, f64),
}

impl App {
    /// Let go of every key and button, and forget held shortcuts.
    fn release_all(&mut self) {
        for ev in self.shortcuts.map(InputEvent::ReleaseAll) {
            self.send(FromViewer::Input(ev));
        }
    }

    fn send(&self, m: FromViewer) {
        if let Ok(mut s) = self.out.lock() {
            let _ = write_msg(&mut *s, &m);
        }
    }

    fn redraw(&mut self) {
        let (Some(win), Some(surface)) = (&self.window, &mut self.surface) else { return };
        let sz = win.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(sz.width), NonZeroU32::new(sz.height)) else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else { return };
        match &self.frame {
            Some(img) => self.placement = self.blitter.blit(img, &mut buf, sz.width, sz.height),
            None => buf.fill(0x0010_1014),
        }
        let _ = buf.present();
    }
}

impl winit::application::ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &winit::event_loop::ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (w, h) = self.size;
        // Open at up to 80% of the screen, keeping the remote aspect ratio.
        let mut attrs = winit::window::Window::default_attributes().with_title(&self.title);
        if let Some(m) = el.primary_monitor() {
            let ms = m.size();
            let p = place(w.max(1), h.max(1), ms.width * 4 / 5, ms.height * 4 / 5);
            attrs = attrs.with_inner_size(winit::dpi::PhysicalSize::new(p.w, p.h));
        }
        let win = Rc::new(el.create_window(attrs).expect("create window"));
        let ctx = softbuffer::Context::new(win.clone()).expect("softbuffer context");
        self.surface = Some(softbuffer::Surface::new(&ctx, win.clone()).expect("softbuffer surface"));
        self.window = Some(win);
    }

    fn user_event(&mut self, el: &winit::event_loop::ActiveEventLoop, ev: UserEvent) {
        match ev {
            UserEvent::Start { title, width, height, shortcuts } => {
                self.title = title;
                self.size = (width, height);
                if self.shortcuts.map_kind() != shortcuts {
                    self.release_all();
                    self.shortcuts = ShortcutMapper::new(shortcuts);
                }
                if let Some(w) = &self.window {
                    w.set_title(&self.title);
                }
            }
            UserEvent::Frame(img) => {
                self.frame = Some(img);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            UserEvent::End(reason) => {
                tracing::info!("session ended: {reason}");
                el.exit();
            }
        }
    }

    fn window_event(&mut self, el: &winit::event_loop::ActiveEventLoop, _id: winit::window::WindowId, event: winit::event::WindowEvent) {
        use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
        match event {
            WindowEvent::CloseRequested => {
                self.release_all();
                self.send(FromViewer::Closed);
                el.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(_) => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::CursorMoved { position, .. } => {
                if let Some((x, y)) = self.placement.normalize(position.x, position.y) {
                    self.send(FromViewer::Input(InputEvent::MouseMove { x, y }));
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                use winit::event::MouseButton as B;
                let button = match button {
                    B::Left => MouseButton::Left,
                    B::Right => MouseButton::Right,
                    B::Middle => MouseButton::Middle,
                    B::Back => MouseButton::Back,
                    B::Forward => MouseButton::Forward,
                    B::Other(_) => return,
                };
                self.send(FromViewer::Input(InputEvent::Button { button, down: state == ElementState::Pressed }));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => {
                        // Trackpads: accumulate pixels into fractions of a line.
                        self.scroll_px.0 += p.x;
                        self.scroll_px.1 += p.y;
                        let (lx, ly) = (self.scroll_px.0 / 16.0, self.scroll_px.1 / 16.0);
                        if lx.abs() < 0.25 && ly.abs() < 0.25 {
                            return;
                        }
                        self.scroll_px = (0.0, 0.0);
                        (lx as f32, ly as f32)
                    }
                };
                self.send(FromViewer::Input(InputEvent::Scroll { dx, dy }));
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.repeat && event.state == ElementState::Pressed {
                    // The remote OS generates its own key repeat.
                    return;
                }
                if let winit::keyboard::PhysicalKey::Code(code) = event.physical_key {
                    if let Some(key) = map_key(code) {
                        let down = event.state == ElementState::Pressed;
                        for ev in self.shortcuts.map(InputEvent::Key { key, down }) {
                            self.send(FromViewer::Input(ev));
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Run the viewer: connect to the agent at `addr`, authenticate with
/// `token`, and show frames until the session ends or the window closes.
/// Must be called on the main thread.
pub fn run(addr: &str, token: &str) -> Result<()> {
    let stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    let mut reader = stream.try_clone()?;
    let out = Arc::new(Mutex::new(stream));
    write_msg(&mut *out.lock().unwrap(), &FromViewer::Hello { token: token.to_string() })?;

    // Wait for Start so the window opens at the right size and title.
    let Some(ToViewer::Start { title, width, height, shortcuts }) = read_msg(&mut reader)? else {
        bail!("agent did not start the session");
    };

    let el = winit::event_loop::EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = el.create_proxy();
    let out2 = out.clone();
    std::thread::spawn(move || {
        let mut dec = match H264Decoder::new() {
            Ok(d) => d,
            Err(e) => {
                let _ = proxy.send_event(UserEvent::End(format!("decoder: {e}")));
                return;
            }
        };
        loop {
            match read_msg::<_, ToViewer>(&mut reader) {
                Ok(Some(ToViewer::Frame { data, .. })) => match dec.decode(&data) {
                    Ok(Some(img)) => {
                        if proxy.send_event(UserEvent::Frame(img)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::debug!("decode error: {e}; asking for a keyframe");
                        let _ = write_msg(&mut *out2.lock().unwrap(), &FromViewer::RequestKeyframe);
                    }
                },
                Ok(Some(ToViewer::Start { title, width, height, shortcuts })) => {
                    let _ = proxy.send_event(UserEvent::Start { title, width, height, shortcuts });
                }
                Ok(Some(ToViewer::End { reason })) => {
                    let _ = proxy.send_event(UserEvent::End(reason));
                    return;
                }
                Ok(None) | Err(_) => {
                    let _ = proxy.send_event(UserEvent::End("connection to agent closed".into()));
                    return;
                }
            }
        }
    });

    let mut app = App {
        out,
        window: None,
        surface: None,
        frame: None,
        placement: Placement { x: 0, y: 0, w: 1, h: 1 },
        blitter: Blitter::default(),
        title,
        size: (width, height),
        shortcuts: ShortcutMapper::new(shortcuts),
        scroll_px: (0.0, 0.0),
    };
    el.run_app(&mut app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::KeyCode;

    #[test]
    fn maps_winit_keys() {
        assert_eq!(map_key(KeyCode::KeyA), Some(Key::KeyA));
        assert_eq!(map_key(KeyCode::SuperLeft), Some(Key::MetaLeft));
        assert_eq!(map_key(KeyCode::ArrowUp), Some(Key::ArrowUp));
        assert_eq!(map_key(KeyCode::NumpadEnter), Some(Key::NumpadEnter));
        assert_eq!(map_key(KeyCode::Backquote), Some(Key::Backquote));
        assert_eq!(map_key(KeyCode::F12), Some(Key::F12));
    }

    #[test]
    fn letterbox_and_normalize() {
        let p = place(1920, 1080, 1000, 1000);
        assert_eq!(p.w, 1000);
        assert_eq!(p.h, 563);
        assert_eq!(p.x, 0);
        assert_eq!(p.y, 218);
        assert_eq!(p.normalize(0.0, 0.0), None);
        let (x, y) = p.normalize(500.0, 218.0 + 281.5).unwrap();
        assert!((x - 0.5).abs() < 0.01 && (y - 0.5).abs() < 0.01);
    }

    #[test]
    fn blit_converts_pixels() {
        let mut img = RgbaImage::new(2, 2);
        img.data[..4].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);
        let mut buf = vec![0u32; 4];
        Blitter::default().blit(&img, &mut buf, 2, 2);
        assert_eq!(buf[0], 0x112233);
        // Scaled down into a bigger window region still works.
        let big = RgbaImage::new(64, 32);
        let mut buf = vec![0u32; 40 * 40];
        let p = Blitter::default().blit(&big, &mut buf, 40, 40);
        assert_eq!((p.w, p.h), (40, 20));
    }

    #[test]
    fn local_protocol_roundtrip() {
        let mut v = Vec::new();
        write_msg(&mut v, &FromViewer::Input(InputEvent::Key { key: Key::KeyQ, down: true })).unwrap();
        let m: FromViewer = read_msg(&mut &v[..]).unwrap().unwrap();
        assert!(matches!(m, FromViewer::Input(InputEvent::Key { key: Key::KeyQ, down: true })));
    }
}
