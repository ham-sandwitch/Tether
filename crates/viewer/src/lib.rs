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
use tether_codec::{RgbaImage, StripedDecoder, VideoDecoder};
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
    /// The other computer's screens (id, name) and the one being shown.
    Displays { list: Vec<(u32, String)>, current: u32 },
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
    /// Show this screen of the other computer instead.
    SwitchDisplay { id: u32 },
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

/// A screen button in the bar under the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarButton {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub id: u32,
}

impl BarButton {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x as f64 && px < (self.x + self.w) as f64 && py >= self.y as f64 && py < (self.y + self.h) as f64
    }
}

/// Height of the screen bar at this display scale (0 with one screen).
pub fn bar_height(screens: usize, scale: f64) -> u32 {
    if screens > 1 {
        (34.0 * scale).round() as u32
    } else {
        0
    }
}

/// Where the buttons for `ids` go in a bar `bar_h` tall at the bottom of a
/// `win_w × win_h` window: a centred row.
pub fn bar_buttons(win_w: u32, win_h: u32, bar_h: u32, ids: &[u32], scale: f64) -> Vec<BarButton> {
    let (bw, bh, gap) = ((46.0 * scale) as u32, (26.0 * scale) as u32, (8.0 * scale) as u32);
    let n = ids.len() as u32;
    let total = n * bw + n.saturating_sub(1) * gap;
    let x0 = win_w.saturating_sub(total) / 2;
    let y = win_h.saturating_sub(bar_h) + bar_h.saturating_sub(bh) / 2;
    ids.iter().enumerate().map(|(i, &id)| BarButton { x: x0 + i as u32 * (bw + gap), y, w: bw, h: bh, id }).collect()
}

/// 3×5 pixel digits, top row first, three bits per row.
const DIGITS: [u16; 10] = [
    0b111_101_101_101_111,
    0b010_110_010_010_111,
    0b111_001_111_100_111,
    0b111_001_111_001_111,
    0b101_101_111_001_001,
    0b111_100_111_001_111,
    0b111_100_111_101_111,
    0b111_001_001_001_001,
    0b111_101_111_101_111,
    0b111_101_111_001_111,
];

/// A window buffer (0RGB pixels) to draw shapes on.
pub struct Canvas<'a> {
    pub buf: &'a mut [u32],
    pub w: u32,
    pub h: u32,
}

impl Canvas<'_> {
    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, c: u32) {
        for yy in y.min(self.h)..(y + h).min(self.h) {
            let row = &mut self.buf[(yy * self.w) as usize..][..self.w as usize];
            for px in &mut row[x.min(self.w) as usize..(x + w).min(self.w) as usize] {
                *px = c;
            }
        }
    }

    /// A rectangle's border, `t` thick.
    fn outline(&mut self, (x, y, w, h): (u32, u32, u32, u32), t: u32, c: u32) {
        self.fill(x, y, w, t, c);
        self.fill(x, (y + h).saturating_sub(t), w, t, c);
        self.fill(x, y, t, h, c);
        self.fill((x + w).saturating_sub(t), y, t, h, c);
    }
}

/// Draw the screen bar: a small monitor with its number for each of the
/// other computer's screens, the one being shown highlighted.
pub fn draw_bar(c: &mut Canvas, bar_h: u32, buttons: &[BarButton], current: u32, hover: Option<u32>, scale: f64) {
    if bar_h == 0 || c.h < bar_h {
        return;
    }
    let top = c.h - bar_h;
    c.fill(0, top, c.w, bar_h, 0x0016_181d);
    c.fill(0, top, c.w, (scale.round() as u32).max(1), 0x002a_2d35);
    let t = (scale.round() as u32).max(1);
    for (i, b) in buttons.iter().enumerate() {
        let on = b.id == current;
        let bg = if on {
            0x003b_6fe0
        } else if hover == Some(b.id) {
            0x0030_343c
        } else {
            0x0024_272e
        };
        let fg = if on { 0x00ff_ffff } else { 0x00b8_bcc6 };
        c.fill(b.x, b.y, b.w, b.h, bg);
        // The monitor: a frame on a little stand.
        let (iw, ih) = ((24.0 * scale) as u32, (15.0 * scale) as u32);
        let ix = b.x + (b.w - iw.min(b.w)) / 2;
        let iy = b.y + (3.0 * scale) as u32;
        c.outline((ix, iy, iw, ih), t, fg);
        let (sw, sh) = ((8.0 * scale) as u32, (2.0 * scale).max(1.0) as u32);
        c.fill(ix + (iw - sw.min(iw)) / 2, iy + ih + t, sw, sh, fg);
        // Its number, in the middle.
        let d = DIGITS[(i + 1) % 10];
        let p = ((1.5 * scale).round() as u32).max(1);
        let (dx, dy) = (ix + (iw.saturating_sub(3 * p)) / 2, iy + (ih.saturating_sub(5 * p)) / 2);
        for row in 0..5 {
            for col in 0..3 {
                if d >> (14 - (row * 3 + col)) & 1 == 1 {
                    c.fill(dx + col * p, dy + row * p, p, p, fg);
                }
            }
        }
    }
}

enum UserEvent {
    Start { title: String, width: u32, height: u32, shortcuts: ShortcutMap },
    Status(Option<String>),
    Displays(Vec<(u32, String)>, u32),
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
    /// The other computer's screens (id, name) and the one shown.
    displays: Vec<(u32, String)>,
    current: u32,
    buttons: Vec<BarButton>,
    hover: Option<u32>,
    /// A press landed on the bar (so its release isn't sent on).
    bar_press: bool,
    cursor: (f64, f64),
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

    fn scale(&self) -> f64 {
        self.window.as_ref().map_or(1.0, |w| w.scale_factor())
    }

    fn bar_h(&self) -> u32 {
        bar_height(self.displays.len(), self.scale())
    }

    /// The part of a `w × h` window the picture gets (above the bar).
    fn picture_area(&self, w: u32, h: u32) -> (u32, u32) {
        (w, h.saturating_sub(self.bar_h()))
    }

    fn redraw(&mut self) {
        let bar_h = self.bar_h();
        let scale = self.scale();
        let (Some(win), Some(surface)) = (&self.window, &mut self.surface) else { return };
        let sz = win.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(sz.width), NonZeroU32::new(sz.height)) else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else { return };
        let area_h = sz.height.saturating_sub(bar_h);
        match &self.frame {
            Some(img) if self.actual_size => {
                let p = place_actual(img.width, img.height, sz.width, area_h, self.pan);
                self.pan = (p.src_x as f64, p.src_y as f64);
                self.placement = self.blitter.draw(img, &mut buf, sz.width, p);
            }
            Some(img) => self.placement = self.blitter.blit(img, &mut buf, sz.width, area_h),
            None => buf.fill(0x0010_1014),
        }
        let ids: Vec<u32> = self.displays.iter().map(|d| d.0).collect();
        self.buttons = if bar_h > 0 { bar_buttons(sz.width, sz.height, bar_h, &ids, scale) } else { Vec::new() };
        draw_bar(&mut Canvas { buf: &mut buf, w: sz.width, h: sz.height }, bar_h, &self.buttons, self.current, self.hover, scale);
        let _ = buf.present();
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn show_title(&self) {
        if let Some(w) = &self.window {
            let mut t = self.title.clone();
            if self.displays.len() > 1 {
                if let Some((i, (_, name))) = self.displays.iter().enumerate().find(|(_, d)| d.0 == self.current) {
                    t = if name.is_empty() { format!("{t} · Screen {}", i + 1) } else { format!("{t} · Screen {} ({name})", i + 1) };
                }
            }
            if let Some(note) = &self.status {
                t = format!("{t} · {note}");
            }
            w.set_title(&t);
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
        let area = self.picture_area(sz.width, sz.height);
        self.schedule_resize(area, 0);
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
            UserEvent::Displays(list, current) => {
                let had_bar = self.bar_h() > 0;
                self.displays = list;
                self.current = current;
                let bar = self.bar_h();
                if let (false, true, Some(w)) = (had_bar, bar > 0, &self.window) {
                    // Make room for the bar under the picture.
                    let sz = w.inner_size();
                    let _ = w.request_inner_size(winit::dpi::PhysicalSize::new(sz.width, sz.height + bar));
                }
                self.show_title();
                self.request_redraw();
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
                let area = self.picture_area(size.width, size.height);
                self.schedule_resize(area, 400);
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                let hover = self.buttons.iter().find(|b| b.contains(position.x, position.y)).map(|b| b.id);
                if hover != self.hover {
                    self.hover = hover;
                    self.request_redraw();
                }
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
                let down = state == ElementState::Pressed;
                let on_bar = self.bar_h() > 0 && self.cursor.1 >= self.picture_area(0, self.window.as_ref().map_or(0, |w| w.inner_size().height)).1 as f64;
                if down && on_bar {
                    // Clicks on the bar are ours: switch screens.
                    self.bar_press = true;
                    if let Some(b) = self.buttons.iter().find(|b| b.contains(self.cursor.0, self.cursor.1)) {
                        if b.id != self.current {
                            self.send(FromViewer::SwitchDisplay { id: b.id });
                        }
                    }
                    return;
                }
                if !down && std::mem::take(&mut self.bar_press) {
                    return;
                }
                self.send(FromViewer::Input(InputEvent::Button { button, down }));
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
        let mut dec = match StripedDecoder::new() {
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
                Ok(Some(ToViewer::Displays { list, current })) => {
                    let _ = proxy.send_event(UserEvent::Displays(list, current));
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
        displays: Vec::new(),
        current: 0,
        buttons: Vec::new(),
        hover: None,
        bar_press: false,
        cursor: (0.0, 0.0),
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
    fn screen_bar_buttons_are_centred_and_drawn() {
        assert_eq!(bar_height(1, 2.0), 0, "no bar with one screen");
        let bar = bar_height(2, 1.0);
        let b = bar_buttons(400, 300, bar, &[7, 9], 1.0);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].x + b[1].x + b[1].w, 400, "centred");
        assert!(b[0].y >= 300 - bar && b[0].y + b[0].h <= 300);
        assert!(b[1].contains((b[1].x + 3) as f64, (b[1].y + 3) as f64));
        assert!(!b[0].contains((b[1].x + 3) as f64, (b[1].y + 3) as f64));
        let mut buf = vec![0u32; 400 * 300];
        draw_bar(&mut Canvas { buf: &mut buf, w: 400, h: 300 }, bar, &b, 9, None, 1.0);
        let at = |x: u32, y: u32| buf[(y * 400 + x) as usize];
        assert_eq!(at(1, 299), 0x0016_181d, "bar background");
        assert_eq!(at(b[1].x + 1, b[1].y + 1), 0x003b_6fe0, "the shown screen is highlighted");
        assert_eq!(at(b[0].x + 1, b[0].y + 1), 0x0024_272e);
        assert_eq!(at(5, 5), 0, "the picture area is left alone");
    }

    #[test]
    fn local_protocol_roundtrip() {
        let mut v = Vec::new();
        write_msg(&mut v, &FromViewer::Input(InputEvent::Key { key: Key::KeyQ, down: true })).unwrap();
        let m: FromViewer = read_msg(&mut &v[..]).unwrap().unwrap();
        assert!(matches!(m, FromViewer::Input(InputEvent::Key { key: Key::KeyQ, down: true })));
    }
}
