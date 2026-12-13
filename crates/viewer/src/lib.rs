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
    /// `actual_size` shows the remote screen pixel for pixel (scrolling when
    /// it's bigger than the window) instead of fitting it to the window.
    Start { title: String, width: u32, height: u32, shortcuts: ShortcutMap, actual_size: bool },
    Frame { data: Vec<u8>, keyframe: bool },
    /// A note to show in the title, e.g. why the other computer ignores input.
    Status(Option<String>),
    End { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FromViewer {
    Hello { token: String },
    Input(InputEvent),
    RequestKeyframe,
    /// The window's drawing area changed (physical pixels): stream at this
    /// size so nothing is scaled twice.
    Resize { width: u32, height: u32 },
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

/// Where the remote image is drawn inside the window, and which part of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// The drawn area, in window pixels.
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// The part of the image shown there.
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub img_w: u32,
    pub img_h: u32,
}

/// The whole image, letterboxed to fit the window. An image that already
/// fits and nearly fills it is drawn pixel for pixel rather than stretched
/// a few percent (which would blur it).
pub fn place(img_w: u32, img_h: u32, win_w: u32, win_h: u32) -> Placement {
    let full = |x, y, w, h| Placement { x, y, w, h, src_x: 0, src_y: 0, src_w: img_w.max(1), src_h: img_h.max(1), img_w: img_w.max(1), img_h: img_h.max(1) };
    if img_w == 0 || img_h == 0 || win_w == 0 || win_h == 0 {
        return full(0, 0, win_w, win_h);
    }
    let scale = (win_w as f64 / img_w as f64).min(win_h as f64 / img_h as f64);
    let (w, h) = if (1.0..1.06).contains(&scale) {
        (img_w, img_h)
    } else {
        (((img_w as f64 * scale).round() as u32).clamp(1, win_w), ((img_h as f64 * scale).round() as u32).clamp(1, win_h))
    };
    full((win_w - w) / 2, (win_h - h) / 2, w, h)
}

/// The image pixel for pixel, centred when smaller than the window, else
/// showing the part starting at `pan` (clamped).
pub fn place_actual(img_w: u32, img_h: u32, win_w: u32, win_h: u32, pan: (f64, f64)) -> Placement {
    let (w, h) = (img_w.min(win_w).max(1), img_h.min(win_h).max(1));
    let sx = pan.0.clamp(0.0, (img_w.saturating_sub(w)) as f64).round() as u32;
    let sy = pan.1.clamp(0.0, (img_h.saturating_sub(h)) as f64).round() as u32;
    Placement { x: (win_w.saturating_sub(w)) / 2, y: (win_h.saturating_sub(h)) / 2, w, h, src_x: sx, src_y: sy, src_w: w, src_h: h, img_w: img_w.max(1), img_h: img_h.max(1) }
}

/// How far to scroll an actual-size view when the pointer is at (px, py):
/// near an edge with more image beyond it, faster the closer it gets.
pub fn edge_pan(p: &Placement, px: f64, py: f64) -> (f64, f64) {
    const MARGIN: f64 = 24.0;
    let axis = |pos: f64, start: u32, len: u32, src: u32, src_len: u32, img: u32| {
        let (lo, hi) = (pos - start as f64, (start + len) as f64 - pos);
        if lo < MARGIN && src > 0 {
            -(MARGIN - lo.max(0.0)) * 1.5
        } else if hi < MARGIN && src + src_len < img {
            (MARGIN - hi.max(0.0)) * 1.5
        } else {
            0.0
        }
    };
    (axis(px, p.x, p.w, p.src_x, p.src_w, p.img_w), axis(py, p.y, p.h, p.src_y, p.src_h, p.img_h))
}

impl Placement {
    /// Window pixel → normalized remote position, if inside the image.
    pub fn normalize(&self, px: f64, py: f64) -> Option<(f32, f32)> {
        let fx = (px - self.x as f64) / self.w as f64;
        let fy = (py - self.y as f64) / self.h as f64;
        if !(0.0..=1.0).contains(&fx) || !(0.0..=1.0).contains(&fy) {
            return None;
        }
        let nx = (self.src_x as f64 + fx * self.src_w as f64) / self.img_w as f64;
        let ny = (self.src_y as f64 + fy * self.src_h as f64) / self.img_h as f64;
        Some((nx.min(1.0) as f32, ny.min(1.0) as f32))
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
        self.draw(img, buf, win_w, p)
    }

    /// Draw the part of `img` that `p` says, where it says.
    pub fn draw(&mut self, img: &RgbaImage, buf: &mut [u32], win_w: u32, p: Placement) -> Placement {
        buf.fill(0x0010_1014);
        if p.w == 0 || p.h == 0 {
            return p;
        }
        if (p.src_w, p.src_h) == (p.w, p.h) {
            // Pixel for pixel: copy the shown part straight across.
            for y in 0..p.h as usize {
                let srow = &img.data[((p.src_y as usize + y) * img.width as usize + p.src_x as usize) * 4..][..p.w as usize * 4];
                let row = &mut buf[(p.y as usize + y) * win_w as usize + p.x as usize..][..p.w as usize];
                for (d, s) in row.iter_mut().zip(srow.chunks_exact(4)) {
                    *d = (s[0] as u32) << 16 | (s[1] as u32) << 8 | s[2] as u32;
                }
            }
            return p;
        }
        let src: &[u8] = {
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
    Status(Option<String>),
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
    /// Pixel for pixel, scrolling by pushing the pointer at the edges.
    actual_size: bool,
    pan: (f64, f64),
    /// A note from the agent shown after the title.
    status: Option<String>,
    /// The window size to ask the host for, once resizing settles.
    resize_due: Option<(std::time::Instant, (u32, u32))>,
    last_requested: (u32, u32),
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
            Some(img) if self.actual_size => {
                let p = place_actual(img.width, img.height, sz.width, sz.height, self.pan);
                self.pan = (p.src_x as f64, p.src_y as f64);
                self.placement = self.blitter.draw(img, &mut buf, sz.width, p);
            }
            Some(img) => self.placement = self.blitter.blit(img, &mut buf, sz.width, sz.height),
            None => buf.fill(0x0010_1014),
        }
        let _ = buf.present();
    }

    fn show_title(&self) {
        if let Some(w) = &self.window {
            match &self.status {
                Some(note) => w.set_title(&format!("{} · {note}", self.title)),
                None => w.set_title(&self.title),
            }
        }
    }

    /// Fit mode: ask the host to stream at the window's size, after the
    /// window has stopped changing for a moment.
    fn schedule_resize(&mut self, size: (u32, u32), delay_ms: u64) {
        if !self.actual_size && size.0 > 0 && size.1 > 0 {
            self.resize_due = Some((std::time::Instant::now() + std::time::Duration::from_millis(delay_ms), size));
        }
    }
}

impl winit::application::ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &winit::event_loop::ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (w, h) = self.size;
        let mut attrs = winit::window::Window::default_attributes().with_title(&self.title);
        if let Some(m) = el.primary_monitor() {
            let ms = m.size();
            let size = if self.actual_size {
                // The remote size, up to most of the screen.
                (w.min(ms.width * 9 / 10), h.min(ms.height * 9 / 10))
            } else {
                // Up to 80% of the screen, keeping the remote aspect ratio.
                let p = place(w.max(1), h.max(1), ms.width * 4 / 5, ms.height * 4 / 5);
                (p.w, p.h)
            };
            attrs = attrs.with_inner_size(winit::dpi::PhysicalSize::new(size.0.max(1), size.1.max(1)));
        }
        let win = Rc::new(el.create_window(attrs).expect("create window"));
        let sz = win.inner_size();
        self.schedule_resize((sz.width, sz.height), 0);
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
                self.show_title();
            }
            UserEvent::Status(note) => {
                self.status = note;
                self.show_title();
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
            WindowEvent::Resized(size) => {
                self.schedule_resize((size.width, size.height), 400);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::CursorMoved { position, .. } => {
                if self.actual_size {
                    let (dx, dy) = edge_pan(&self.placement, position.x, position.y);
                    if dx != 0.0 || dy != 0.0 {
                        self.pan = (self.pan.0 + dx, self.pan.1 + dy);
                        self.redraw();
                    }
                }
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

    fn about_to_wait(&mut self, el: &winit::event_loop::ActiveEventLoop) {
        use winit::event_loop::ControlFlow;
        match self.resize_due {
            Some((at, size)) if at <= std::time::Instant::now() => {
                self.resize_due = None;
                if size != self.last_requested {
                    self.last_requested = size;
                    self.send(FromViewer::Resize { width: size.0, height: size.1 });
                }
                el.set_control_flow(ControlFlow::Wait);
            }
            Some((at, _)) => el.set_control_flow(ControlFlow::WaitUntil(at)),
            None => el.set_control_flow(ControlFlow::Wait),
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
    let Some(ToViewer::Start { title, width, height, shortcuts, actual_size }) = read_msg(&mut reader)? else {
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
                Ok(Some(ToViewer::Start { title, width, height, shortcuts, .. })) => {
                    let _ = proxy.send_event(UserEvent::Start { title, width, height, shortcuts });
                }
                Ok(Some(ToViewer::Status(note))) => {
                    let _ = proxy.send_event(UserEvent::Status(note));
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
        placement: place(1, 1, 1, 1),
        blitter: Blitter::default(),
        title,
        size: (width, height),
        shortcuts: ShortcutMapper::new(shortcuts),
        scroll_px: (0.0, 0.0),
        actual_size,
        pan: (0.0, 0.0),
        status: None,
        resize_due: None,
        last_requested: (0, 0),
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
    fn nearly_fitting_images_are_not_stretched() {
        // Streamed at the window's size, give or take rounding: 1:1.
        let p = place(1918, 1078, 1920, 1080);
        assert_eq!((p.x, p.y, p.w, p.h), (1, 1, 1918, 1078));
        // A small remote screen is still enlarged to fill the window.
        assert_eq!(place(960, 540, 1920, 1080).w, 1920);
    }

    #[test]
    fn actual_size_pans_and_maps_clicks() {
        // A 3024x1964 Mac screen in a 1600x1000 window, scrolled right and down.
        let p = place_actual(3024, 1964, 1600, 1000, (1000.0, 500.0));
        assert_eq!((p.x, p.y, p.w, p.h, p.src_x, p.src_y), (0, 0, 1600, 1000, 1000, 500));
        let (x, y) = p.normalize(100.0, 100.0).unwrap();
        assert!((x * 3024.0 - 1100.0).abs() < 0.5 && (y * 1964.0 - 600.0).abs() < 0.5);
        // Panning stops at the image's edge.
        let p = place_actual(3024, 1964, 1600, 1000, (9999.0, -50.0));
        assert_eq!((p.src_x, p.src_y), (1424, 0));
        // Pointer at the right edge scrolls right; at the top, nothing more to show.
        let (dx, dy) = edge_pan(&p, 1599.0, 2.0);
        assert_eq!((dx, dy), (0.0, 0.0), "already at the right and top ends");
        let p = place_actual(3024, 1964, 1600, 1000, (0.0, 0.0));
        let (dx, dy) = edge_pan(&p, 1599.0, 500.0);
        assert!(dx > 30.0 && dy == 0.0);
        assert_eq!(edge_pan(&p, 800.0, 500.0), (0.0, 0.0));
        // Smaller than the window: centred, no panning.
        let p = place_actual(800, 600, 1600, 1000, (0.0, 0.0));
        assert_eq!((p.x, p.y), (400, 200));
        assert_eq!(edge_pan(&p, 401.0, 201.0), (0.0, 0.0));
    }

    #[test]
    fn actual_size_draws_pixel_for_pixel() {
        let mut img = RgbaImage::new(4, 4);
        for (i, px) in img.data.chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[i as u8, 0, 0, 255]);
        }
        let mut buf = vec![0u32; 4];
        let p = place_actual(4, 4, 2, 2, (2.0, 2.0));
        Blitter::default().draw(&img, &mut buf, 2, p);
        assert_eq!(buf, vec![10 << 16, 11 << 16, 14 << 16, 15 << 16]);
    }

    #[test]
    fn local_protocol_roundtrip() {
        let mut v = Vec::new();
        write_msg(&mut v, &FromViewer::Input(InputEvent::Key { key: Key::KeyQ, down: true })).unwrap();
        let m: FromViewer = read_msg(&mut &v[..]).unwrap().unwrap();
        assert!(matches!(m, FromViewer::Input(InputEvent::Key { key: Key::KeyQ, down: true })));
    }
}
